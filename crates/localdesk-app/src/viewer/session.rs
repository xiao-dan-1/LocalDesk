//! Session workers, reconnect supervision and desktop or headless startup.

use super::{
    connect_client_session,
    display::ViewerRenderPref,
    input::{run_control_writer, ControlTx},
    is_non_retryable_connect_error,
    publication::SessionFramePublisher,
    push_recycled_frame_buf,
    reads::InFlightVideoReads,
    reorder::VIDEO_STALL_TIMEOUT,
    sdl_loop::run_sdl_inner,
    shared::wake_viewer_latest,
    telemetry::ConnState,
    LatestFrameSlot, ReconnectPolicy, RemoteCursorState, VideoReorderBuffer, ViewerLatest,
    ViewerOptions, ViewerTelemetryCounters, ViewerTelemetryMeta, ViewerTelemetryRecorder,
    ViewerUiShared,
};
use crate::decode_profile::Profile;
use crate::observability::chroma_tag;
use crate::pli::PliRequest;
use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{CursorBitmap, EncodedPacket, LatencyStats, VideoDecoder};
use localdesk_media::{DecodedFrame, FfmpegH264Decoder};
use localdesk_proto::{
    unix_now_us, ChromaFormat, ControlMsg, DatagramMsg, DatagramSeqGuard, VideoCodec,
    MAX_CURSOR_DIM, MAX_CURSOR_IMAGE_BYTES,
};
use localdesk_transport::{ClientSession, DisconnectKind, SessionHandle, CLOSE_CODE_NORMAL};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[derive(Clone)]
pub(crate) struct WelcomeInfo {
    pub(crate) host_name: String,
    pub(crate) stream_w: u32,
    pub(crate) stream_h: u32,
    pub(crate) host_codec: VideoCodec,
    raw_encoder_name: String,
    stream_chroma: ChromaFormat,
    pub(crate) encoder_label: String,
}

pub(crate) fn parse_welcome_info(welcome: ControlMsg, fallback_label: &str) -> Result<WelcomeInfo> {
    match welcome {
        ControlMsg::Welcome {
            host_name,
            width,
            height,
            codec,
            encoder_name,
            chroma,
            ..
        } => {
            let chroma_tag = chroma_tag(chroma);
            let encoder_label = if encoder_name.is_empty() {
                fallback_label.to_string()
            } else {
                format!("{encoder_name} {chroma_tag}")
            };
            let raw_encoder_name = if encoder_name.is_empty() {
                fallback_label.to_string()
            } else {
                encoder_name
            };
            Ok(WelcomeInfo {
                host_name,
                stream_w: width,
                stream_h: height,
                host_codec: codec,
                raw_encoder_name,
                stream_chroma: chroma,
                encoder_label,
            })
        }
        other => bail!("unexpected welcome message: {other:?}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SupervisorEvent {
    Connected(u64),
    Reconnecting(u32),
    Stopped(DisconnectKind),
}

pub(crate) struct SessionWorkers {
    publisher: Arc<SessionFramePublisher>,
    pub(crate) conn_handle: SessionHandle,
    pub(crate) ctrl_out_tx: ControlTx,
    pub(crate) datagrams_enabled: bool,
    pub(crate) telemetry_meta: ViewerTelemetryMeta,
    pub(crate) telemetry_counters: Arc<ViewerTelemetryCounters>,
    session_stop: Arc<AtomicBool>,
    ctrl_send_task: tokio::task::JoinHandle<()>,
    ctrl_recv_task: tokio::task::JoinHandle<()>,
    dgram_recv_task: Option<tokio::task::JoinHandle<()>>,
    bulk_send_task: tokio::task::JoinHandle<()>,
    bulk_recv_task: tokio::task::JoinHandle<()>,
    ping_task: tokio::task::JoinHandle<()>,
    video_recv_task: tokio::task::JoinHandle<()>,
    decode_task: tokio::task::JoinHandle<()>,
}

impl SessionWorkers {
    fn retire(&self, close_reason: &[u8]) {
        self.publisher.invalidate();
        self.session_stop.store(true, Ordering::Release);
        self.conn_handle.close(CLOSE_CODE_NORMAL, close_reason);
        self.video_recv_task.abort();
        self.decode_task.abort();
        self.ping_task.abort();
        if let Some(ref t) = self.dgram_recv_task {
            t.abort();
        }
        self.bulk_send_task.abort();
        self.bulk_recv_task.abort();
        self.ctrl_send_task.abort();
        self.ctrl_recv_task.abort();
    }

    pub(crate) async fn abort_and_close(mut self, close_reason: &[u8]) {
        self.retire(close_reason);

        // A handle selected by the supervisor has already yielded its output.
        // Join any still-running workers before reusing the shared UI state.
        for task in [
            &mut self.video_recv_task,
            &mut self.ping_task,
            &mut self.bulk_send_task,
            &mut self.bulk_recv_task,
            &mut self.ctrl_send_task,
            &mut self.ctrl_recv_task,
            &mut self.decode_task,
        ]
        .into_iter()
        .chain(self.dgram_recv_task.iter_mut())
        {
            if !task.is_finished() {
                let _ = task.await;
            }
        }
    }
}

impl Drop for SessionWorkers {
    fn drop(&mut self) {
        if self.publisher.is_current() {
            self.retire(b"viewer workers dropped");
        }
    }
}

pub(super) fn normalize_cursor_pos(x: f32, y: f32) -> Option<(f32, f32)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
}

fn apply_remote_cursor_pos(
    remote_cursor: &Mutex<RemoteCursorState>,
    latest: &ViewerLatest,
    x: f32,
    y: f32,
    visible: bool,
) {
    if let Some(pos) = normalize_cursor_pos(x, y) {
        let mut should_wake = false;
        if let Ok(mut guard) = remote_cursor.lock() {
            guard.pos = Some(pos);
            guard.pos_version = guard.pos_version.wrapping_add(1);
            guard.visible = visible;
            if guard.active {
                guard.dirty = true;
                should_wake = true;
            }
        }
        if should_wake {
            wake_viewer_latest(latest, false);
        }
    }
}

pub(crate) fn spawn_session_workers(
    session: ClientSession,
    info: &WelcomeInfo,
    decoder: FfmpegH264Decoder,
    peer_addr: SocketAddr,
    shared: &ViewerUiShared,
    wake_ui_on_stop: bool,
) -> SessionWorkers {
    let decoder_name = decoder.name().to_string();
    let conn_handle = session.handle();
    let dgram_rx = session.datagram_receiver();
    let datagrams_enabled = session.datagrams_enabled();
    let bulk_tx = session.bulk_sender();
    let bulk_rx = session.bulk_receiver();
    let decoder_slot = Arc::new(Mutex::new(decoder_name));
    let telemetry_meta = ViewerTelemetryMeta {
        peer: peer_addr.to_string(),
        width: info.stream_w,
        height: info.stream_h,
        chroma: info.stream_chroma,
        encoder: info.raw_encoder_name.clone(),
        decoder: Arc::clone(&decoder_slot),
    };
    let telemetry_counters = Arc::new(ViewerTelemetryCounters::default());
    let publisher = Arc::new(SessionFramePublisher::start(
        shared,
        decoder_slot,
        Arc::clone(&telemetry_counters),
    ));
    let session_stop = Arc::new(AtomicBool::new(false));

    let control_tx = session.control_tx;
    let mut control_rx = session.control_rx;
    let video_rx = session.video;

    let (ctrl_out_tx, ctrl_out_rx) = ControlTx::channel();

    let stop_dgram_rx = Arc::clone(&session_stop);
    let cursor_dgram_rx = Arc::clone(&shared.remote_cursor);
    let latest_dgram_rx = Arc::clone(&shared.latest);
    let dgram_recv_task = dgram_rx.map(|rx| {
        tokio::spawn(async move {
            let mut seq_guard = DatagramSeqGuard::default();
            loop {
                if stop_dgram_rx.load(Ordering::Relaxed) {
                    break;
                }
                match rx.recv_datagram().await {
                    Ok(DatagramMsg::CursorPos {
                        seq,
                        x,
                        y,
                        visible,
                    }) => {
                        if seq_guard.accept(seq) {
                            apply_remote_cursor_pos(
                                &cursor_dgram_rx,
                                &latest_dgram_rx,
                                x,
                                y,
                                visible,
                            );
                        }
                    }
                    Ok(DatagramMsg::MouseMoveAbs(_)) => {}
                    Err(_) => break,
                }
            }
        })
    });

    let ctrl_send_task = tokio::spawn(run_control_writer(
        control_tx,
        ctrl_out_rx,
        Arc::clone(&session_stop),
        Arc::clone(&telemetry_counters),
    ));

    let bulk_send_task = tokio::spawn(Arc::clone(&shared.outgoing_clip_png_slot).send_images(
        bulk_tx,
        Arc::clone(&session_stop),
        "viewer->host",
    ));

    let stop_bulk_rx = Arc::clone(&session_stop);
    let in_png_slot = Arc::clone(&shared.incoming_clip_png);
    let latest_bulk_rx = Arc::clone(&shared.latest);
    let bulk_recv_task = tokio::spawn(async move {
        while let Some(png) = crate::bulk::next_image(&bulk_rx, &stop_bulk_rx, "viewer").await {
            if let Ok(mut guard) = in_png_slot.lock() {
                *guard = Some(png);
            }
            wake_viewer_latest(&latest_bulk_rx, false);
        }
    });

    let stop_ctrl_rx = Arc::clone(&session_stop);
    let offset_ctrl_rx = Arc::clone(&shared.clock_offset_us);
    let clip_ctrl_rx = Arc::clone(&shared.incoming_clip);
    let counters_ctrl_rx = Arc::clone(&telemetry_counters);
    let locked_ctrl_rx = Arc::clone(&shared.host_locked);
    let input_block_ctrl_rx = Arc::clone(&shared.input_block_reason);
    let latest_ctrl_rx = Arc::clone(&shared.latest);
    let cursor_ctrl_rx = Arc::clone(&shared.remote_cursor);
    let resolution = Arc::clone(&shared.resolution);
    let display_meta_ctrl_rx = Arc::clone(&shared.display_meta);
    let monitor_dirty_ctrl_rx = Arc::clone(&shared.monitor_meta_dirty);
    let ui_closed_ctrl_rx = Arc::clone(&shared.ui_closed);
    let ctrl_recv_task = tokio::spawn(async move {
        loop {
            let msg = match control_rx.recv_control().await {
                Ok(msg) => msg,
                Err(err) => {
                    if !stop_ctrl_rx.load(Ordering::Acquire)
                        && !ui_closed_ctrl_rx.load(Ordering::Acquire)
                    {
                        warn!(target: super::LOG_TARGET, error = %err, "viewer control channel closed; ending session");
                    } else {
                        debug!(target: super::LOG_TARGET, error = %err, "viewer control channel closed");
                    }
                    break;
                }
            };
            match msg {
                ControlMsg::Pong { client_us, host_us } => {
                    let t3 = unix_now_us();
                    let Ok(mut clock) = counters_ctrl_rx.probe_clock.lock() else {
                        continue;
                    };
                    let (best_offset, best_rtt) = clock.record_pong(client_us, host_us, t3);
                    offset_ctrl_rx.store(best_offset, Ordering::Release);
                    debug!(target: super::LOG_TARGET,
                        best_offset_us = best_offset,
                        best_rtt_us = best_rtt,
                        "updated clock offset"
                    );
                }
                ControlMsg::ClipboardText(text) => {
                    if let Ok(mut guard) = clip_ctrl_rx.lock() {
                        *guard = Some(text);
                    }
                }
                ControlMsg::CursorShape {
                    shape_hash,
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    rgba,
                    visible,
                } => {
                    let expected = (width as usize)
                        .saturating_mul(height as usize)
                        .saturating_mul(4);
                    if width > 0
                        && height > 0
                        && width <= MAX_CURSOR_DIM
                        && height <= MAX_CURSOR_DIM
                        && expected <= MAX_CURSOR_IMAGE_BYTES
                        && rgba.len() == expected
                    {
                        if let Ok(mut guard) = cursor_ctrl_rx.lock() {
                            guard.active = true;
                            guard.visible = visible;
                            guard.shape = Some(Arc::new(CursorBitmap {
                                shape_hash,
                                width,
                                height,
                                hotspot_x: hotspot_x.clamp(0, width.saturating_sub(1) as i32),
                                hotspot_y: hotspot_y.clamp(0, height.saturating_sub(1) as i32),
                                rgba,
                            }));
                            guard.shape_version = guard.shape_version.wrapping_add(1);
                            guard.dirty = true;
                        }
                        debug!(target: super::LOG_TARGET,
                            shape_hash,
                            width,
                            height,
                            hotspot_x,
                            hotspot_y,
                            visible,
                            "received remote cursor shape"
                        );
                        wake_viewer_latest(&latest_ctrl_rx, false);
                    }
                }
                ControlMsg::CursorPos { x, y, visible } => {
                    apply_remote_cursor_pos(&cursor_ctrl_rx, &latest_ctrl_rx, x, y, visible);
                }
                ControlMsg::HostStatus { locked, can_unlock } => {
                    let prev = locked_ctrl_rx.swap(locked, Ordering::AcqRel);
                    if locked != prev {
                        if locked {
                            if can_unlock {
                                warn!(target: super::LOG_TARGET,
                                    addr = %peer_addr,
                                    can_unlock,
                                    "remote host screen is locked; run: localdesk unlock --addr {peer_addr}"
                                );
                            } else {
                                warn!(target: super::LOG_TARGET,
                                    addr = %peer_addr,
                                    can_unlock,
                                    "remote host capture unavailable (locked without GDM unlock, recovering, or awaiting local portal consent); check host logs or run 'localdesk doctor' on host"
                                );
                            }
                        } else {
                            info!(target: super::LOG_TARGET, "remote host screen unlocked/restored; resuming stream");
                        }
                        wake_viewer_latest(&latest_ctrl_rx, false);
                    }
                }
                ControlMsg::InputBlockStatus { blocked, reason } => {
                    let next = if blocked { Some(reason) } else { None };
                    let changed = if let Ok(mut g) = input_block_ctrl_rx.lock() {
                        if *g != next {
                            *g = next.clone();
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if changed {
                        if let Some(ref why) = next {
                            warn!(target: super::LOG_TARGET,
                                addr = %peer_addr,
                                reason = %why,
                                "remote host input injection blocked ({why}); run host as administrator (-RunLevel Highest) or switch away from elevated window"
                            );
                        } else {
                            info!(target: super::LOG_TARGET, "remote host input injection unblocked");
                        }
                        wake_viewer_latest(&latest_ctrl_rx, false);
                    }
                }
                ControlMsg::ResolutionMatchResult {
                    applied,
                    width,
                    height,
                    reason,
                } => {
                    if applied {
                        info!(target: super::LOG_TARGET, applied, width, height, %reason, "host resolution matched");
                    } else {
                        warn!(target: super::LOG_TARGET, applied, width, height, %reason, "host resolution unchanged");
                    }
                }
                ControlMsg::MonitorList {
                    monitors,
                    active_index,
                } => {
                    if let Some(active) = monitors.iter().find(|m| m.index == active_index) {
                        if let Ok(mut request) = resolution.lock() {
                            request.initial_monitor((active.width, active.height));
                        }
                    }
                    let count = monitors.len();
                    if let Ok(mut meta) = display_meta_ctrl_rx.lock() {
                        meta.monitors = monitors;
                        meta.active_monitor = active_index;
                    }
                    if let Ok(mut guard) = cursor_ctrl_rx.lock() {
                        guard.visible = false;
                        guard.dirty = true;
                    }
                    monitor_dirty_ctrl_rx.store(true, Ordering::Release);
                    info!(target: super::LOG_TARGET, count, active_index, "updated remote host monitor list");
                    wake_viewer_latest(&latest_ctrl_rx, false);
                }
                _ => {}
            }
        }
        stop_ctrl_rx.store(true, Ordering::Release);
        if wake_ui_on_stop {
            ui_closed_ctrl_rx.store(true, Ordering::Release);
        }
        wake_viewer_latest(&latest_ctrl_rx, true);
    });

    let ping_ctrl_tx = ctrl_out_tx.clone();
    let ping_stop = Arc::clone(&session_stop);
    let ping_ui_closed = Arc::clone(&shared.ui_closed);
    let ping_task = tokio::spawn(async move {
        // Send 3 fast initial probes so HUD/headless clock offset converges within ~200ms.
        for i in 0..3u8 {
            if ping_stop.load(Ordering::Acquire) || ping_ui_closed.load(Ordering::Acquire) {
                return;
            }
            if ping_ctrl_tx
                .send(ControlMsg::Ping {
                    client_us: unix_now_us(),
                })
                .is_err()
            {
                return;
            }
            if i < 2 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        while !ping_stop.load(Ordering::Acquire) && !ping_ui_closed.load(Ordering::Acquire) {
            interval.tick().await;
            if ping_ctrl_tx
                .send(ControlMsg::Ping {
                    client_us: unix_now_us(),
                })
                .is_err()
            {
                break;
            }
        }
    });

    let (video_pkt_tx, mut video_pkt_rx) = mpsc::channel::<EncodedPacket>(4);
    let stop_recv = Arc::clone(&session_stop);
    let counters_recv = Arc::clone(&telemetry_counters);
    let ctrl_pli_recv = ctrl_out_tx.clone();
    let video_recv_task = tokio::spawn(async move {
        let mut reorder = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let mut in_flight = InFlightVideoReads::new();
        let mut min_idr_stream_id: Option<u64> = None;
        let mut accept_closed = false;

        loop {
            if stop_recv.load(Ordering::Acquire) || (accept_closed && in_flight.is_empty()) {
                break;
            }
            let (allow_accept, wakeup) = reorder.receive_plan(in_flight.len(), Instant::now());
            // Drain already completed reads before timing out or opening another stream.
            // This branch can run at most MAX_CONCURRENT_VIDEO_RECV times without an accept.
            tokio::select! {
                biased;
                Some(joined) = in_flight.join_next(), if !in_flight.is_empty() => {
                    let (sid, sidx, res) = match joined {
                        Ok(triple) => triple,
                        Err(err) => {
                            warn!(target: super::LOG_TARGET, error = %err, "video receive stream task panicked");
                            continue;
                        }
                    };
                    // The IDR already accounted for these streams, even if read won the cancel race.
                    if min_idr_stream_id.is_some_and(|idr_sid| sid < idr_sid) {
                        continue;
                    }
                    match res {
                        Ok(Some(pkt)) => {
                            let out = reorder.push(pkt, sidx, sid, Instant::now());
                            if out.dropped > 0 {
                                counters_recv
                                    .seq_gap_dropped
                                    .fetch_add(out.dropped, Ordering::Relaxed);
                            }
                            if let Some(idr_sid) = out.supersede_below_stream_id {
                                min_idr_stream_id = Some(
                                    min_idr_stream_id.map_or(idr_sid, |prev| prev.max(idr_sid)),
                                );
                                in_flight.cancel_below(idr_sid);
                            }
                            for ready_pkt in out.ready {
                                counters_recv
                                    .video_bytes
                                    .fetch_add(ready_pkt.payload.len() as u64, Ordering::Relaxed);
                                counters_recv.frames_received.fetch_add(1, Ordering::Relaxed);
                                if ready_pkt.header.is_keyframe {
                                    counters_recv.idr_frames.fetch_add(1, Ordering::Relaxed);
                                }
                                if video_pkt_tx.send(ready_pkt).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Ok(None) => {} // Locally cancelled for saturation or supersession.
                        Err(err) => {
                            debug!(target: super::LOG_TARGET, stream_id = sid, error = %err, "video stream read ended");
                            if !accept_closed && !video_rx.is_closed() {
                                reorder.read_failed(sidx, Instant::now());
                            }
                        }
                    }
                }
                _ = crate::deadline::wait_until(wakeup.map(tokio::time::Instant::from_std)) => {
                    let action = reorder.poll_stall(Instant::now());
                    if action.cancel_oldest {
                        if let Some(sid) = in_flight.cancel_oldest() {
                            debug!(target: super::LOG_TARGET, stream_id = sid, "releasing stalled video reader");
                        }
                    }
                    if action.request_keyframe && !accept_closed && !video_rx.is_closed() {
                        warn!(target: super::LOG_TARGET, "video stream reorder stall; requesting keyframe");
                        let request = action.failed_stream
                            .map_or(PliRequest::ReorderStall, PliRequest::FailedStream);
                        let _ = ctrl_pli_recv.send(request.message());
                    }
                }
                accepted = video_rx.accept_video_stream(), if !accept_closed && allow_accept => {
                    match accepted {
                        Ok(mut incoming) => {
                            let sid = incoming.stream_id();
                            let sidx = incoming.stream_index();
                            if min_idr_stream_id.is_some_and(|idr_sid| sid < idr_sid) {
                                incoming.stop(0);
                                continue;
                            }
                            in_flight.spawn(sid, sidx, |cancel| async move {
                                tokio::select! {
                                    res = incoming.read_frame() => res.map(Some),
                                    _ = cancel => {
                                        incoming.stop(0);
                                        Ok(None)
                                    }
                                }
                            });
                        }
                        Err(err) => {
                            debug!(target: super::LOG_TARGET, error = %err, "video receive accept ended");
                            accept_closed = true;
                        }
                    }
                }
            }
        }
    });

    let frames = Arc::clone(&publisher);
    let stop_rx = Arc::clone(&session_stop);
    let ui_closed_rx = Arc::clone(&shared.ui_closed);
    let ctrl_pli = ctrl_out_tx.clone();
    let recycle_rx = Arc::clone(&shared.recycle_pool);
    let profile = shared.profile.clone();
    let prefer_cuda_rx = Arc::clone(&shared.prefer_cuda_zero_copy);
    // Run synchronous FFmpeg/CUDA decode off Tokio worker threads so async QUIC
    // stream accepts keep draining without holding MAX_STREAMS credits or inflating recv_us.
    let decode_task = tokio::task::spawn_blocking(move || {
        let mut decoder = decoder;
        // This task is the only writer of the session's decoder label.
        let mut published_name = decoder.name();

        while let Some(pkt) = video_pkt_rx.blocking_recv() {
            if stop_rx.load(Ordering::Acquire) {
                break;
            }

            if pkt.header.codec != decoder.codec() {
                let from_codec = decoder.codec();
                match FfmpegH264Decoder::new_for_codec(pkt.header.codec) {
                    Ok(new_dec) => {
                        info!(target: super::LOG_TARGET,
                            ?from_codec,
                            to_codec = ?pkt.header.codec,
                            active = new_dec.name(),
                            "rebuilt video decoder for packet codec change"
                        );
                        decoder = new_dec;
                    }
                    Err(err) => {
                        warn!(target: super::LOG_TARGET,
                            ?from_codec,
                            to_codec = ?pkt.header.codec,
                            error = %err,
                            "failed to switch video decoder codec"
                        );
                    }
                }
            }

            if let Ok(mut pool) = recycle_rx.lock() {
                while let Some(buf) = pool.pop() {
                    decoder.recycle_buffer(buf);
                }
            }

            let mut sample = profile.start(&pkt);
            let decode_start_us = unix_now_us();
            let requested_cuda = prefer_cuda_rx.load(Ordering::Acquire);
            match decoder.decode_frame_with_profile(
                &pkt,
                requested_cuda,
                sample.as_mut().map(|p| p.decode()),
            ) {
                Ok((frame, ts)) => {
                    if let Some(p) = &mut sample {
                        p.decoded(decode_start_us, frame.width(), frame.height());
                    }
                    let disable_cuda = cfg!(target_os = "windows")
                        && requested_cuda
                        && matches!(frame, DecodedFrame::Cpu(_));
                    let name = decoder.name();
                    if !frames.publish(
                        (frame, ts, decode_start_us, sample),
                        (name != published_name).then_some(name),
                        disable_cuda,
                    ) {
                        break;
                    }
                    published_name = name;
                }
                Err(err) => {
                    if !frames.record_error() {
                        break;
                    }
                    warn!(target: super::LOG_TARGET,
                        seq = pkt.header.seq,
                        error = %err,
                        "video decode failed; requesting keyframe"
                    );
                    let _ = ctrl_pli.send(PliRequest::DecoderError.message());
                }
            }
        }

        stop_rx.store(true, Ordering::Release);
        frames.finish(wake_ui_on_stop.then_some(ui_closed_rx.as_ref()));
    });

    SessionWorkers {
        publisher,
        conn_handle,
        ctrl_out_tx,
        datagrams_enabled,
        telemetry_meta,
        telemetry_counters,
        session_stop,
        ctrl_send_task,
        ctrl_recv_task,
        dgram_recv_task,
        bulk_send_task,
        bulk_recv_task,
        ping_task,
        video_recv_task,
        decode_task,
    }
}

async fn wait_ui_abort_or_sleep(
    delay: Duration,
    ui_closed: &AtomicBool,
    ui_closed_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if ui_closed.load(Ordering::Acquire) {
        return true;
    }
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return ui_closed.load(Ordering::Acquire),
            res = ui_closed_rx.changed() => {
                if ui_closed.load(Ordering::Acquire) || res.is_err() {
                    return true;
                }
            }
        }
    }
}

pub(super) async fn supervise_session_lifecycle(
    opts: ViewerOptions,
    initial: (ClientSession, WelcomeInfo, FfmpegH264Decoder),
    shared: Arc<ViewerUiShared>,
    mut ui_closed_rx: tokio::sync::watch::Receiver<bool>,
    telemetry_mode: &'static str,
    policy: ReconnectPolicy,
    event_tx: Option<mpsc::UnboundedSender<SupervisorEvent>>,
) {
    let mut policy = policy;
    let mut session_id: u64 = 1;
    let (mut cur_session, mut cur_info, mut cur_decoder) = initial;

    'supervisor: loop {
        shared.host_locked.store(false, Ordering::Release);
        if let Ok(mut g) = shared.input_block_reason.lock() {
            *g = None;
        }
        if let Ok(mut g) = shared.remote_cursor.lock() {
            *g = RemoteCursorState::default();
        }
        if let Ok(mut g) = shared.display_meta.lock() {
            g.host_name = cur_info.host_name.clone();
            g.encoder_label = cur_info.encoder_label.clone();
        }
        if let Ok(mut b) = shared.reconnect_banner.lock() {
            *b = None;
        }

        let v4 = cur_session.resolution_match_enabled();
        let mut workers = spawn_session_workers(
            cur_session,
            &cur_info,
            cur_decoder,
            opts.addr,
            &shared,
            false,
        );
        if let Ok(mut slot) = shared.ctrl_slot.lock() {
            *slot = Some(workers.ctrl_out_tx.clone());
        }
        if let Ok(mut request) = shared.resolution.lock() {
            request.connected(
                opts.match_resolution,
                v4,
                (cur_info.stream_w, cur_info.stream_h),
                &workers.ctrl_out_tx,
            );
        }
        if shared.stream_paused.load(Ordering::Acquire) {
            let _ = workers
                .ctrl_out_tx
                .send(ControlMsg::SetStreaming { paused: true });
        }
        if let Ok(mut rec) = shared.recorder_slot.lock() {
            *rec = Some(ViewerTelemetryRecorder::new(
                session_id,
                telemetry_mode,
                workers.telemetry_meta.clone(),
                workers.conn_handle.clone(),
                Arc::clone(&workers.telemetry_counters),
                Arc::clone(&shared.clock_offset_us),
            ));
        }
        shared.conn_state.store(ConnState::Connected, Ordering::Release);
        wake_viewer_latest(&shared.latest, true);
        if let Some(ref tx) = event_tx {
            let _ = tx.send(SupervisorEvent::Connected(session_id));
        }

        tokio::select! {
            _ = &mut workers.decode_task => {}
            _ = &mut workers.ctrl_recv_task => {}
            _ = &mut workers.ctrl_send_task => {}
            _ = ui_closed_rx.changed(), if !*ui_closed_rx.borrow() => {}
        }

        let kind = workers.conn_handle.disconnect_kind();
        workers.abort_and_close(b"viewer session ended").await;
        if let Ok(mut request) = shared.resolution.lock() {
            request.disconnected();
        }
        if let Ok(mut slot) = shared.ctrl_slot.lock() {
            *slot = None;
        }
        if let Ok(mut rec) = shared.recorder_slot.lock() {
            if let Some(r) = rec.take() {
                r.emit_session_end();
            }
        }

        if shared.ui_closed.load(Ordering::Acquire) {
            if let Some(ref tx) = event_tx {
                let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::LocalClose));
            }
            break;
        }

        if !opts.auto_reconnect || !kind.is_retryable() {
            match &kind {
                DisconnectKind::EvictedByTakeover => {
                    warn!(target: super::LOG_TARGET, "viewer session evicted by another viewer takeover; not reconnecting");
                }
                DisconnectKind::AuthRejected | DisconnectKind::ProtocolError => {
                    warn!(target: super::LOG_TARGET, ?kind, "viewer session terminated without reconnect");
                }
                DisconnectKind::LocalClose => {
                    info!(target: super::LOG_TARGET, "viewer session closed locally");
                }
                DisconnectKind::Recoverable(reason) => {
                    info!(target: super::LOG_TARGET, %reason, "viewer disconnected (--no-reconnect active)");
                }
            }
            shared.ui_closed.store(true, Ordering::Release);
            wake_viewer_latest(&shared.latest, true);
            if let Some(ref tx) = event_tx {
                let _ = tx.send(SupervisorEvent::Stopped(kind));
            }
            break;
        }

        warn!(target: super::LOG_TARGET, ?kind, "viewer connection lost; starting auto-reconnect");
        shared.conn_state.store(ConnState::Reconnecting, Ordering::Release);
        shared.host_locked.store(false, Ordering::Release);
        if let Ok(mut g) = shared.input_block_reason.lock() {
            *g = None;
        }
        if let Ok(mut g) = shared.remote_cursor.lock() {
            *g = RemoteCursorState::default();
        }
        if let Ok(mut b) = shared.reconnect_banner.lock() {
            *b = Some("RECONNECTING...".to_string());
        }
        wake_viewer_latest(&shared.latest, true);

        loop {
            let (attempt, delay) = policy.next_delay();
            if let Ok(mut b) = shared.reconnect_banner.lock() {
                *b = Some(format!(
                    "RECONNECTING #{attempt} ({:.1}s)",
                    delay.as_secs_f64()
                ));
            }
            wake_viewer_latest(&shared.latest, false);
            if let Some(ref tx) = event_tx {
                let _ = tx.send(SupervisorEvent::Reconnecting(attempt));
            }

            if wait_ui_abort_or_sleep(delay, &shared.ui_closed, &mut ui_closed_rx).await {
                if let Some(ref tx) = event_tx {
                    let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::LocalClose));
                }
                break 'supervisor;
            }

            let connect_res = tokio::select! {
                res = connect_client_session(
                    opts.addr,
                    opts.fingerprint.as_deref(),
                    opts.token.as_deref(),
                    opts.alias.as_deref(),
                    opts.tofu,
                    opts.persist_known_host,
                    "localdesk-viewer",
                ) => res,
                _ = ui_closed_rx.changed(), if !*ui_closed_rx.borrow() => {
                    if let Some(ref tx) = event_tx {
                        let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::LocalClose));
                    }
                    break 'supervisor;
                }
            };

            match connect_res {
                Ok((sess, welcome)) => {
                    let info = match parse_welcome_info(welcome, &opts.encoder_label) {
                        Ok(i) => i,
                        Err(err) => {
                            warn!(target: super::LOG_TARGET, error = %err, "unexpected handshake welcome on reconnect; stopping");
                            shared.ui_closed.store(true, Ordering::Release);
                            wake_viewer_latest(&shared.latest, true);
                            if let Some(ref tx) = event_tx {
                                let _ = tx.send(SupervisorEvent::Stopped(
                                    DisconnectKind::ProtocolError,
                                ));
                            }
                            break 'supervisor;
                        }
                    };
                    let dec = match FfmpegH264Decoder::new_for_codec(info.host_codec) {
                        Ok(d) => d,
                        Err(err) => {
                            warn!(target: super::LOG_TARGET, error = %err, "failed to create decoder after reconnect; retrying");
                            sess.close("decoder init failed");
                            continue;
                        }
                    };
                    info!(target: super::LOG_TARGET,
                        attempt,
                        host_name = %info.host_name,
                        stream_w = info.stream_w,
                        stream_h = info.stream_h,
                        decoder = %dec.name(),
                        "viewer reconnected to host"
                    );
                    policy.reset();
                    session_id = session_id.saturating_add(1);
                    cur_session = sess;
                    cur_info = info;
                    cur_decoder = dec;
                    break;
                }
                Err(err) => {
                    if is_non_retryable_connect_error(&err) {
                        warn!(target: super::LOG_TARGET, error = %err, "non-retryable reconnect failure; stopping");
                        shared.ui_closed.store(true, Ordering::Release);
                        wake_viewer_latest(&shared.latest, true);
                        if let Some(ref tx) = event_tx {
                            let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::AuthRejected));
                        }
                        break 'supervisor;
                    }
                    warn!(target: super::LOG_TARGET, attempt, error = %err, "reconnect attempt failed; backing off");
                }
            }
        }
    }
}

pub async fn run_viewer(opts: ViewerOptions) -> Result<()> {
    let profile = Profile::from_env()?;
    // Pre-initialize shared HW decode device (e.g. CUDA/D3D11VA) before handshake
    // so cold device startup never stalls early frames in the QUIC receive buffer.
    let _ = tokio::task::spawn_blocking(localdesk_media::prewarm_hw_decoder).await;

    let (session, welcome) = connect_client_session(
        opts.addr,
        opts.fingerprint.as_deref(),
        opts.token.as_deref(),
        opts.alias.as_deref(),
        opts.tofu,
        opts.persist_known_host,
        "localdesk-viewer",
    )
    .await?;

    let info = parse_welcome_info(welcome, &opts.encoder_label)?;
    let decoder = FfmpegH264Decoder::new_for_codec(info.host_codec)
        .with_context(|| format!("create {:?} decoder", info.host_codec))?;
    info!(target: super::LOG_TARGET,
        host_name = %info.host_name,
        stream_w = info.stream_w,
        stream_h = info.stream_h,
        ?info.host_codec,
        encoder_label = %info.encoder_label,
        decoder = %decoder.name(),
        "connected to host"
    );

    let mut shared = ViewerUiShared::new(info.host_name.clone(), info.encoder_label.clone());
    shared.profile = profile;
    if let Some(target_frames) = opts.headless_frames {
        let shared = Arc::new(shared);
        let workers =
            spawn_session_workers(session, &info, decoder, opts.addr, &shared, true);
        let ui_result = run_headless_loop(HeadlessLoopConfig {
            target_frames,
            host_name: info.host_name.clone(),
            stream_w: info.stream_w,
            stream_h: info.stream_h,
            encoder_label: info.encoder_label.clone(),
            latest: Arc::clone(&shared.latest),
            recycle_pool: Arc::clone(&shared.recycle_pool),
            closed: Arc::clone(&shared.ui_closed),
            clock_offset_us: Arc::clone(&shared.clock_offset_us),
            conn_handle: workers.conn_handle.clone(),
            meta: workers.telemetry_meta.clone(),
            counters: Arc::clone(&workers.telemetry_counters),
        })
        .await;
        workers.abort_and_close(b"viewer closed").await;
        return ui_result;
    }

    let pref = ViewerRenderPref::from_env();
    shared.prepare_desktop(pref);
    let shared = Arc::new(shared);
    let (ui_closed_tx, ui_closed_rx) = tokio::sync::watch::channel(false);
    let enable_input = opts.enable_input;
    let initial_fullscreen = opts.fullscreen;
    let initial_osd = opts.osd;
    let init_w = info.stream_w;
    let init_h = info.stream_h;
    let shared_sdl = Arc::clone(&shared);
    let mut sdl_handle = tokio::task::spawn_blocking(move || {
        let res = run_sdl_inner(
            init_w,
            init_h,
            enable_input,
            initial_fullscreen,
            initial_osd,
            pref,
            &shared_sdl,
        );
        shared_sdl.ui_closed.store(true, Ordering::Release);
        let _ = ui_closed_tx.send(true);
        res
    });

    let mut sup_handle = tokio::spawn(supervise_session_lifecycle(
        opts,
        (session, info, decoder),
        Arc::clone(&shared),
        ui_closed_rx,
        "sdl",
        ReconnectPolicy::default(),
        None,
    ));

    let sdl_res = (&mut sdl_handle).await.context("join SDL2 viewer thread")?;
    shared.ui_closed.store(true, Ordering::Release);
    let _ = (&mut sup_handle).await;
    sdl_res
}

struct HeadlessLoopConfig {
    target_frames: usize,
    host_name: String,
    stream_w: u32,
    stream_h: u32,
    encoder_label: String,
    latest: LatestFrameSlot,
    recycle_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    closed: Arc<AtomicBool>,
    clock_offset_us: Arc<AtomicI64>,
    conn_handle: SessionHandle,
    meta: ViewerTelemetryMeta,
    counters: Arc<ViewerTelemetryCounters>,
}

async fn run_headless_loop(cfg: HeadlessLoopConfig) -> Result<()> {
    let HeadlessLoopConfig {
        target_frames,
        host_name,
        mut stream_w,
        mut stream_h,
        encoder_label,
        latest,
        recycle_pool,
        closed,
        clock_offset_us,
        conn_handle,
        meta,
        counters,
    } = cfg;
    tokio::task::spawn_blocking(move || {
        let mut recorder = ViewerTelemetryRecorder::new(
            1,
            "headless",
            meta,
            conn_handle,
            counters,
            Arc::clone(&clock_offset_us),
        );
        let res = (|| -> Result<()> {
            let mut stats = LatencyStats::new(target_frames.max(120));
            let mut count = 0usize;
            let deadline = Instant::now() + Duration::from_secs(15);

            while count < target_frames {
                if Instant::now() > deadline {
                    bail!(
                        "headless loopback timed out after receiving {count}/{target_frames} frames"
                    );
                }
                let popped = latest.wait_and_take_frame(&closed, Duration::from_millis(50))?;
                if let Some((frame, mut ts, decode_start_us, mut sample)) = popped {
                    if let Some(p) = &mut sample {
                        p.take_for_ui();
                    }
                    let fw = frame.width();
                    let fh = frame.height();
                    if fw != stream_w || fh != stream_h {
                        info!(target: super::LOG_TARGET,
                            old_w = stream_w,
                            old_h = stream_h,
                            new_w = fw,
                            new_h = fh,
                            "headless viewer stream resolution changed"
                        );
                        stream_w = fw;
                        stream_h = fh;
                        recorder.update_resolution(stream_w, stream_h);
                    }
                    ts.present_us = unix_now_us();
                    if let Some(p) = &mut sample {
                        p.consumed("headless", ts);
                    }
                    if let Some(buf) = frame.into_recyclable_buffer() {
                        push_recycled_frame_buf(&recycle_pool, buf);
                    }
                    let offset = clock_offset_us.load(Ordering::Acquire);
                    stats.push_timestamps_with_decode_start(ts, offset, decode_start_us);
                    recorder.record_presented(ts, offset, decode_start_us);
                    count += 1;
                } else if closed.load(Ordering::Acquire) {
                    break;
                }
                recorder.maybe_emit_interval();
            }

            if count < target_frames {
                bail!("stream closed early after {count}/{target_frames} frames");
            }

            let report = stats
                .report()
                .ok_or_else(|| anyhow!("no latency samples collected"))?;
            println!(
                "HEADLESS_OK host={host_name} encoder={encoder_label} res={stream_w}x{stream_h} frames={} fps={:.1} enc_p50={:.2}ms enc_p95={:.2}ms net_p50={:.2}ms net_p95={:.2}ms dec_p50={:.2}ms dec_p95={:.2}ms total_p50={:.2}ms total_p95={:.2}ms",
                report.sample_count,
                report.fps,
                report.encode.p50_ms,
                report.encode.p95_ms,
                report.net.p50_ms,
                report.net.p95_ms,
                report.decode.p50_ms,
                report.decode.p95_ms,
                report.total.p50_ms,
                report.total.p95_ms
            );
            Ok(())
        })();
        recorder.emit_session_end();
        res
    })
    .await
    .context("join headless verification task")?
}
