use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use localdesk_capture_linux::WaylandPipeWireCapturer;
use localdesk_core::{ScreenCapturer, SyntheticCapturer, VideoEncoder};
use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};
use localdesk_proto::{unix_now_us, ChromaFormat, ControlMsg, VideoCodec};
use localdesk_transport::{HostIdentity, HostInfo, QuicHost};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSource {
    Wayland,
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
}

pub struct PreparedHost {
    pub quic_host: QuicHost,
    pub capturer: Box<dyn ScreenCapturer>,
    pub encoder: FfmpegH264Encoder,
    pub fps: u32,
    pub pace_to_fps: bool,
}

impl PreparedHost {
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
    let capturer: Box<dyn ScreenCapturer> = match opts.source {
        CaptureSource::Wayland => {
            Box::new(WaylandPipeWireCapturer::connect_async().await?)
        }
        CaptureSource::Synthetic => Box::new(SyntheticCapturer::new(opts.width, opts.height)),
    };

    prepare_host_with_capturer(
        opts.bind,
        capturer,
        opts.encoder,
        opts.chroma,
        opts.bitrate_kbps,
        opts.fps,
        opts.source == CaptureSource::Synthetic,
    )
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

pub async fn serve_single_session(prepared: PreparedHost, stop: Arc<AtomicBool>) -> Result<()> {
    let PreparedHost {
        quic_host,
        mut capturer,
        mut encoder,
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
    let ctrl_task = tokio::spawn(async move {
        loop {
            if stop_ctrl.load(Ordering::Relaxed) {
                break;
            }
            match control_rx.recv_control().await {
                Ok(ControlMsg::RequestKeyframe { reason }) => {
                    debug!(%reason, "viewer requested keyframe");
                    fk_ctrl.store(true, Ordering::Release);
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
    ctrl_task.abort();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture_thread.join();
    })
    .await;

    Ok(())
}

fn hostname_string() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localdesk-host".to_string())
}
