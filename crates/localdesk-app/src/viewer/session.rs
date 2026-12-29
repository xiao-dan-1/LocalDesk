//! Desktop sinks retain the bounded packet queue, blocking decoder and frame publication.
use super::{
    connect_client_session,
    display::ViewerRenderPref,
    publication::SessionFramePublisher,
    push_recycled_frame_buf,
    sdl_loop::run_sdl_inner,
    shared::{lock_unpoison, wake_viewer_latest},
    LatestFrameSlot, ReconnectPolicy, ViewerOptions, ViewerTelemetryCounters, ViewerTelemetryMeta,
    ViewerTelemetryRecorder, ViewerUiShared,
};
use crate::decode_profile::Profile;
use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{EncodedPacket, LatencyStats, VideoDecoder};
use localdesk_media::{DecodedFrame, FfmpegH264Decoder};
use localdesk_proto::{unix_now_us, ControlMsg};
#[cfg(test)]
pub(super) use localdesk_session::normalize_cursor_pos;
pub(crate) use localdesk_session::{parse_welcome_info, SupervisorEvent, WelcomeInfo};
use localdesk_session::{
    ClientSessionEngine, ClientSessionHandle, PacketConsumeOutcome, SessionEvent, SessionEventSink,
    SupervisedSession, Supervision, VideoPacketSink,
};
use localdesk_transport::{ClientSession, SessionHandle};
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tracing::{info, warn};

struct DesktopDecodeSink(mpsc::Sender<EncodedPacket>);
impl VideoPacketSink for DesktopDecodeSink {
    async fn on_packet(&mut self, _: u64, packet: EncodedPacket) -> PacketConsumeOutcome {
        if self.0.send(packet).await.is_ok() {
            PacketConsumeOutcome::Consumed
        } else {
            PacketConsumeOutcome::Stop
        }
    }
}

struct DesktopEventSink {
    shared: Arc<ViewerUiShared>,
    standalone: bool,
}
impl SessionEventSink for DesktopEventSink {
    fn on_event(&self, event: SessionEvent) {
        let ui = &self.shared;
        match event {
            SessionEvent::Wake => wake_viewer_latest(&ui.latest, false),
            SessionEvent::Ended(_) if self.standalone => ui.mark_closed(),
            SessionEvent::Ended(_) => wake_viewer_latest(&ui.latest, true),
            SessionEvent::Monitors {
                monitors,
                active_index,
            } => {
                let mut meta = lock_unpoison(&ui.display.display_meta);
                meta.monitors = monitors;
                meta.active_monitor = active_index;
                ui.display.monitor_meta_dirty.store(true, Ordering::Release);
            }
            _ => {}
        }
    }
}

pub(crate) struct SessionWorkers {
    publisher: Arc<SessionFramePublisher>,
    engine: Option<ClientSessionEngine>,
    handle: ClientSessionHandle,
    pub(crate) telemetry_meta: ViewerTelemetryMeta,
    decode_task: tokio::task::JoinHandle<()>,
}
impl std::ops::Deref for SessionWorkers {
    type Target = ClientSessionHandle;
    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}
impl SessionWorkers {
    pub(crate) async fn abort_and_close(mut self, reason: &[u8]) {
        self.publisher.invalidate();
        self.decode_task.abort();
        if let Some(engine) = self.engine.take() {
            engine.abort_and_close(reason).await;
        }
        if !self.decode_task.is_finished() {
            let _ = (&mut self.decode_task).await;
        }
    }
}
impl Drop for SessionWorkers {
    fn drop(&mut self) {
        if self.publisher.is_current() {
            self.publisher.invalidate();
            self.decode_task.abort();
        }
    }
}

pub(crate) enum WorkerMode {
    Standalone,
    Desktop {
        session_id: u64,
        telemetry_mode: &'static str,
        match_resolution: bool,
    },
}

pub(crate) fn spawn_session_workers(
    session: ClientSession,
    info: &WelcomeInfo,
    decoder: FfmpegH264Decoder,
    peer_addr: SocketAddr,
    shared: &Arc<ViewerUiShared>,
    mode: WorkerMode,
) -> SessionWorkers {
    let decoder_name = decoder.name().to_string();

    let generation = match mode {
        WorkerMode::Desktop { session_id, .. } => session_id,
        _ => 1,
    };
    let resolution_v4 = session.resolution_match_enabled();
    let (engine, (publisher, telemetry_meta, decode_task)) = ClientSessionEngine::connect_once(
        session,
        info,
        shared.state.clone(),
        generation,
        |handle| {
            let conn_handle = &handle.conn_handle;
            let ctrl_out_tx = handle.ctrl_out_tx.clone();
            let session_stop = handle.session_stop.clone();
            let telemetry_counters = handle.telemetry_counters.clone();
            let decoder_slot = Arc::new(Mutex::new(decoder_name));
            let telemetry_meta = ViewerTelemetryMeta {
                peer: peer_addr.to_string(),
                width: info.stream_w,
                height: info.stream_h,
                chroma: info.stream_chroma,
                encoder: info.raw_encoder_name.clone(),
                decoder: Arc::clone(&decoder_slot),
            };

            let publisher = Arc::new(SessionFramePublisher::start(
                shared,
                decoder_slot,
                Arc::clone(&telemetry_counters),
            ));
            // Publish the channel before any worker can receive initial status or cursor packets.
            let recorder = match mode {
                WorkerMode::Desktop {
                    session_id,
                    telemetry_mode,
                    match_resolution,
                } => {
                    lock_unpoison(&shared.resolution).connected(
                        match_resolution,
                        resolution_v4,
                        (info.stream_w, info.stream_h),
                        &ctrl_out_tx,
                    );
                    Some(ViewerTelemetryRecorder::new(
                        session_id,
                        telemetry_mode,
                        telemetry_meta.clone(),
                        conn_handle.clone(),
                        Arc::clone(&telemetry_counters),
                        Arc::clone(&shared.clock_offset_us),
                    ))
                }
                WorkerMode::Standalone => None,
            };
            let wake_ui_on_stop = matches!(mode, WorkerMode::Standalone);
            if !shared.enter_connected(
                ctrl_out_tx.clone(),
                info.host_name.clone(),
                info.encoder_label.clone(),
                recorder,
            ) {
                lock_unpoison(&shared.resolution).disconnected();
                session_stop.store(true, Ordering::Release);
            } else if shared.stream_paused.load(Ordering::Acquire) {
                shared.send_control_msg(ControlMsg::SetStreaming { paused: true });
            }

            let (video_pkt_tx, mut video_pkt_rx) = mpsc::channel::<EncodedPacket>(4);
            let frames = Arc::clone(&publisher);
            let stop_rx = Arc::clone(&session_stop);
            let decode_ui = Arc::clone(shared);
            let recovery = handle.clone();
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

                    {
                        let mut pool = lock_unpoison(&recycle_rx);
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
                            let _ = recovery.request_recovery(Some(pkt.header.seq));
                        }
                    }
                }

                stop_rx.store(true, Ordering::Release);
                frames.finish(wake_ui_on_stop.then_some(decode_ui.as_ref()));
            });

            (
                DesktopDecodeSink(video_pkt_tx),
                DesktopEventSink {
                    shared: shared.clone(),
                    standalone: wake_ui_on_stop,
                },
                (publisher, telemetry_meta, decode_task),
            )
        },
    );
    SessionWorkers {
        publisher,
        telemetry_meta,
        decode_task,
        handle: engine.handle.clone(),
        engine: Some(engine),
    }
}

struct DesktopSupervisor {
    opts: ViewerOptions,
    shared: Arc<ViewerUiShared>,
    telemetry_mode: &'static str,
}
impl SupervisedSession for DesktopSupervisor {
    type Decoder = FfmpegH264Decoder;
    type Workers = SessionWorkers;
    fn state(&self) -> &localdesk_session::state::SessionState {
        &self.shared
    }
    fn start(
        &self,
        session_id: u64,
        session: ClientSession,
        info: &WelcomeInfo,
        decoder: Self::Decoder,
    ) -> SessionWorkers {
        spawn_session_workers(
            session,
            info,
            decoder,
            self.opts.addr,
            &self.shared,
            WorkerMode::Desktop {
                session_id,
                telemetry_mode: self.telemetry_mode,
                match_resolution: self.opts.match_resolution,
            },
        )
    }
    async fn wait(workers: &mut SessionWorkers) {
        if let Some(engine) = workers.engine.as_mut() {
            tokio::select! { _=&mut workers.decode_task=>{}, _=engine.wait()=>{} }
        }
    }
    fn connection(workers: &SessionWorkers) -> &SessionHandle {
        &workers.conn_handle
    }
    async fn finish(workers: SessionWorkers, reason: &'static [u8]) {
        workers.abort_and_close(reason).await;
    }
    fn mark_closed(&self) {
        self.shared.mark_closed();
    }
    fn enter_reconnecting(&self, banner: &str) {
        self.shared.enter_reconnecting(banner);
    }
    fn update_reconnect_banner(&self, banner: String) {
        self.shared.update_reconnect_banner(banner);
    }
    async fn reconnect(&self) -> Result<(ClientSession, ControlMsg)> {
        let opts = &self.opts;
        connect_client_session(
            opts.addr,
            opts.fingerprint.as_deref(),
            opts.token.as_deref(),
            opts.alias.as_deref(),
            opts.tofu,
            opts.persist_known_host,
            "localdesk-viewer",
        )
        .await
    }
    fn decoder(&self, info: &WelcomeInfo) -> Result<Self::Decoder> {
        FfmpegH264Decoder::new_for_codec(info.host_codec)
    }
}

pub(super) async fn supervise_session_lifecycle(
    opts: ViewerOptions,
    initial: (ClientSession, WelcomeInfo, FfmpegH264Decoder),
    shared: Arc<ViewerUiShared>,
    ui_closed_rx: tokio::sync::watch::Receiver<bool>,
    telemetry_mode: &'static str,
    policy: ReconnectPolicy,
    event_tx: Option<mpsc::UnboundedSender<SupervisorEvent>>,
) {
    let config = Supervision {
        auto_reconnect: opts.auto_reconnect,
        encoder_label: opts.encoder_label.clone(),
        policy,
        event_tx,
        closed: ui_closed_rx,
    };
    ClientSessionEngine::run_supervised(
        DesktopSupervisor {
            opts,
            shared,
            telemetry_mode,
        },
        initial,
        config,
    )
    .await;
}

async fn serve_viewer_control(
    mut listener: localdesk_control::ipc::ViewerControlListener,
    shared: Arc<ViewerUiShared>,
) {
    use localdesk_control::protocol::{
        ViewerControlPayload as Payload, ViewerControlRequest as Request, ViewerControlResponse,
    };
    let Some(state) = &shared.display.viewer_state else { return };
    loop {
        let (client, request) = match listener.accept_request().await {
            Ok(Some(pair)) => pair,
            Ok(None) => continue,
            Err(err) => {
                warn!(%err, "viewer control IPC failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let payload = match request {
            Request::GetState => {
                let mut current = *lock_unpoison(state);
                current.connected = matches!(
                    shared.session_snapshot(), super::shared::SessionUiSnapshot::Connected { .. }
                );
                Payload::State(current)
            }
            Request::Focus => {
                shared.display.focus_requested.store(true, Ordering::Release);
                shared.latest.notify_sdl_only();
                Payload::Focused
            }
            Request::Close => Payload::Closing,
        };
        // Deliver the acknowledgement before SDL teardown can abort this listener.
        let _ = client.respond(ViewerControlResponse::Ok(payload)).await;
        if request == Request::Close {
            shared.mark_closed();
            shared.latest.notify_sdl_only();
            return;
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
        let workers = spawn_session_workers(
            session,
            &info,
            decoder,
            opts.addr,
            &shared,
            WorkerMode::Standalone,
        );
        let ui_result = run_headless_loop(HeadlessLoopConfig {
            target_frames,
            host_name: info.host_name.clone(),
            stream_w: info.stream_w,
            stream_h: info.stream_h,
            encoder_label: info.encoder_label.clone(),
            latest: Arc::clone(&shared.latest),
            recycle_pool: Arc::clone(&shared.recycle_pool),
            shared: Arc::clone(&shared),
            clock_offset_us: Arc::clone(&shared.clock_offset_us),
            conn_handle: workers.conn_handle.clone(),
            meta: workers.telemetry_meta.clone(),
            counters: Arc::clone(&workers.telemetry_counters),
        })
        .await;
        shared.mark_closed();
        workers.abort_and_close(b"viewer closed").await;
        return ui_result;
    }

    let pref = ViewerRenderPref::from_env();
    shared.prepare_desktop(pref);
    let listener = if let Some(path) = &opts.control_ipc {
        use localdesk_control::ipc::{ControlEndpoint, ViewerControlListener};
        shared.display.viewer_state = Some(Mutex::new(localdesk_control::protocol::ViewerControlState {
            pid: std::process::id(),
            target: opts.addr,
            connected: false,
            fullscreen: opts.fullscreen,
            osd: opts.osd,
        }));
        Some(ViewerControlListener::bind_current(ControlEndpoint::custom(path))?)
    } else {
        None
    };
    let shared = Arc::new(shared);
    let control = listener.map(|listener| {
        tokio::spawn(serve_viewer_control(listener, Arc::clone(&shared)))
    });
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
        shared_sdl.mark_closed();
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

    let sdl_res = (&mut sdl_handle).await;
    if let Some(task) = control {
        task.abort();
        let _ = task.await;
    }
    shared.mark_closed();
    let _ = (&mut sup_handle).await;
    sdl_res.context("join SDL2 viewer thread")?
}

struct HeadlessLoopConfig {
    target_frames: usize,
    host_name: String,
    stream_w: u32,
    stream_h: u32,
    encoder_label: String,
    latest: LatestFrameSlot,
    recycle_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    shared: Arc<ViewerUiShared>,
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
        shared,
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
                let popped = latest.wait_and_take_frame(shared.close_flag(), Duration::from_millis(50))?;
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
                } else if shared.is_closed() {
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
