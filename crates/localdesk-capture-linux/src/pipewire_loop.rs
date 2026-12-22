//! PipeWire listener callbacks, stream negotiation and main-loop commands.

use super::dmabuf_pod::{
    build_buffers_param_pod, build_enum_format_dmabuf_linear_pod, build_enum_format_pod,
    build_meta_cursor_param_pod, build_meta_damage_param_pod, build_meta_header_param_pod,
    extract_pipewire_cursor_update, read_dmabuf_linear_cached, read_dmabuf_linear_into_slice,
    DmaBufMapCache,
};
use super::frames::{
    inspect_pipewire_video_buffer, pipewire_max_fps_for_target, push_latest_frame,
    select_latest_valid_video_buffer, validate_pipewire_chunk, wake_for_cursor_update,
    Latest, PipeWireFramePacer, SharedPool, StreamState,
};
use super::owned_stream::ActiveStream;
use super::runtime::{PwCommand, StreamReadyReply, WaylandCursorState, WaylandRuntime};
use anyhow::{anyhow, Context, Result};
use localdesk_core::{
    pop_recycled_frame_buffer, CapturedFrame, GpuRawFrame, PinnedFrameBuffer, PinnedFramePool, RawFrame,
};
use localdesk_proto::{unix_now_us, PixelFormat};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::video::VideoFormat;
use spa::pod::Pod;
use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

#[derive(Clone, Copy)]
pub(super) struct PwStreamSpec {
    pub(super) node_id: u32,
    pub(super) portal_size: Option<(u32, u32)>,
    pub(super) cursor_metadata: bool,
    pub(super) gen: u64,
}

enum Pixels {
    Cpu(Vec<u8>),
    Pinned(Box<dyn PinnedFrameBuffer>, Arc<dyn PinnedFramePool>),
}

impl Pixels {
    fn acquire(pool: &SharedPool, recycled: &Mutex<Vec<Vec<u8>>>, bytes: usize) -> Self {
        let current = pool.lock().ok().and_then(|p| p.clone());
        if let Some(pool) = current {
            if let Some(mut buffer) = pool.acquire(bytes) {
                if buffer.as_mut_slice().len() == bytes {
                    return Self::Pinned(buffer, pool);
                }
            }
        }
        let data = recycled.lock().ok()
            .and_then(|mut buffers| pop_recycled_frame_buffer(&mut buffers, bytes))
            .unwrap_or_else(|| Vec::with_capacity(bytes));
        Self::Cpu(data)
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Cpu(data) => data,
            Self::Pinned(buffer, _) => buffer.as_mut_slice(),
        }
    }

    fn publish(self, latest: &Latest, recycled: &Mutex<Vec<Vec<u8>>>, pool: &SharedPool,
               seq: u64, size: (u32, u32), stride: u32) {
        let (width, height) = size;
        let format = PixelFormat::Bgra;
        let capture_us = unix_now_us();
        let dirty_rects = Vec::new();
        match self {
            Self::Cpu(data) => {
                let frame = RawFrame { seq, width, height, stride, format, data, dirty_rects, capture_us };
                push_latest_frame(latest, recycled, CapturedFrame::Cpu(frame));
            }
            Self::Pinned(buffer, owner) => {
                // Synchronize publication with pool removal without locking during the copy.
                let Ok(current) = pool.lock() else { return };
                if current.as_ref().is_some_and(|p| Arc::ptr_eq(p, &owner)) {
                    let frame = GpuRawFrame {
                        seq, width, height, stride, format, dirty_rects, capture_us,
                        surface: buffer.into_surface(),
                    };
                    push_latest_frame(latest, recycled, CapturedFrame::Gpu(frame));
                }
            }
        }
    }
}

fn connect_active_stream(
    core: &pw::core::CoreRc,
    mainloop: &pw::main_loop::MainLoopRc,
    runtime: &Arc<WaylandRuntime>,
    latest: &Latest,
    spec: PwStreamSpec,
    ready_tx: StreamReadyReply,
) -> Result<ActiveStream> {
    let PwStreamSpec {
        node_id,
        portal_size,
        cursor_metadata,
        gen,
    } = spec;
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "localdesk-wayland-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_DONT_RECONNECT => "true",
        },
    )
    .context("create PipeWire video stream")?;

    let meta_header_pod_bytes = build_meta_header_param_pod().ok();
    let meta_cursor_pod_bytes = if cursor_metadata {
        Some(build_meta_cursor_param_pod()?)
    } else {
        None
    };
    let meta_damage_pod_bytes = if cursor_metadata {
        Some(build_meta_damage_param_pod()?)
    } else {
        None
    };

    let effective_pw_fps = pipewire_max_fps_for_target(runtime.max_fps);
    let enable_dmabuf = std::env::var("LOCALDESK_PW_DMABUF").ok().as_deref() != Some("0");
    let enable_pacer = std::env::var("LOCALDESK_PW_PACER").ok().as_deref() != Some("0");
    let switched_out = Rc::new(Cell::new(false));

    let state = StreamState {
        format: Default::default(),
        negotiated: false,
        was_active: false,
        cursor_metadata,
        enable_dmabuf,
        enable_pacer,
        warned_dmabuf: false,
        skipped_invalid_frames: 0,
        stream_frames: 0,
        frame_seq: Arc::clone(&runtime.frame_seq),
        pacer: PipeWireFramePacer::new(runtime.max_fps),
        dmabuf_maps: DmaBufMapCache::default(),
        ready_tx: Some(ready_tx),
        switched_out: Rc::clone(&switched_out),
        latest: Arc::clone(latest),
        pinned_pool: runtime.pinned_pool.clone(),
        recycled_bufs: Arc::clone(&runtime.recycled_bufs),
        cursor_pending: Arc::clone(&runtime.cursor_pending),
        cursor_state: Arc::clone(&runtime.cursor_state),
    };

    let rt_state = Arc::clone(runtime);
    let rt_param = Arc::clone(runtime);
    let mainloop_state = mainloop.clone();
    let listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, user_data, old, new| {
            debug!(target: crate::LOG_TARGET, generation = gen, node_id, ?old, ?new, "PipeWire stream state changed");
            if user_data.switched_out.get() {
                return;
            }
            if matches!(
                new,
                pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming
            ) {
                user_data.was_active = true;
            }
            let failed = matches!(new, pw::stream::StreamState::Error(_))
                || (user_data.was_active && matches!(new, pw::stream::StreamState::Unconnected));
            if failed {
                let err = anyhow!("PipeWire stream state {old:?} -> {new:?}");
                if let Some(tx) = user_data.ready_tx.take() {
                    let is_sync_switch = tx.is_sync();
                    tx.send(Err(err));
                    if is_sync_switch {
                        return;
                    }
                }
                rt_state.invalidate(gen, &format!("PipeWire stream state {old:?} -> {new:?}"));
                mainloop_state.quit();
            }
        })
        .remove_buffer(|_stream, user_data, pw_buf| {
            if pw_buf.is_null() {
                return;
            }
            // SAFETY: PipeWire guarantees `pw_buf` points to a valid `pw_buffer` for the
            // duration of `remove_buffer`; we only read its descriptor array to unmap cached fds.
            let spa_buf = unsafe { (*pw_buf).buffer };
            if spa_buf.is_null() {
                return;
            }
            let (n_datas, datas_ptr) = unsafe { ((*spa_buf).n_datas as usize, (*spa_buf).datas) };
            if n_datas == 0 || datas_ptr.is_null() {
                return;
            }
            let datas = unsafe { std::slice::from_raw_parts(datas_ptr, n_datas) };
            for d in datas {
                if d.type_ == spa::sys::SPA_DATA_DmaBuf {
                    user_data.dmabuf_maps.remove(d.fd as RawFd);
                }
            }
        })
        .param_changed(move |stream_ref, user_data, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }

            let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != spa::param::format::MediaType::Video
                || media_subtype != spa::param::format::MediaSubtype::Raw
            {
                return;
            }

            user_data.dmabuf_maps.clear();
            user_data.pacer.reset();

            if let Err(err) = user_data.format.parse(param) {
                warn!(target: crate::LOG_TARGET, ?err, "failed to parse PipeWire VideoInfoRaw");
                return;
            }

            let size = user_data.format.size();
            let w = if size.width > 0 {
                size.width
            } else {
                portal_size.map(|s| s.0).unwrap_or(1920)
            };
            let h = if size.height > 0 {
                size.height
            } else {
                portal_size.map(|s| s.1).unwrap_or(1080)
            };
            rt_param.width.store(w, Ordering::Release);
            rt_param.height.store(h, Ordering::Release);

            let has_modifier =
                (user_data.format.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER) != 0;
            let modifier = user_data.format.modifier();
            let allow_dmabuf = user_data.enable_dmabuf && has_modifier && modifier == 0;
            let buffers_pod_bytes = build_buffers_param_pod(allow_dmabuf).ok();

            let mut pods: Vec<&Pod> = Vec::with_capacity(4);
            if let Some(ref b) = buffers_pod_bytes {
                if let Some(p) = Pod::from_bytes(b) {
                    pods.push(p);
                }
            }
            if let Some(ref b) = meta_header_pod_bytes {
                if let Some(p) = Pod::from_bytes(b) {
                    pods.push(p);
                }
            }
            if user_data.cursor_metadata {
                if let Some(ref b) = meta_cursor_pod_bytes {
                    if let Some(p) = Pod::from_bytes(b) {
                        pods.push(p);
                    }
                }
                if let Some(ref b) = meta_damage_pod_bytes {
                    if let Some(p) = Pod::from_bytes(b) {
                        pods.push(p);
                    }
                }
            }
            if !pods.is_empty() {
                if let Err(err) = stream_ref.update_params(&mut pods) {
                    warn!(target: crate::LOG_TARGET, generation = gen, error = ?err, "failed to negotiate PipeWire Buffers/Meta params");
                }
            }

            user_data.negotiated = true;
            let fr = user_data.format.framerate();
            let max_fr = user_data.format.max_framerate();
            info!(target: crate::LOG_TARGET,
                node_id,
                width = w,
                height = h,
                format = ?user_data.format.format(),
                has_modifier,
                modifier,
                allow_dmabuf,
                framerate = %format!("{}/{}", fr.num, fr.denom),
                max_framerate = %format!("{}/{}", max_fr.num, max_fr.denom),
                cursor_metadata = user_data.cursor_metadata,
                "PipeWire stream format negotiated"
            );
            if let Some(tx) = user_data.ready_tx.take() {
                tx.send(Ok((w, h)));
                if !rt_param.capture_active.load(Ordering::Acquire) {
                    if let Err(err) = stream_ref.set_active(false) {
                        warn!(target: crate::LOG_TARGET, generation = gen, error = ?err, "failed to suspend newly negotiated PipeWire stream");
                    }
                }
            }
        })
        .process(|stream, user_data| {
            // Always drain all queued PipeWire buffers so stale frames are
            // returned immediately, while extracting cursor metadata from every buffer
            // in the batch so shape updates are never lost.
            let mut latest_buf = None;
            let mut cursor_updated = false;
            let cur_w = user_data.format.size().width.max(1);
            let cur_h = user_data.format.size().height.max(1);
            while let Some(mut buf) = stream.dequeue_buffer() {
                let mut buf_cursor_updated = false;
                if user_data.negotiated && user_data.cursor_metadata {
                    if let Some(meta_cursor) = buf.find_meta::<spa::buffer::meta::MetaCursor>() {
                        if let Ok(mut guard) = user_data.cursor_state.lock() {
                            if extract_pipewire_cursor_update(
                                meta_cursor,
                                cur_w,
                                cur_h,
                                &mut guard,
                            ) {
                                user_data.cursor_pending.store(true, Ordering::Release);
                                cursor_updated = true;
                                buf_cursor_updated = true;
                            }
                        }
                    }
                }
                if !user_data.negotiated {
                    continue;
                }
                let validity = inspect_pipewire_video_buffer(
                    &mut buf,
                    user_data.stream_frames,
                    user_data.cursor_metadata,
                    buf_cursor_updated,
                );
                if let Some(skip) = select_latest_valid_video_buffer(&mut latest_buf, buf, validity)
                {
                    user_data.skipped_invalid_frames += 1;
                    let skipped = user_data.skipped_invalid_frames;
                    if skipped == 1 || skipped == 25 || skipped == 60 {
                        info!(target: crate::LOG_TARGET,
                            reason = ?skip.reason,
                            data_type = ?skip.data_type,
                            chunk_size = skip.chunk_size,
                            chunk_flags = skip.chunk_flags,
                            header_flags = ?skip.header_flags,
                            cursor_updated = buf_cursor_updated,
                            skipped_invalid_frames = skipped,
                            "skipped invalid/cursor-only PipeWire buffer"
                        );
                    } else if skipped.is_multiple_of(1000) {
                        debug!(target: crate::LOG_TARGET,
                            reason = ?skip.reason,
                            data_type = ?skip.data_type,
                            chunk_size = skip.chunk_size,
                            chunk_flags = skip.chunk_flags,
                            header_flags = ?skip.header_flags,
                            cursor_updated = buf_cursor_updated,
                            skipped_invalid_frames = skipped,
                            "skipped invalid/cursor-only PipeWire buffer"
                        );
                    }
                }
            }
            if !user_data.negotiated {
                return;
            }
            let Some(mut buffer) = latest_buf else {
                if cursor_updated {
                    wake_for_cursor_update(&user_data.latest);
                }
                return;
            };

            let datas = buffer.datas_mut();
            if datas.is_empty() {
                if cursor_updated {
                    wake_for_cursor_update(&user_data.latest);
                }
                return;
            }

            // Pace BEFORE copying 8.3 MB of frame data so Mutter's 72 Hz / 144 Hz DMA-BUF
            // stream aligns to the configured target FPS without sitting stale in `latest`.
            if user_data.enable_pacer {
                let now = Instant::now();
                if user_data.stream_frames == 0 {
                    user_data.pacer.reset();
                    let _ = user_data.pacer.should_emit(now);
                } else if !user_data.pacer.should_emit(now) {
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                }
            }

            let data = &mut datas[0];
            let data_type = data.type_();
            let chunk_offset = data.chunk().offset() as usize;
            let chunk_size = data.chunk().size() as usize;
            let chunk_stride = data.chunk().stride();
            let width = user_data.format.size().width;
            let height = user_data.format.size().height;
            let sample_seq = user_data.stream_frames;
            let copy_t0 = (sample_seq == 0 || sample_seq == 60).then(Instant::now);

            let (stride, expected_bytes, mut pixels) = if data_type == spa::buffer::DataType::DmaBuf
            {
                let raw_spa = data.as_raw();
                let fd = data.fd();
                let map_offset = raw_spa.mapoffset as usize;
                let maxsize = raw_spa.maxsize as usize;
                let buf_limit = maxsize.max(chunk_offset.saturating_add(chunk_size));
                let Some((stride, expected_bytes)) = validate_pipewire_chunk(
                    width,
                    height,
                    chunk_offset,
                    chunk_size,
                    chunk_stride,
                    buf_limit,
                ) else {
                    if !user_data.warned_dmabuf {
                        user_data.warned_dmabuf = true;
                        warn!(target: crate::LOG_TARGET,
                            width,
                            height,
                            chunk_offset,
                            chunk_size,
                            chunk_stride,
                            map_offset,
                            maxsize,
                            "DMA-BUF PipeWire chunk failed validation"
                        );
                    }
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                };
                let mut pixels = Pixels::acquire(
                    &user_data.pinned_pool, &user_data.recycled_bufs, expected_bytes,
                );
                let result = match &mut pixels {
                    Pixels::Cpu(dst) => read_dmabuf_linear_cached(
                        &mut user_data.dmabuf_maps, fd, map_offset, chunk_offset,
                        expected_bytes, maxsize, dst,
                    ),
                    Pixels::Pinned(dst, _) => read_dmabuf_linear_into_slice(
                        &mut user_data.dmabuf_maps, fd, map_offset, chunk_offset,
                        maxsize, dst.as_mut_slice(),
                    ),
                };
                if let Err(err) = result {
                    if !user_data.warned_dmabuf {
                        user_data.warned_dmabuf = true;
                        warn!(target: crate::LOG_TARGET, error = %err, fd, map_offset, chunk_offset, maxsize, "failed to read linear DMA-BUF frame");
                    }
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                }
                (stride, expected_bytes, pixels)
            } else {
                let Some(slice) = data.data() else {
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                };
                let Some((stride, expected_bytes)) = validate_pipewire_chunk(
                    width,
                    height,
                    chunk_offset,
                    chunk_size,
                    chunk_stride,
                    slice.len(),
                ) else {
                    if cursor_updated {
                        wake_for_cursor_update(&user_data.latest);
                    }
                    return;
                };
                let frame_slice = &slice[chunk_offset..chunk_offset + chunk_size];
                let mut pixels = Pixels::acquire(
                    &user_data.pinned_pool, &user_data.recycled_bufs, expected_bytes,
                );
                let src = &frame_slice[..expected_bytes];
                match &mut pixels {
                    Pixels::Cpu(dst) => dst.extend_from_slice(src),
                    Pixels::Pinned(dst, _) => dst.as_mut_slice().copy_from_slice(src),
                }
                (stride, expected_bytes, pixels)
            };

            let bytes = pixels.as_mut_slice();
            let pw_fmt = user_data.format.format();
            if pw_fmt == VideoFormat::RGBA || pw_fmt == VideoFormat::RGBx {
                // Convert RGBA/RGBx -> BGRA in place by swapping R and B channels.
                for row in bytes.chunks_exact_mut(stride as usize) {
                    for px in row[..(width as usize * 4)].as_chunks_mut::<4>().0 {
                        px.swap(0, 2);
                    }
                }
            } else if pw_fmt != VideoFormat::BGRA && pw_fmt != VideoFormat::BGRx {
                warn!(target: crate::LOG_TARGET, ?pw_fmt, "unsupported PipeWire pixel format");
                return;
            }

            let frame_seq = user_data.frame_seq.fetch_add(1, Ordering::AcqRel);
            if let Some(t0) = copy_t0 {
                let step = ((expected_bytes / 4) / 64).max(1) * 4;
                let mut non_zero_px = 0usize;
                let (mut sum_b, mut sum_g, mut sum_r) = (0u64, 0u64, 0u64);
                let mut samples = 0u64;
                for px in bytes.as_chunks::<4>().0.iter().step_by((step / 4).max(1)).take(64) {
                    sum_b += u64::from(px[0]);
                    sum_g += u64::from(px[1]);
                    sum_r += u64::from(px[2]);
                    samples += 1;
                    if px[0] != 0 || px[1] != 0 || px[2] != 0 || px[3] != 0 {
                        non_zero_px += 1;
                    }
                }
                let denom = samples.max(1);
                let msg = if sample_seq == 0 {
                    "captured first PipeWire frame"
                } else {
                    "captured PipeWire frame sample"
                };
                info!(target: crate::LOG_TARGET,
                    seq = frame_seq,
                    stream_frame = sample_seq,
                    ?data_type,
                    copy_us = t0.elapsed().as_micros() as u64,
                    width,
                    height,
                    stride,
                    non_zero_px,
                    mean_b = sum_b / denom,
                    mean_g = sum_g / denom,
                    mean_r = sum_r / denom,
                    cached_maps = user_data.dmabuf_maps.len(),
                    "{msg}"
                );
            }

            user_data.stream_frames += 1;
            pixels.publish(
                &user_data.latest, &user_data.recycled_bufs, &user_data.pinned_pool,
                frame_seq, (width, height), stride,
            );
        })
        .register()
        .context("register PipeWire stream listener")?;
    let active = ActiveStream::new(listener, stream, switched_out);

    let shm_pod_bytes = build_enum_format_pod(effective_pw_fps)?;
    let dmabuf_pod_bytes = if enable_dmabuf {
        Some(build_enum_format_dmabuf_linear_pod(effective_pw_fps)?)
    } else {
        None
    };
    let mut params: Vec<&Pod> = Vec::with_capacity(2);
    if let Some(ref b) = dmabuf_pod_bytes {
        params.push(
            Pod::from_bytes(b).ok_or_else(|| anyhow!("failed to build DMA-BUF EnumFormat Pod"))?,
        );
    }
    params.push(
        Pod::from_bytes(&shm_pod_bytes)
            .ok_or_else(|| anyhow!("failed to build SPA EnumFormat Pod"))?,
    );

    active
        .connect(node_id, &mut params)
        .context("connect PipeWire input stream")?;
    Ok(active)
}

pub(super) fn run_pipewire_loop(
    fd: std::os::fd::OwnedFd,
    spec: PwStreamSpec,
    latest: Latest,
    cmd_rx: pw::channel::Receiver<PwCommand>,
    ready_tx: oneshot::Sender<Result<(u32, u32)>>,
    runtime: Arc<WaylandRuntime>,
) {
    let cursor_metadata = spec.cursor_metadata;
    let gen = spec.gen;
    pw::init();

    let res = (|| -> Result<()> {
        let mainloop =
            pw::main_loop::MainLoopRc::new(None).context("create PipeWire MainLoop")?;
        let context =
            pw::context::ContextRc::new(&mainloop, None).context("create PipeWire Context")?;
        let core = context
            .connect_fd_rc(fd, None)
            .context("connect PipeWire Context to portal fd")?;

        let initial_stream = connect_active_stream(
            &core,
            &mainloop,
            &runtime,
            &latest,
            spec,
            StreamReadyReply::Async(ready_tx),
        )?;
        let active_stream: Rc<RefCell<Option<ActiveStream>>> =
            Rc::new(RefCell::new(Some(initial_stream)));

        let _cmd_listener = cmd_rx.attach(mainloop.loop_(), {
            let mainloop = mainloop.clone();
            let core = core.clone();
            let runtime = Arc::clone(&runtime);
            let latest = Arc::clone(&latest);
            let active_stream = Rc::clone(&active_stream);
            move |cmd| match cmd {
                PwCommand::Quit => {
                    drop(active_stream.take());
                    mainloop.quit();
                }
                PwCommand::SetActive(active) => {
                    if let Some(ref cur) = *active_stream.borrow() {
                        match cur.set_active(active) {
                            Ok(()) => {
                                info!(target: crate::LOG_TARGET, generation = gen, active, "updated PipeWire capture stream active state");
                            }
                            Err(err) => {
                                warn!(target: crate::LOG_TARGET, generation = gen, active, error = ?err, "PipeWire stream set_active failed");
                            }
                        }
                    }
                    if !active {
                        let (lock, cvar) = &*latest;
                        if let Ok(mut guard) = lock.lock() {
                            *guard = None;
                            cvar.notify_all();
                        }
                    }
                }
                PwCommand::SwitchNode {
                    node_id,
                    portal_size,
                    reply_tx,
                } => {
                    drop(active_stream.take());
                    let (lock, cvar) = &*latest;
                    if let Ok(mut guard) = lock.lock() {
                        *guard = None;
                        cvar.notify_all();
                    }
                    if let Ok(mut guard) = runtime.cursor_state.lock() {
                        *guard = WaylandCursorState::default();
                        runtime.cursor_pending.store(false, Ordering::Release);
                    }
                    match connect_active_stream(
                        &core,
                        &mainloop,
                        &runtime,
                        &latest,
                        PwStreamSpec {
                            node_id,
                            portal_size,
                            cursor_metadata,
                            gen,
                        },
                        StreamReadyReply::Sync(reply_tx.clone()),
                    ) {
                        Ok(next) => {
                            *active_stream.borrow_mut() = Some(next);
                        }
                        Err(err) => {
                            let _ = reply_tx.send(Err(err));
                        }
                    }
                }
            }
        });

        mainloop.run();
        Ok(())
    })();

    if let Err(err) = res {
        warn!(target: crate::LOG_TARGET, generation = gen, error = %err, "PipeWire capture loop failed");
    }
    if !runtime.shutdown.load(Ordering::Acquire) {
        runtime.invalidate(gen, "PipeWire mainloop exited");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WaylandPipeWireCapturer;
    use localdesk_core::{GpuCaptureSurface, ScreenCapturer};
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Pool(Arc<AtomicUsize>);
    #[derive(Debug)]
    struct Lease(Arc<AtomicUsize>, Vec<u8>);

    impl PinnedFramePool for Pool {
        fn acquire(&self, bytes: usize) -> Option<Box<dyn PinnedFrameBuffer>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Some(Box::new(Lease(self.0.clone(), vec![0; bytes])))
        }
    }
    impl Drop for Lease {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }
    impl PinnedFrameBuffer for Lease {
        fn as_mut_slice(&mut self) -> &mut [u8] { &mut self.1 }
        fn into_surface(self: Box<Self>) -> Arc<dyn GpuCaptureSurface> { Arc::<Self>::from(self) }
    }
    impl GpuCaptureSurface for Lease {
        fn device_generation(&self) -> u64 { 0 }
        fn pinned_bgra(&self) -> Option<&[u8]> { Some(&self.1) }
        fn download_bgra(&self) -> Result<Vec<u8>> { Ok(self.1.clone()) }
    }

    #[test]
    fn wayland_latest_slot_eviction_returns_pinned_slot_without_leak() -> Result<()> {
        let rt = WaylandRuntime::new_for_test(1, true);
        let mut cap = WaylandPipeWireCapturer {
            runtime: rt.clone(), recovery_task: None, sleep_watcher_task: None,
        };
        let pool = Arc::new(Pool::default());
        let live = pool.0.clone();
        cap.set_pinned_frame_pool(Some(pool));
        let acquire = || Pixels::acquire(&rt.pinned_pool, &rt.recycled_bufs, 16);
        let publish = |mut pixels: Pixels, seq| {
            pixels.as_mut_slice().fill(seq as u8);
            pixels.publish(&rt.latest, &rt.recycled_bufs, &rt.pinned_pool, seq, (2, 2), 8);
        };
        for seq in 0..100 {
            publish(acquire(), seq);
            assert_eq!(live.load(Ordering::Relaxed), 1);
        }
        assert_eq!(cap.next_frame()?.context("CPU compatibility")?.data, [99; 16]);
        assert_eq!(live.load(Ordering::Relaxed), 0);
        publish(acquire(), 100);
        let held = cap.next_captured_frame()?.context("missing surface")?;
        assert!(matches!(held, CapturedFrame::Gpu(_)));
        publish(acquire(), 101);
        let in_flight = acquire();
        cap.set_pinned_frame_pool(None);
        publish(in_flight, 102);
        assert!(rt.latest.0.lock().is_ok_and(|f| f.is_none()));
        assert!(matches!(acquire(), Pixels::Cpu(_)));
        assert_eq!(live.load(Ordering::Relaxed), 1);
        drop(held);
        assert_eq!(live.load(Ordering::Relaxed), 0);
        Ok(())
    }
}
