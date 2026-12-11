use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use localdesk_capture_linux::WaylandPipeWireCapturer;
#[cfg(target_os = "windows")]
use localdesk_capture_windows::{DxgiCapturer, WindowsClipboard, WindowsInputInjector};
use localdesk_core::{
    ClipboardBackend, EncodedPacket, InputInjector, RawFrame, ScreenCapturer, SyntheticCapturer,
    VideoEncoder,
};
use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};
use localdesk_proto::{
    unix_now_us, ChromaFormat, ClipboardGuard, ControlMsg, InputEvent, InputStateTracker,
    VideoCodec,
};
use localdesk_transport::{HostIdentity, HostInfo, HostSession, QuicHost, SessionHandle};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSource {
    Auto,
    Wayland,
    Dxgi,
    Synthetic,
}

#[derive(Debug, Clone)]
pub struct HostOptions {
    pub bind: SocketAddr,
    pub source: CaptureSource,
    pub width: u32,
    pub height: u32,
    pub encoder: EncoderPreference,
    pub chroma: ChromaFormat,
    pub bitrate_kbps: u32,
    pub fps: u32,
    pub enable_input: bool,
    pub token_override: Option<String>,
    pub ephemeral: bool,
}

pub struct PreparedHost {
    pub quic_host: QuicHost,
    pub capturer: Box<dyn ScreenCapturer>,
    pub encoder: FfmpegH264Encoder,
    pub injector: Option<Box<dyn InputInjector>>,
    pub clipboard: Option<Box<dyn ClipboardBackend>>,
    pub fps: u32,
    pub pace_to_fps: bool,
}

impl PreparedHost {
    pub fn with_injector(mut self, injector: Option<Box<dyn InputInjector>>) -> Self {
        self.injector = injector;
        self
    }

    pub fn with_clipboard(mut self, clipboard: Option<Box<dyn ClipboardBackend>>) -> Self {
        self.clipboard = clipboard;
        self
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.quic_host.local_addr()
    }

    pub fn fingerprint(&self) -> &str {
        &self.quic_host.identity().fingerprint_sha256
    }

    pub fn pairing_token(&self) -> &str {
        &self.quic_host.identity().pairing_token
    }

    pub fn encoder_name(&self) -> &'static str {
        self.encoder.name()
    }
}

pub async fn prepare_host(opts: HostOptions) -> Result<PreparedHost> {
    let resolved = match opts.source {
        CaptureSource::Auto => {
            #[cfg(target_os = "linux")]
            {
                CaptureSource::Wayland
            }
            #[cfg(target_os = "windows")]
            {
                CaptureSource::Dxgi
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            {
                CaptureSource::Synthetic
            }
        }
        other => other,
    };

    let (capturer, injector, clipboard): (
        Box<dyn ScreenCapturer>,
        Option<Box<dyn InputInjector>>,
        Option<Box<dyn ClipboardBackend>>,
    ) = match resolved {
        CaptureSource::Wayland => {
            #[cfg(target_os = "linux")]
            {
                if opts.enable_input {
                    let (cap, inj, clip) =
                        WaylandPipeWireCapturer::connect_remote_desktop_with_clipboard_async()
                            .await?;
                    let clip_box = clip.map(|c| Box::new(c) as Box<dyn ClipboardBackend>);
                    (Box::new(cap), Some(Box::new(inj)), clip_box)
                } else {
                    (
                        Box::new(WaylandPipeWireCapturer::connect_async().await?),
                        None,
                        None,
                    )
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                bail!("--source wayland is only supported on Linux");
            }
        }
        CaptureSource::Dxgi => {
            #[cfg(target_os = "windows")]
            {
                let cap = DxgiCapturer::new()?;
                let (inj, clip) = if opts.enable_input {
                    (
                        Some(Box::new(WindowsInputInjector::new(cap.monitor_bounds()))
                            as Box<dyn InputInjector>),
                        Some(Box::new(WindowsClipboard::new()) as Box<dyn ClipboardBackend>),
                    )
                } else {
                    (None, None)
                };
                (Box::new(cap), inj, clip)
            }
            #[cfg(not(target_os = "windows"))]
            {
                bail!("--source dxgi is only supported on Windows");
            }
        }
        CaptureSource::Synthetic => (
            Box::new(SyntheticCapturer::new(opts.width, opts.height)),
            None,
            None,
        ),
        CaptureSource::Auto => unreachable!(),
    };

    let identity = if opts.ephemeral {
        let base = HostIdentity::generate().context("generate ephemeral host TLS identity")?;
        match opts.token_override {
            Some(tok) => {
                let trimmed = tok.trim().to_string();
                if trimmed.is_empty() {
                    bail!("--token must not be empty");
                }
                base.with_token(trimmed)
            }
            None => base,
        }
    } else if let Some(cfg_dir) = localdesk_transport::default_config_dir() {
        HostIdentity::load_or_generate(&cfg_dir, opts.token_override.as_deref())
            .context("load or generate persistent host TLS identity")?
    } else {
        HostIdentity::generate().context("generate host TLS identity")?
    };

    Ok(prepare_host_with_capturer_identity(
        opts.bind,
        capturer,
        opts.encoder,
        opts.chroma,
        opts.bitrate_kbps,
        opts.fps,
        resolved == CaptureSource::Synthetic,
        identity,
    )?
    .with_injector(injector)
    .with_clipboard(clipboard))
}

pub fn prepare_host_with_capturer(
    bind: SocketAddr,
    capturer: Box<dyn ScreenCapturer>,
    encoder_pref: EncoderPreference,
    chroma: ChromaFormat,
    bitrate_kbps: u32,
    fps: u32,
    pace_to_fps: bool,
) -> Result<PreparedHost> {
    let identity = HostIdentity::generate().context("generate host TLS identity")?;
    prepare_host_with_capturer_identity(
        bind,
        capturer,
        encoder_pref,
        chroma,
        bitrate_kbps,
        fps,
        pace_to_fps,
        identity,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_host_with_capturer_identity(
    bind: SocketAddr,
    capturer: Box<dyn ScreenCapturer>,
    encoder_pref: EncoderPreference,
    chroma: ChromaFormat,
    bitrate_kbps: u32,
    fps: u32,
    pace_to_fps: bool,
    identity: HostIdentity,
) -> Result<PreparedHost> {
    let (cap_w, cap_h) = capturer.resolution();
    let encoder = FfmpegH264Encoder::new(EncoderConfig {
        width: cap_w,
        height: cap_h,
        fps,
        bitrate_kbps,
        preference: encoder_pref,
        chroma,
    })
    .context("initialize video encoder")?;

    let (enc_w, enc_h) = encoder.output_resolution();
    let host_info = HostInfo {
        host_name: hostname_string(),
        width: enc_w,
        height: enc_h,
        codec: VideoCodec::H264,
        encoder_name: encoder.name().to_string(),
        chroma,
    };

    let quic_host = QuicHost::bind(bind, identity, host_info)?;
    Ok(PreparedHost {
        quic_host,
        capturer,
        encoder,
        injector: None,
        clipboard: None,
        fps: fps.max(1),
        pace_to_fps,
    })
}

pub async fn run_host(opts: HostOptions) -> Result<()> {
    let persistent = !opts.ephemeral && localdesk_transport::default_config_dir().is_some();
    let prepared = prepare_host(opts).await?;
    let addr = prepared.local_addr()?;
    println!("LocalDesk Host listening on {addr} (persistent_identity={persistent})");
    println!("Encoder: {}", prepared.encoder_name());
    println!("Fingerprint: {}", prepared.fingerprint());
    println!("Pairing Token: {}", prepared.pairing_token());
    println!(
        "Viewer command (first TOFU): localdesk viewer --addr <HOST_IP>:{} --tofu --token {}",
        addr.port(),
        prepared.pairing_token()
    );
    println!(
        "Viewer command (pinned):     localdesk viewer --addr <HOST_IP>:{} --fingerprint {} --token {}",
        addr.port(),
        prepared.fingerprint(),
        prepared.pairing_token()
    );

    let stop = Arc::new(AtomicBool::new(false));
    let stop_sig = Arc::clone(&stop);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("received Ctrl+C; shutting down LocalDesk Host");
            stop_sig.store(true, Ordering::Release);
        }
    });
    serve_sessions(prepared, stop).await
}

struct InputGuard {
    injector: Option<Box<dyn InputInjector>>,
    tracker: InputStateTracker,
}

impl InputGuard {
    fn new(injector: Option<Box<dyn InputInjector>>) -> Self {
        Self {
            injector,
            tracker: InputStateTracker::new(),
        }
    }

    fn handle(&mut self, event: &InputEvent) {
        if matches!(event, InputEvent::ReleaseAll) {
            self.release_all();
            return;
        }
        self.tracker.apply(event);
        if let Some(inj) = self.injector.as_mut() {
            if let Err(err) = inj.inject(event) {
                warn!(error = %err, "input injection failed");
            }
        }
    }

    fn release_all(&mut self) {
        let released = self.tracker.release_all();
        if let Some(inj) = self.injector.as_mut() {
            for ev in &released {
                if let Err(err) = inj.inject(ev) {
                    warn!(error = %err, "release_all inject failed");
                }
            }
            if let Err(err) = inj.release_all() {
                warn!(error = %err, "injector release_all failed");
            }
        }
    }
}

impl Drop for InputGuard {
    fn drop(&mut self) {
        if self.tracker.active_count() > 0 {
            debug!(
                held = self.tracker.active_count(),
                "releasing held inputs on disconnect"
            );
            self.release_all();
        }
    }
}

pub async fn serve_single_session(prepared: PreparedHost, stop: Arc<AtomicBool>) -> Result<()> {
    let PreparedHost {
        quic_host,
        mut capturer,
        mut encoder,
        injector,
        clipboard: _single_clip,
        fps,
        pace_to_fps,
    } = prepared;

    info!(addr = %quic_host.local_addr()?, "waiting for viewer connection");
    let session = quic_host.accept().await?;
    info!("viewer authenticated and connected");

    let mut control_tx = session.control_tx;
    let mut control_rx = session.control_rx;
    let video_tx = session.video;
    let conn = session.conn;

    let force_keyframe = Arc::new(AtomicBool::new(true));
    let session_stop = Arc::new(AtomicBool::new(false));

    let fk_ctrl = Arc::clone(&force_keyframe);
    let stop_ctrl = Arc::clone(&session_stop);
    let mut ctrl_task = tokio::spawn(async move {
        let mut input_guard = InputGuard::new(injector);
        loop {
            if stop_ctrl.load(Ordering::Relaxed) {
                break;
            }
            match control_rx.recv_control().await {
                Ok(ControlMsg::RequestKeyframe { reason }) => {
                    debug!(%reason, "viewer requested keyframe");
                    fk_ctrl.store(true, Ordering::Release);
                }
                Ok(ControlMsg::Input(event)) => {
                    input_guard.handle(&event);
                }
                Ok(ControlMsg::Ping { client_us }) => {
                    let _ = control_tx
                        .send_control(&ControlMsg::Pong {
                            client_us,
                            host_us: unix_now_us(),
                        })
                        .await;
                }
                Ok(_) => {}
                Err(err) => {
                    debug!(error = %err, "host control channel closed");
                    stop_ctrl.store(true, Ordering::Release);
                    break;
                }
            }
        }
        input_guard.release_all();
    });

    let (pkt_tx, mut pkt_rx) = mpsc::channel(1);
    let stop_cap = Arc::clone(&session_stop);
    let stop_ext = Arc::clone(&stop);
    let fk_cap = Arc::clone(&force_keyframe);
    let frame_interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));

    let capture_thread = thread::Builder::new()
        .name("localdesk-host-encode".to_string())
        .spawn(move || {
            while !stop_cap.load(Ordering::Relaxed) && !stop_ext.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                match capturer.next_frame() {
                    Ok(Some(raw)) => {
                        let key = fk_cap.swap(false, Ordering::AcqRel);
                        match encoder.encode(&raw, key) {
                            Ok(pkt) => {
                                if pkt_tx.blocking_send(pkt).is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "frame encode failed");
                            }
                        }
                    }
                    Ok(None) => {
                        // Screen idle/static; skip encoding to save CPU/GPU.
                    }
                    Err(err) => {
                        warn!(error = %err, "screen capture failed");
                        break;
                    }
                }

                if pace_to_fps {
                    let elapsed = tick_start.elapsed();
                    if elapsed < frame_interval {
                        thread::sleep(frame_interval - elapsed);
                    }
                }
            }
        })
        .context("spawn host capture/encode thread")?;

    while let Some(pkt) = pkt_rx.recv().await {
        if stop.load(Ordering::Relaxed) || session_stop.load(Ordering::Relaxed) {
            break;
        }
        if let Err(err) = video_tx.send_video_frame(&pkt).await {
            debug!(error = %err, "video send ended");
            break;
        }
    }

    session_stop.store(true, Ordering::Release);
    conn.close(0u32.into(), b"host session ended");
    if tokio::time::timeout(Duration::from_millis(200), &mut ctrl_task)
        .await
        .is_err()
    {
        ctrl_task.abort();
        let _ = ctrl_task.await;
    }
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture_thread.join();
    })
    .await;

    Ok(())
}

struct ActiveSession {
    id: u64,
    session_stop: Arc<AtomicBool>,
    conn: SessionHandle,
    handle: tokio::task::JoinHandle<()>,
}

/// Runs a persistent multi-session Host lifecycle: capture, encoder, and input
/// injector outlive individual Viewer connections, invalid pairing tokens are
/// rejected without stopping the Host, and a newly authenticated Viewer cleanly
/// takes over any active session while guaranteeing anti-stuck-key release.
pub async fn serve_sessions(prepared: PreparedHost, stop: Arc<AtomicBool>) -> Result<()> {
    let PreparedHost {
        quic_host,
        mut capturer,
        mut encoder,
        injector,
        clipboard,
        fps,
        pace_to_fps,
    } = prepared;

    let quic_host = Arc::new(quic_host);
    let input_guard = Arc::new(std::sync::Mutex::new(InputGuard::new(injector)));
    let clipboard_backend = Arc::new(std::sync::Mutex::new(clipboard));
    let active_pkt_tx: Arc<std::sync::Mutex<Option<(u64, mpsc::Sender<EncodedPacket>)>>> =
        Arc::new(std::sync::Mutex::new(None));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let capture_dead = Arc::new(AtomicBool::new(false));

    let stop_cap = Arc::clone(&stop);
    let fk_cap = Arc::clone(&force_keyframe);
    let dead_cap = Arc::clone(&capture_dead);
    let tx_slot_cap = Arc::clone(&active_pkt_tx);
    let frame_interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));

    let capture_thread = thread::Builder::new()
        .name("localdesk-host-encode".to_string())
        .spawn(move || {
            let mut last_raw: Option<RawFrame> = None;
            while !stop_cap.load(Ordering::Acquire) {
                let has_active = tx_slot_cap
                    .lock()
                    .ok()
                    .is_some_and(|g| g.is_some());

                if !has_active {
                    if pace_to_fps {
                        thread::sleep(Duration::from_millis(20));
                    } else {
                        match capturer.next_frame() {
                            Ok(Some(raw)) => last_raw = Some(raw),
                            Ok(None) => {}
                            Err(err) => {
                                warn!(error = %err, "screen capture failed while idle");
                                dead_cap.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                    continue;
                }

                let tick_start = Instant::now();
                let cap_res = capturer.next_frame();
                // Re-read the active session AFTER `next_frame()` (which may block up
                // to 50ms in DXGI) so an IDR keyframe is never consumed by an evicted
                // session and dropped right across a Takeover boundary.
                let tx_opt = tx_slot_cap
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|(_, tx)| tx.clone()));

                match cap_res {
                    Ok(Some(raw)) => {
                        last_raw = Some(raw.clone());
                        if let Some(tx) = tx_opt {
                            let key = fk_cap.swap(false, Ordering::AcqRel);
                            match encoder.encode(&raw, key) {
                                Ok(pkt) => {
                                    if tx.blocking_send(pkt).is_err() && key {
                                        fk_cap.store(true, Ordering::Release);
                                    }
                                }
                                Err(err) => {
                                    if key {
                                        fk_cap.store(true, Ordering::Release);
                                    }
                                    warn!(error = %err, "frame encode failed");
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        if let Some(tx) = tx_opt {
                            if fk_cap.swap(false, Ordering::AcqRel) {
                                if let Some(mut cached) = last_raw.clone() {
                                    cached.capture_us = unix_now_us();
                                    match encoder.encode(&cached, true) {
                                        Ok(pkt) => {
                                            if tx.blocking_send(pkt).is_err() {
                                                fk_cap.store(true, Ordering::Release);
                                            }
                                        }
                                        Err(err) => {
                                            fk_cap.store(true, Ordering::Release);
                                            warn!(error = %err, "cached keyframe encode failed");
                                        }
                                    }
                                } else {
                                    fk_cap.store(true, Ordering::Release);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "screen capture failed");
                        dead_cap.store(true, Ordering::Release);
                        break;
                    }
                }

                if pace_to_fps {
                    let elapsed = tick_start.elapsed();
                    if elapsed < frame_interval {
                        thread::sleep(frame_interval - elapsed);
                    }
                }
            }
        })
        .context("spawn persistent host capture/encode thread")?;

    let (session_tx, mut session_rx) = mpsc::channel::<HostSession>(4);
    let quic_accept = Arc::clone(&quic_host);
    let accept_task = tokio::spawn(async move {
        while let Some(incoming) = quic_accept.accept_incoming().await {
            let quic_hs = Arc::clone(&quic_accept);
            let stx = session_tx.clone();
            tokio::spawn(async move {
                match quic_hs.complete_handshake(incoming).await {
                    Ok(session) => {
                        let _ = stx.send(session).await;
                    }
                    Err(err) => {
                        warn!(error = %err, "rejected or failed viewer handshake");
                    }
                }
            });
        }
    });

    info!(addr = %quic_host.local_addr()?, "waiting for viewer connection");

    let mut active: Option<ActiveSession> = None;
    let mut next_sid: u64 = 0;
    let mut stop_tick = tokio::time::interval(Duration::from_millis(50));
    stop_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if stop.load(Ordering::Acquire) || capture_dead.load(Ordering::Acquire) {
            break;
        }

        tokio::select! {
            maybe_new = session_rx.recv() => {
                let Some(new_session) = maybe_new else {
                    break;
                };
                if let Some(cur) = active.take() {
                    info!(old_id = cur.id, "new viewer authenticated; taking over active session");
                    teardown_active_session(
                        cur,
                        b"replaced by new viewer session",
                        &active_pkt_tx,
                        &input_guard,
                    )
                    .await;
                }
                next_sid += 1;
                active = Some(spawn_session_task(
                    next_sid,
                    new_session,
                    &active_pkt_tx,
                    &force_keyframe,
                    &input_guard,
                    &clipboard_backend,
                ));
            }
            _ = async {
                if let Some(cur) = active.as_mut() {
                    let _ = (&mut cur.handle).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if active.is_some() => {
                info!("viewer session ended; waiting for next connection");
                active = None;
                if let Ok(mut guard) = input_guard.lock() {
                    guard.release_all();
                }
            }
            _ = stop_tick.tick() => {}
        }
    }

    if let Some(cur) = active.take() {
        teardown_active_session(cur, b"host shutting down", &active_pkt_tx, &input_guard).await;
    }
    if let Ok(mut slot) = active_pkt_tx.lock() {
        *slot = None;
    }
    quic_host.close();
    accept_task.abort();
    let _ = accept_task.await;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture_thread.join();
    })
    .await;
    if let Ok(mut guard) = input_guard.lock() {
        guard.release_all();
    }

    if capture_dead.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
        bail!("screen capture terminated unexpectedly");
    }
    Ok(())
}

fn spawn_session_task(
    sid: u64,
    session: HostSession,
    active_pkt_tx: &Arc<std::sync::Mutex<Option<(u64, mpsc::Sender<EncodedPacket>)>>>,
    force_keyframe: &Arc<AtomicBool>,
    input_guard: &Arc<std::sync::Mutex<InputGuard>>,
    clipboard_backend: &Arc<std::sync::Mutex<Option<Box<dyn ClipboardBackend>>>>,
) -> ActiveSession {
    let session_stop = Arc::new(AtomicBool::new(false));
    let conn = session.handle();
    let mut control_tx = session.control_tx;
    let mut control_rx = session.control_rx;
    let video_tx = session.video;

    let (pkt_tx, mut pkt_rx) = mpsc::channel::<EncodedPacket>(1);
    force_keyframe.store(true, Ordering::Release);
    if let Ok(mut slot) = active_pkt_tx.lock() {
        *slot = Some((sid, pkt_tx));
    }
    info!(sid, "viewer authenticated and connected");

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMsg>();
    let stop_send = Arc::clone(&session_stop);
    let ctrl_send_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            if stop_send.load(Ordering::Relaxed) {
                break;
            }
            if control_tx.send_control(&msg).await.is_err() {
                stop_send.store(true, Ordering::Release);
                break;
            }
        }
    });

    let clip_guard = Arc::new(std::sync::Mutex::new(ClipboardGuard::new()));
    let stop_clip = Arc::clone(&session_stop);
    let clip_backend_poll = Arc::clone(clipboard_backend);
    let clip_guard_poll = Arc::clone(&clip_guard);
    let clip_tx = ctrl_out_tx.clone();
    let clip_poll_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(200));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while !stop_clip.load(Ordering::Acquire) {
            interval.tick().await;
            let polled = clip_backend_poll
                .lock()
                .ok()
                .and_then(|mut g| g.as_mut().and_then(|cb| cb.poll_local_change()));
            if let Some(raw_text) = polled {
                let to_send = clip_guard_poll
                    .lock()
                    .ok()
                    .and_then(|mut g| g.should_send_local(&raw_text));
                if let Some(text) = to_send {
                    if clip_tx.send(ControlMsg::ClipboardText(text)).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let stop_ctrl = Arc::clone(&session_stop);
    let fk_ctrl = Arc::clone(force_keyframe);
    let guard_ctrl = Arc::clone(input_guard);
    let clip_backend_rx = Arc::clone(clipboard_backend);
    let clip_guard_rx = Arc::clone(&clip_guard);
    let pong_tx = ctrl_out_tx;
    let mut ctrl_task = tokio::spawn(async move {
        loop {
            if stop_ctrl.load(Ordering::Relaxed) {
                break;
            }
            match control_rx.recv_control().await {
                Ok(ControlMsg::RequestKeyframe { reason }) => {
                    debug!(%reason, "viewer requested keyframe");
                    fk_ctrl.store(true, Ordering::Release);
                }
                Ok(ControlMsg::Input(event)) => {
                    if let Ok(mut guard) = guard_ctrl.lock() {
                        guard.handle(&event);
                    }
                }
                Ok(ControlMsg::ClipboardText(text)) => {
                    let accepted = clip_guard_rx
                        .lock()
                        .ok()
                        .and_then(|mut g| g.accept_remote(&text));
                    if let Some(clean_text) = accepted {
                        if let Ok(mut cb_slot) = clip_backend_rx.lock() {
                            if let Some(cb) = cb_slot.as_mut() {
                                if let Err(err) = cb.set_text(&clean_text) {
                                    warn!(error = %err, "host clipboard set_text failed");
                                }
                            }
                        }
                    }
                }
                Ok(ControlMsg::Ping { client_us }) => {
                    let _ = pong_tx.send(ControlMsg::Pong {
                        client_us,
                        host_us: unix_now_us(),
                    });
                }
                Ok(_) => {}
                Err(err) => {
                    debug!(error = %err, "host control channel closed");
                    stop_ctrl.store(true, Ordering::Release);
                    break;
                }
            }
        }
        if let Ok(mut guard) = guard_ctrl.lock() {
            guard.release_all();
        }
    });

    let stop_video = Arc::clone(&session_stop);
    let conn_video = conn.clone();
    let slot_cleanup = Arc::clone(active_pkt_tx);
    let guard_cleanup = Arc::clone(input_guard);

    let handle = tokio::spawn(async move {
        let mut ctrl_done = false;
        loop {
            tokio::select! {
                maybe_pkt = pkt_rx.recv() => {
                    let Some(pkt) = maybe_pkt else { break; };
                    if stop_video.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Err(err) = video_tx.send_video_frame(&pkt).await {
                        debug!(error = %err, "video send ended");
                        break;
                    }
                }
                _ = &mut ctrl_task => {
                    ctrl_done = true;
                    break;
                }
            }
        }
        drop(pkt_rx);
        stop_video.store(true, Ordering::Release);
        conn_video.close(0, b"host session ended");
        clip_poll_task.abort();
        ctrl_send_task.abort();
        if let Ok(mut slot) = slot_cleanup.lock() {
            if slot.as_ref().is_some_and(|(id, _)| *id == sid) {
                *slot = None;
            }
        }
        if !ctrl_done
            && tokio::time::timeout(Duration::from_millis(200), &mut ctrl_task)
                .await
                .is_err()
        {
            ctrl_task.abort();
            let _ = ctrl_task.await;
        }
        let _ = clip_poll_task.await;
        let _ = ctrl_send_task.await;
        if let Ok(mut guard) = guard_cleanup.lock() {
            guard.release_all();
        }
    });

    ActiveSession {
        id: sid,
        session_stop,
        conn,
        handle,
    }
}

async fn teardown_active_session(
    mut cur: ActiveSession,
    close_reason: &[u8],
    active_pkt_tx: &Arc<std::sync::Mutex<Option<(u64, mpsc::Sender<EncodedPacket>)>>>,
    input_guard: &Arc<std::sync::Mutex<InputGuard>>,
) {
    cur.session_stop.store(true, Ordering::Release);
    cur.conn.close(3, close_reason);
    if let Ok(mut slot) = active_pkt_tx.lock() {
        if slot.as_ref().is_some_and(|(id, _)| *id == cur.id) {
            *slot = None;
        }
    }
    if tokio::time::timeout(Duration::from_millis(300), &mut cur.handle)
        .await
        .is_err()
    {
        cur.handle.abort();
        let _ = cur.handle.await;
    }
    if let Ok(mut guard) = input_guard.lock() {
        guard.release_all();
    }
}

fn hostname_string() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localdesk-host".to_string())
}
