use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use localdesk_capture_linux::WaylandPipeWireCapturer;
#[cfg(target_os = "windows")]
use localdesk_capture_windows::{DxgiCapturer, WindowsInputInjector};
use localdesk_core::{InputInjector, ScreenCapturer, SyntheticCapturer, VideoEncoder};
use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};
use localdesk_proto::{
    unix_now_us, ChromaFormat, ControlMsg, InputEvent, InputStateTracker, VideoCodec,
};
use localdesk_transport::{HostIdentity, HostInfo, QuicHost};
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
}

pub struct PreparedHost {
    pub quic_host: QuicHost,
    pub capturer: Box<dyn ScreenCapturer>,
    pub encoder: FfmpegH264Encoder,
    pub injector: Option<Box<dyn InputInjector>>,
    pub fps: u32,
    pub pace_to_fps: bool,
}

impl PreparedHost {
    pub fn with_injector(mut self, injector: Option<Box<dyn InputInjector>>) -> Self {
        self.injector = injector;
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

    let (capturer, injector): (Box<dyn ScreenCapturer>, Option<Box<dyn InputInjector>>) =
        match resolved {
            CaptureSource::Wayland => {
                #[cfg(target_os = "linux")]
                {
                    if opts.enable_input {
                        let (cap, inj) =
                            WaylandPipeWireCapturer::connect_remote_desktop_async().await?;
                        (Box::new(cap), Some(Box::new(inj)))
                    } else {
                        (Box::new(WaylandPipeWireCapturer::connect_async().await?), None)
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
                    let inj = if opts.enable_input {
                        Some(Box::new(WindowsInputInjector::new(cap.monitor_bounds()))
                            as Box<dyn InputInjector>)
                    } else {
                        None
                    };
                    (Box::new(cap), inj)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    bail!("--source dxgi is only supported on Windows");
                }
            }
            CaptureSource::Synthetic => {
                (Box::new(SyntheticCapturer::new(opts.width, opts.height)), None)
            }
            CaptureSource::Auto => unreachable!(),
        };

    Ok(prepare_host_with_capturer(
        opts.bind,
        capturer,
        opts.encoder,
        opts.chroma,
        opts.bitrate_kbps,
        opts.fps,
        resolved == CaptureSource::Synthetic,
    )?
    .with_injector(injector))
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
    let identity = HostIdentity::generate().context("generate host TLS identity")?;
    let host_info = HostInfo {
        host_name: hostname_string(),
        width: enc_w,
        height: enc_h,
        codec: VideoCodec::H264,
    };

    let quic_host = QuicHost::bind(bind, identity, host_info)?;
    Ok(PreparedHost {
        quic_host,
        capturer,
        encoder,
        injector: None,
        fps: fps.max(1),
        pace_to_fps,
    })
}

pub async fn run_host(opts: HostOptions) -> Result<()> {
    let prepared = prepare_host(opts).await?;
    let addr = prepared.local_addr()?;
    println!("LocalDesk Host listening on {addr}");
    println!("Encoder: {}", prepared.encoder_name());
    println!("Fingerprint: {}", prepared.fingerprint());
    println!("Pairing Token: {}", prepared.pairing_token());
    println!(
        "Viewer command:\n  localdesk viewer --addr 127.0.0.1:{} --fingerprint {} --token {}",
        addr.port(),
        prepared.fingerprint(),
        prepared.pairing_token()
    );

    let stop = Arc::new(AtomicBool::new(false));
    serve_single_session(prepared, stop).await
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
