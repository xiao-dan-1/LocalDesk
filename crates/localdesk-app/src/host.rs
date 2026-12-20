use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use localdesk_capture_linux::{
    can_unlock_via_gdm, is_gnome_screen_locked, unlock_via_gdm, WaylandConnectOptions,
    WaylandPipeWireCapturer,
};
#[cfg(target_os = "windows")]
use localdesk_capture_windows::{
    bgra_to_cf_dib, DxgiCapturer, WinClipboardChange, WindowsClipboard, WindowsInputInjector,
};
use localdesk_core::{
    AbrController, AbrSample, CaptureAvailabilityState, CapturedFrame, ClipboardBackend,
    CursorUpdate, EncodePressure, EncodedPacket, InputBlockStatus, InputInjector, LatencyStats, ScreenCapturer,
    StageSummary, SyntheticCapturer, VideoEncoder,
};
use localdesk_media::{DesktopEncoder, EncoderConfig, EncoderPreference};
#[cfg(test)]
use localdesk_media::FfmpegH264Encoder;
use localdesk_proto::{
    unix_now_us, ChromaFormat, ClipboardGuard, ClipboardImageGuard, ControlMsg, DatagramMsg,
    MonitorInfoMsg, VideoFrameHeader, MAX_CURSOR_IMAGE_BYTES, UNLOCK_CLIENT_NAME,
};
use localdesk_transport::{
    BulkMessage, HostIdentity, HostInfo, HostSession, QuicHost, QuicStatsSnapshot, SessionHandle,
    CLOSE_CODE_EVICTED_TAKEOVER, CLOSE_CODE_NORMAL, CLOSE_CODE_PROTOCOL_ERROR,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

mod input;
use input::InputGuard;

use crate::observability::{
    chroma_tag, emit_telemetry, format_utc_rfc3339_ms, log_dropped_events, unix_now_ms,
    BackpressureSummary, TelemetrySummary, TransportSummary, SESSION_STATS_CAPACITY,
    TELEMETRY_INTERVAL,
};
use crate::pli::PliOrigin;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSource {
    Auto,
    Wayland,
    Dxgi,
    Synthetic,
}

#[derive(Clone)]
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
    pub monitor: Option<String>,
    pub unattended: bool,
}

impl std::fmt::Debug for HostOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostOptions")
            .field("bind", &self.bind)
            .field("source", &self.source)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("encoder", &self.encoder)
            .field("chroma", &self.chroma)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("fps", &self.fps)
            .field("enable_input", &self.enable_input)
            .field(
                "token_override",
                &self.token_override.as_ref().map(|_| "<redacted>"),
            )
            .field("ephemeral", &self.ephemeral)
            .field("monitor", &self.monitor)
            .field("unattended", &self.unattended)
            .finish()
    }
}

type EncoderObserver = Box<dyn FnMut(&DesktopEncoder) + Send>;

pub struct PreparedHost {
    pub quic_host: QuicHost,
    pub capturer: Box<dyn ScreenCapturer>,
    pub encoder: DesktopEncoder,
    pub encoder_cfg: EncoderConfig,
    pub(crate) encoder_observer: Option<EncoderObserver>,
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
                if let Some(sel) = opts
                    .monitor
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if sel.eq_ignore_ascii_case("reselect") {
                        let removed = localdesk_capture_linux::clear_wayland_restore_tokens()?;
                        info!(
                            removed,
                            "cleared saved Wayland restore tokens for --monitor reselect"
                        );
                    } else {
                        let available = localdesk_capture_linux::list_wayland_monitors()
                            .await
                            .ok()
                            .map(|ms| {
                                ms.into_iter()
                                    .map(|m| format!("[{}] {}", m.index, m.connector))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .unwrap_or_else(|| "unknown".to_string());
                        warn!(
                            requested_monitor = sel,
                            available = %available,
                            "Wayland portal selects monitors interactively; pass --monitor reselect to reopen the GNOME portal picker"
                        );
                    }
                }
                let wl_opts = WaylandConnectOptions {
                    max_fps: opts.fps.max(1),
                    unattended: opts.unattended,
                };
                if opts.enable_input {
                    let (cap, inj, clip) =
                        WaylandPipeWireCapturer::connect_remote_desktop_with_clipboard_with_options_async(
                            wl_opts,
                        )
                        .await?;
                    let clip_box = clip.map(|c| Box::new(c) as Box<dyn ClipboardBackend>);
                    (Box::new(cap), Some(Box::new(inj)), clip_box)
                } else {
                    (
                        Box::new(WaylandPipeWireCapturer::connect_with_options_async(wl_opts).await?),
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
                let cap = DxgiCapturer::new_with_monitor(opts.monitor.as_deref())?;
                let (inj, clip) = if opts.enable_input {
                    (
                        Some(Box::new(WindowsInputInjector::new_shared(
                            cap.shared_monitor_bounds(),
                        )) as Box<dyn InputInjector>),
                        Some(Box::new(WindowsImageClipboardAdapter::new())
                            as Box<dyn ClipboardBackend>),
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

    Ok(prepare_host_with_capturer_identity(PrepareHostParams {
        bind: opts.bind,
        capturer,
        encoder_pref: opts.encoder,
        chroma: opts.chroma,
        bitrate_kbps: opts.bitrate_kbps,
        fps: opts.fps,
        pace_to_fps: resolved == CaptureSource::Synthetic,
        identity,
    })?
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
    prepare_host_with_capturer_identity(PrepareHostParams {
        bind,
        capturer,
        encoder_pref,
        chroma,
        bitrate_kbps,
        fps,
        pace_to_fps,
        identity,
    })
}

struct PrepareHostParams {
    bind: SocketAddr,
    capturer: Box<dyn ScreenCapturer>,
    encoder_pref: EncoderPreference,
    chroma: ChromaFormat,
    bitrate_kbps: u32,
    fps: u32,
    pace_to_fps: bool,
    identity: HostIdentity,
}

fn prepare_host_with_capturer_identity(params: PrepareHostParams) -> Result<PreparedHost> {
    let PrepareHostParams {
        bind,
        capturer,
        encoder_pref,
        chroma,
        bitrate_kbps,
        fps,
        pace_to_fps,
        identity,
    } = params;
    let (cap_w, cap_h) = capturer.resolution();
    let encoder_cfg = EncoderConfig {
        width: cap_w,
        height: cap_h,
        fps,
        bitrate_kbps,
        preference: encoder_pref,
        chroma,
    };
    let encoder = DesktopEncoder::new(encoder_cfg).context("initialize video encoder")?;

    let (enc_w, enc_h) = encoder.output_resolution();
    let host_info = HostInfo {
        host_name: hostname_string(),
        width: enc_w,
        height: enc_h,
        codec: encoder.codec(),
        encoder_name: encoder.name().to_string(),
        chroma,
    };

    let quic_host = QuicHost::bind(bind, identity, host_info)?;
    Ok(PreparedHost {
        quic_host,
        capturer,
        encoder,
        encoder_cfg,
        encoder_observer: None,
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
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("received Ctrl+C (SIGINT); shutting down LocalDesk Host");
                }
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    info!("received SIGTERM; shutting down LocalDesk Host");
                }
            }
        }
        #[cfg(not(unix))]
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("received Ctrl+C; shutting down LocalDesk Host");
        }
        stop_sig.store(true, Ordering::Release);
    });
    serve_sessions(prepared, stop).await
}

#[derive(Clone)]
struct HostTelemetryMeta {
    width: u32,
    height: u32,
    chroma: ChromaFormat,
    encoder: String,
}

impl HostTelemetryMeta {
    fn from_host_info(info: &HostInfo) -> Self {
        Self {
            width: info.width,
            height: info.height,
            chroma: info.chroma,
            encoder: info.encoder_name.clone(),
        }
    }
}

const PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);
const ABR_TICK_INTERVAL: Duration = Duration::from_millis(500);
// FFmpeg HEVC NVENC emits an IDR on each rate change. Keep the first drop immediate,
// then collapse successive cuts into the latest still-congested target.
const NVENC_DROP_INTERVAL: Duration = Duration::from_secs(2);

struct PliThrottle {
    last_accepted: Option<Instant>,
    min_interval: Duration,
}

impl PliThrottle {
    fn new(min_interval: Duration) -> Self {
        Self {
            last_accepted: None,
            min_interval,
        }
    }

    fn allow(&mut self, origin: PliOrigin, now: Instant) -> bool {
        if origin == PliOrigin::User
            || self
                .last_accepted
                .is_none_or(|prev| now.duration_since(prev) >= self.min_interval)
        {
            self.last_accepted = Some(now);
            true
        } else {
            false
        }
    }
}

fn should_apply_abr_reconfig(
    applied_kbps: u32,
    desired_kbps: u32,
    max_kbps: u32,
    measured_kbps: u32,
    backpressure: u64,
    elapsed_since_apply: Option<Duration>,
) -> bool {
    if desired_kbps == applied_kbps {
        return false;
    }
    if desired_kbps < applied_kbps {
        if backpressure == 0 && desired_kbps > measured_kbps.saturating_mul(115) / 100 {
            return false;
        }
        return backpressure >= 4
            || desired_kbps <= applied_kbps.saturating_mul(75) / 100
            || elapsed_since_apply.is_none_or(|d| d >= Duration::from_millis(2500));
    }
    elapsed_since_apply.is_none_or(|d| d >= Duration::from_millis(3000))
        && (desired_kbps == max_kbps || desired_kbps >= applied_kbps.saturating_mul(145) / 100)
}

struct HostAbrLoop {
    abr: AbrController,
    max_bitrate_kbps: u32,
    applied_bitrate_kbps: u32,
    last_apply_at: Option<Instant>,
    space_drops: bool,
    last_drop_at: Option<Instant>,
    last_sample_at: Option<Instant>,
    target_bitrate: Arc<AtomicU32>,
    prev_quic: QuicStatsSnapshot,
    prev_frames: u64,
    prev_qbp: u64,
    prev_drop: u64,
}

impl HostAbrLoop {
    fn new(
        max_bitrate_kbps: u32,
        target_bitrate: Arc<AtomicU32>,
        initial_quic: QuicStatsSnapshot,
        space_drops: bool,
    ) -> Self {
        let initial_kbps = max_bitrate_kbps.max(500);
        target_bitrate.store(initial_kbps, Ordering::Release);
        Self {
            abr: AbrController::new(max_bitrate_kbps),
            max_bitrate_kbps: initial_kbps,
            applied_bitrate_kbps: initial_kbps,
            last_apply_at: None,
            space_drops,
            last_drop_at: None,
            last_sample_at: None,
            target_bitrate,
            prev_quic: initial_quic,
            prev_frames: 0,
            prev_qbp: 0,
            prev_drop: 0,
        }
    }

    fn step(&mut self, cur_quic: QuicStatsSnapshot, counters: &HostSessionCounters) {
        self.step_at(cur_quic, counters, Instant::now());
    }

    fn step_at(&mut self, cur_quic: QuicStatsSnapshot, counters: &HostSessionCounters, now: Instant) {
        let qd = cur_quic.delta_since(&self.prev_quic);
        self.prev_quic = cur_quic;

        let cur_frames = counters.frames_sent.load(Ordering::Relaxed);
        let cur_qbp = counters.queue_backpressure.load(Ordering::Relaxed);
        let cur_drop = counters.send_dropped.load(Ordering::Relaxed);
        let d_frames = cur_frames.saturating_sub(self.prev_frames);
        let d_qbp = cur_qbp.saturating_sub(self.prev_qbp);
        let d_drop = cur_drop.saturating_sub(self.prev_drop);
        self.prev_frames = cur_frames;
        self.prev_qbp = cur_qbp;
        self.prev_drop = cur_drop;

        let interval = self
            .last_sample_at
            .replace(now)
            .map_or(ABR_TICK_INTERVAL, |prev| now.duration_since(prev));
        let measured_kbps = (u128::from(qd.udp_tx_bytes) * 8_000 / interval.as_micros().max(1))
            .min(u128::from(u32::MAX)) as u32;
        let sample = AbrSample {
            measured_kbps,
            applied_kbps: Some(self.applied_bitrate_kbps),
            rtt_us: qd.rtt_us,
            min_rtt_us: qd.min_rtt_us,
            sent_packets: qd.sent_packets,
            lost_packets: qd.lost_packets,
            congestion_events: qd.congestion_events,
            queue_backpressure: d_qbp,
            send_dropped: d_drop,
            active_frames: d_frames,
        };
        let decision = self.abr.update(sample);
        let desired_kbps = self.abr.current_bitrate_kbps();
        // Recheck the current target, never replay a stale increase or a suppressed drop.
        let reason = if desired_kbps > self.applied_bitrate_kbps {
            self.abr.recovery_ready().then_some(
                decision.map_or("deferred_recovery", |dec| dec.reason),
            )
        } else if self.space_drops && self.abr.congested_at_floor() {
            Some("congestion_at_floor")
        } else {
            decision
                .filter(|dec| dec.new_bitrate_kbps < dec.old_bitrate_kbps)
                .map(|dec| dec.reason)
        };
        if let Some(reason) = reason {
            let dropping = desired_kbps < self.applied_bitrate_kbps;
            if self.space_drops
                && dropping
                && self.last_drop_at.is_some_and(|t| now.duration_since(t) < NVENC_DROP_INTERVAL)
            {
                return;
            }
            let elapsed = self.last_apply_at.map(|t| now.duration_since(t));
            if !should_apply_abr_reconfig(
                self.applied_bitrate_kbps,
                desired_kbps,
                self.max_bitrate_kbps,
                measured_kbps,
                d_qbp,
                elapsed,
            ) {
                return;
            }
            let prev_applied = self.applied_bitrate_kbps;
            self.applied_bitrate_kbps = desired_kbps;
            self.last_apply_at = Some(now);
            self.last_drop_at = dropping.then_some(now);
            self.target_bitrate.store(desired_kbps, Ordering::Release);
            let loss_pct = if qd.sent_packets > 0 {
                (qd.lost_packets as f64 * 100.0) / qd.sent_packets as f64
            } else {
                0.0
            };
            info!(
                old_kbps = prev_applied,
                new_kbps = desired_kbps,
                max_kbps = self.max_bitrate_kbps,
                measured_kbps,
                reason,
                rtt_ms = qd.rtt_us as f64 / 1000.0,
                min_rtt_ms = qd.min_rtt_us as f64 / 1000.0,
                loss_pct = format!("{loss_pct:.2}"),
                congestion_events = qd.congestion_events,
                backpressure = d_qbp,
                "ABR adjusted target encoder bitrate"
            );
        }
    }
}

async fn send_video_tracked(
    video_tx: &localdesk_transport::VideoSender,
    pkt: &EncodedPacket,
    counters: &HostSessionCounters,
) -> Result<()> {
    counters.send_bytes.store(pkt.payload.len() as u64, Ordering::Relaxed);
    counters
        .send_started_us
        .store(unix_now_us(), Ordering::Release);
    let res = video_tx.send_video_frame(pkt).await;
    counters.send_started_us.store(0, Ordering::Release);
    if res.is_ok() {
        counters.frames_sent.fetch_add(1, Ordering::Relaxed);
    }
    res
}

fn spawn_video_send_task(
    video_tx: localdesk_transport::VideoSender,
    mut pkt_rx: mpsc::Receiver<EncodedPacket>,
    counters: Arc<HostSessionCounters>,
    stop_flag: Arc<AtomicBool>,
) -> (
    mpsc::UnboundedReceiver<(VideoFrameHeader, usize, u64)>,
    tokio::task::JoinHandle<()>,
) {
    let (sent_tx, sent_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        while let Some(pkt) = pkt_rx.recv().await {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            if let Err(err) = send_video_tracked(&video_tx, &pkt, &counters).await {
                debug!(error = %err, "video send ended");
                break;
            }
            if sent_tx
                .send((pkt.header, pkt.payload.len(), unix_now_us()))
                .is_err()
            {
                break;
            }
        }
    });
    (sent_rx, handle)
}

/// Samples only completed writes. Expire inflation after an idle period.
#[derive(Default)]
struct RecentRtt(VecDeque<(Instant, u64)>);
impl RecentRtt {
    fn due(&self, now: Instant) -> bool {
        self.0.back().is_none_or(|(at, _)| now.duration_since(*at) >= Duration::from_millis(10))
    }
    fn sample(&mut self, now: Instant, rtt: u64) -> u64 {
        while self
            .0
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > Duration::from_millis(300))
        {
            self.0.pop_front();
        }
        if rtt == 0 {
            return 0;
        }
        self.0.push_back((now, rtt));
        let min = self.0.iter().map(|&(_, r)| r).min().unwrap_or(rtt);
        rtt.saturating_sub(min)
    }
}

impl HostSessionCounters {
    fn should_defer(&self, key: bool, capacity: usize, max_capacity: usize, kbps: u32) -> bool {
        let started = self.send_started_us.load(Ordering::Acquire);
        if key || started == 0 {
            return false;
        }
        let now = unix_now_us();
        let fresh = now.saturating_sub(self.rtt_sample_us.load(Ordering::Acquire)) <= 150_000;
        EncodePressure {
            pending_us: now.saturating_sub(started),
            queued: max_capacity.saturating_sub(capacity),
            recent_bytes: self.send_bytes.load(Ordering::Relaxed) as usize,
            rtt_rise_us: if fresh {
                self.rtt_rise_us.load(Ordering::Relaxed)
            } else {
                0
            },
            target_kbps: kbps,
        }
        .defer(key, capacity)
    }
}

#[derive(Default)]
struct HostSessionCounters {
    rtt_sample_us: AtomicU64,
    rtt_rise_us: AtomicU64,
    send_bytes: AtomicU64,
    backend: std::sync::Mutex<Option<(&'static str, bool)>>,
    encode_errors: AtomicU64,
    queue_backpressure: AtomicU64,
    send_dropped: AtomicU64,
    pli_requests: AtomicU64,
    send_started_us: AtomicU64,
    frames_sent: AtomicU64,
}

#[derive(Default, Clone, Copy)]
struct HostCounterSnapshot {
    encode_errors: u64,
    queue_backpressure: u64,
    send_dropped: u64,
    pli_requests: u64,
}

impl HostSessionCounters {
    fn snapshot(&self) -> HostCounterSnapshot {
        HostCounterSnapshot {
            encode_errors: self.encode_errors.load(Ordering::Relaxed),
            queue_backpressure: self.queue_backpressure.load(Ordering::Relaxed),
            send_dropped: self.send_dropped.load(Ordering::Relaxed),
            pli_requests: self.pli_requests.load(Ordering::Relaxed),
        }
    }
}

struct HostTelemetryRecorder {
    session_id: u64,
    mode: &'static str,
    peer: String,
    meta: HostTelemetryMeta,
    counters: Arc<HostSessionCounters>,
    session_start: Instant,
    window_start: Instant,
    window_stats: LatencyStats,
    session_stats: LatencyStats,
    win_frames: u64,
    win_bytes: u64,
    win_idr: u64,
    tot_frames: u64,
    tot_bytes: u64,
    tot_idr: u64,
    prev_counters: HostCounterSnapshot,
    prev_quic: QuicStatsSnapshot,
    base_quic: QuicStatsSnapshot,
}

impl HostTelemetryRecorder {
    fn new(
        session_id: u64,
        mode: &'static str,
        peer: String,
        meta: HostTelemetryMeta,
        counters: Arc<HostSessionCounters>,
        initial_quic: QuicStatsSnapshot,
    ) -> Self {
        let now = Instant::now();
        Self {
            session_id,
            mode,
            peer,
            meta,
            counters,
            session_start: now,
            window_start: now,
            window_stats: LatencyStats::new(600),
            session_stats: LatencyStats::new(SESSION_STATS_CAPACITY),
            win_frames: 0,
            win_bytes: 0,
            win_idr: 0,
            tot_frames: 0,
            tot_bytes: 0,
            tot_idr: 0,
            prev_counters: HostCounterSnapshot::default(),
            prev_quic: initial_quic,
            base_quic: initial_quic,
        }
    }

    fn record_sent_header(&mut self, header: &VideoFrameHeader, payload_len: usize, sent_done_us: u64) {
        self.meta.width = header.width;
        self.meta.height = header.height;
        let mut ts = header.timestamps;
        ts.present_us = sent_done_us;
        self.window_stats.push_timestamps(ts);
        self.session_stats.push_timestamps(ts);

        let bytes = payload_len as u64;
        self.win_frames += 1;
        self.win_bytes += bytes;
        self.tot_frames += 1;
        self.tot_bytes += bytes;
        if header.is_keyframe {
            self.win_idr += 1;
            self.tot_idr += 1;
        }
    }

    fn build_summary(
        &self,
        event: &'static str,
        window_ms: u64,
        elapsed_ms: u64,
        frames: u64,
        bytes: u64,
        idr: u64,
        counters: HostCounterSnapshot,
        quic_delta: QuicStatsSnapshot,
        stats: &LatencyStats,
    ) -> TelemetrySummary {
        let rep = stats.report();
        let encode_ms: StageSummary = rep.as_ref().map(|r| r.encode).unwrap_or_default();
        let jitter_ms: StageSummary = rep.as_ref().map(|r| r.jitter).unwrap_or_default();
        let active_jitter_ms = rep.as_ref().and_then(|r| r.active_jitter);
        let active_jitter_samples = rep
            .as_ref()
            .map(|r| r.active_jitter_samples as u64)
            .unwrap_or(0);
        let fps = rep.as_ref().map(|r| r.fps).unwrap_or(0.0);
        let stats_samples = stats.len() as u64;
        let stats_truncated = frames > stats_samples;

        TelemetrySummary {
            schema_version: 1,
            ts_utc: format_utc_rfc3339_ms(unix_now_ms()),
            event,
            session_id: self.session_id,
            version: env!("CARGO_PKG_VERSION"),
            role: "host",
            mode: self.mode,
            peer: self.peer.clone(),
            width: self.meta.width,
            height: self.meta.height,
            chroma: chroma_tag(self.meta.chroma),
            encoder: self.meta.encoder.clone(),
            decoder: None,
            elapsed_ms,
            window_ms,
            encode_ms,
            net_ms: None,
            decode_ms: None,
            decode_queue_ms: None,
            decode_exec_ms: None,
            present_ms: None,
            total_ms: None,
            clock_offset_us: 0,
            ping_min_rtt_ms: None,
            frames,
            stats_samples,
            stats_truncated,
            fps,
            inter_frame_jitter_ms: jitter_ms,
            active_jitter_ms,
            active_jitter_samples,
            // Host present_us is send completion, not a Viewer presentation.
            transit_jitter_ms: None,
            backpressure: BackpressureSummary {
                frames_dropped: counters.send_dropped,
                queue_overwrites: 0,
                queue_backpressure: counters.queue_backpressure,
                seq_gap_dropped: 0,
                codec_errors: counters.encode_errors,
            },
            transport: TransportSummary::from_quic(
                &quic_delta,
                bytes,
                window_ms,
                idr,
                counters.pli_requests,
            ),
            log_dropped_events: log_dropped_events(),
        }
    }

    fn emit_interval(&mut self, cur_quic: QuicStatsSnapshot) {
        let window_ms = self.window_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur_counters = self.counters.snapshot();
        let delta_counters = HostCounterSnapshot {
            encode_errors: cur_counters.encode_errors.saturating_sub(self.prev_counters.encode_errors),
            queue_backpressure: cur_counters
                .queue_backpressure
                .saturating_sub(self.prev_counters.queue_backpressure),
            send_dropped: cur_counters.send_dropped.saturating_sub(self.prev_counters.send_dropped),
            pli_requests: cur_counters.pli_requests.saturating_sub(self.prev_counters.pli_requests),
        };
        let quic_delta = cur_quic.delta_since(&self.prev_quic);

        let summary = self.build_summary(
            "interval",
            window_ms,
            elapsed_ms,
            self.win_frames,
            self.win_bytes,
            self.win_idr,
            delta_counters,
            quic_delta,
            &self.window_stats,
        );
        emit_telemetry(&summary);

        self.window_stats.clear();
        self.window_start = Instant::now();
        self.win_frames = 0;
        self.win_bytes = 0;
        self.win_idr = 0;
        self.prev_counters = cur_counters;
        self.prev_quic = cur_quic;
    }

    fn emit_session_end(&self, cur_quic: QuicStatsSnapshot) {
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur_counters = self.counters.snapshot();
        let quic_tot = cur_quic.delta_since(&self.base_quic);
        let summary = self.build_summary(
            "session_end",
            elapsed_ms,
            elapsed_ms,
            self.tot_frames,
            self.tot_bytes,
            self.tot_idr,
            cur_counters,
            quic_tot,
            &self.session_stats,
        );
        emit_telemetry(&summary);
    }
}

fn send_cursor_update(tx: &mpsc::UnboundedSender<ControlMsg>, upd: CursorUpdate) {
    let mut sent_with_shape = false;
    if let Some(shape) = upd.shape {
        if shape.rgba.len() <= MAX_CURSOR_IMAGE_BYTES {
            let _ = tx.send(ControlMsg::CursorShape {
                shape_hash: shape.shape_hash,
                width: shape.width,
                height: shape.height,
                hotspot_x: shape.hotspot_x,
                hotspot_y: shape.hotspot_y,
                rgba: shape.rgba,
                visible: upd.visible,
            });
            sent_with_shape = true;
        }
    }
    if let Some((x, y)) = upd.pos {
        let _ = tx.send(ControlMsg::CursorPos {
            x,
            y,
            visible: upd.visible,
        });
    } else if !sent_with_shape {
        let _ = tx.send(ControlMsg::CursorPos {
            x: 0.0,
            y: 0.0,
            visible: upd.visible,
        });
    }
}

fn flush_capturer_cursor(
    capturer: &mut dyn ScreenCapturer,
    tx_opt: Option<&mpsc::UnboundedSender<ControlMsg>>,
    send_initial: &AtomicBool,
) {
    let Some(tx) = tx_opt else {
        let _ = capturer.take_cursor_update();
        return;
    };
    if send_initial.swap(false, Ordering::AcqRel) {
        if let Some(cur) = capturer.current_cursor_state() {
            send_cursor_update(tx, cur);
        }
    }
    if let Some(upd) = capturer.take_cursor_update() {
        send_cursor_update(tx, upd);
    }
}

pub async fn serve_single_session(prepared: PreparedHost, stop: Arc<AtomicBool>) -> Result<()> {
    serve_sessions_inner(prepared, stop, true).await
}

struct ActiveSession {
    id: u64,
    session_stop: Arc<AtomicBool>,
    conn: SessionHandle,
    handle: tokio::task::JoinHandle<()>,
}

/// Paces continuous damage-driven redraws (e.g. 144Hz Wayland compositors) by anchoring
/// each deadline at `encode_start` so capture/encode durations do not compound drift.
#[derive(Debug)]
struct ContinuousRedrawPacer {
    frame_interval: Duration,
    last_encoded_at: Option<Instant>,
}

impl ContinuousRedrawPacer {
    fn new(frame_interval: Duration) -> Self {
        Self {
            frame_interval,
            last_encoded_at: None,
        }
    }

    fn sleep_duration(
        &self,
        now: Instant,
        pace_to_fps: bool,
        force_keyframe: bool,
    ) -> Option<Duration> {
        if pace_to_fps || force_keyframe {
            return None;
        }
        let prev = self.last_encoded_at?;
        self.frame_interval
            .checked_sub(now.saturating_duration_since(prev))
            .filter(|d| !d.is_zero())
    }

    fn mark_encoded(&mut self, encode_start: Instant) {
        self.last_encoded_at = Some(encode_start);
    }

    fn reset(&mut self) {
        self.last_encoded_at = None;
    }
}

/// Anchors the frame pacer to when the frame was captured so DXGI/PipeWire staging
/// and copy latency does not add onto `frame_interval` and halve effective FPS.
fn frame_pace_anchor(
    encode_start: Instant,
    tick_start: Instant,
    capture_us: u64,
    now_us: u64,
    frame_interval: Duration,
) -> Instant {
    let capture_elapsed =
        Duration::from_micros(now_us.saturating_sub(capture_us)).min(frame_interval);
    encode_start
        .checked_sub(capture_elapsed)
        .unwrap_or(tick_start)
}

pub(crate) struct PasswordScrub<'a>(pub(crate) &'a mut str);

fn scrub_utf8_bytes(secret: &mut str) {
    // SAFETY: the exclusive slice stays valid throughout the writes. All zero
    // bytes are valid UTF-8, and volatile stores survive dead-store elimination.
    unsafe {
        for byte in secret.as_bytes_mut() {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

impl Drop for PasswordScrub<'_> {
    fn drop(&mut self) {
        scrub_utf8_bytes(self.0);
    }
}

enum UnlockPrecheck {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    NotLocked,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Unavailable,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Unsupported,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Failed(String),
}

type UnlockAttemptFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<(), UnlockPrecheck>> + Send + 'a>>;

/// Serializes out-of-band Host unlock requests, enforces failure cooldowns, and
/// scrubs credential bytes immediately after verification completes.
struct UnlockCoordinator {
    last_failure: tokio::sync::Mutex<Option<Instant>>,
}

impl UnlockCoordinator {
    fn new() -> Self {
        Self {
            last_failure: tokio::sync::Mutex::new(None),
        }
    }

    async fn unlock(&self, password: String) -> ControlMsg {
        self.unlock_with(password, |secret| {
            Box::pin(async move {
                #[cfg(target_os = "linux")]
                {
                    if !is_gnome_screen_locked().await {
                        return Err(UnlockPrecheck::NotLocked);
                    }
                    if !can_unlock_via_gdm().await {
                        return Err(UnlockPrecheck::Unavailable);
                    }
                    unlock_via_gdm(secret)
                        .await
                        .map_err(|err| UnlockPrecheck::Failed(err.to_string()))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = secret;
                    Err(UnlockPrecheck::Unsupported)
                }
            })
        })
        .await
    }

    async fn unlock_with<F>(&self, mut password: String, attempt: F) -> ControlMsg
    where
        F: for<'a> FnOnce(&'a str) -> UnlockAttemptFuture<'a>,
    {
        let pw = PasswordScrub(&mut password);
        if pw.0.is_empty() {
            return ControlMsg::UnlockResult {
                ok: false,
                message: "password must not be empty".to_string(),
            };
        }

        let mut last_fail_guard = self.last_failure.lock().await;
        if let Some(last_fail) = *last_fail_guard {
            if last_fail.elapsed() < Duration::from_secs(1) {
                return ControlMsg::UnlockResult {
                    ok: false,
                    message: "unlock rate limited; wait 1s and retry".to_string(),
                };
            }
        }

        match attempt(pw.0).await {
            Ok(()) => {
                *last_fail_guard = None;
                info!("remote host screen unlocked via GDM reauthentication");
                ControlMsg::UnlockResult {
                    ok: true,
                    message: "screen unlocked; restoring desktop session".to_string(),
                }
            }
            Err(UnlockPrecheck::NotLocked) => ControlMsg::UnlockResult {
                ok: false,
                message: "host screen is not locked".to_string(),
            },
            Err(UnlockPrecheck::Unavailable) => ControlMsg::UnlockResult {
                ok: false,
                message: "GDM reauthentication interface is unavailable on this host".to_string(),
            },
            Err(UnlockPrecheck::Unsupported) => ControlMsg::UnlockResult {
                ok: false,
                message: "remote unlock is only supported on Linux GNOME hosts".to_string(),
            },
            Err(UnlockPrecheck::Failed(err)) => {
                *last_fail_guard = Some(Instant::now());
                warn!(error = %err, "remote GDM unlock failed");
                ControlMsg::UnlockResult {
                    ok: false,
                    message: format!("unlock failed: {err}"),
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
struct WindowsImageClipboardAdapter {
    inner: WindowsClipboard,
    pending_text: Option<String>,
    pending_png: Option<Vec<u8>>,
}

#[cfg(target_os = "windows")]
impl WindowsImageClipboardAdapter {
    fn new() -> Self {
        Self {
            inner: WindowsClipboard::new(),
            pending_text: None,
            pending_png: None,
        }
    }

    fn poll_once(&mut self) {
        if let Some(change) = self.inner.poll_local_change_item() {
            match change {
                WinClipboardChange::Text(text) => {
                    self.pending_text = Some(text);
                }
                WinClipboardChange::ImagePng(png) => {
                    self.pending_png = Some(png);
                }
                WinClipboardChange::ImageBgra {
                    width,
                    height,
                    bgra,
                } => match localdesk_media::encode_bgra_to_png(width, height, &bgra) {
                    Ok(png) => self.pending_png = Some(png),
                    Err(err) => {
                        warn!(error = %err, "failed to encode CF_DIB clipboard image to PNG");
                    }
                },
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl ClipboardBackend for WindowsImageClipboardAdapter {
    fn set_text(&mut self, text: &str) -> Result<()> {
        self.inner.set_text(text)
    }

    fn poll_local_change(&mut self) -> Option<String> {
        self.poll_once();
        self.pending_text.take()
    }

    fn set_image_png(&mut self, png: &[u8]) -> Result<()> {
        let dib = localdesk_media::decode_png_to_bgra(png)
            .and_then(|(w, h, bgra)| bgra_to_cf_dib(w, h, &bgra))
            .ok();
        self.inner.set_image_png_and_dib(png, dib.as_deref())
    }

    fn poll_local_image_png(&mut self) -> Option<Vec<u8>> {
        self.poll_once();
        self.pending_png.take()
    }
}

async fn compute_can_unlock() -> bool {
    #[cfg(target_os = "linux")]
    {
        can_unlock_via_gdm().await
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub(crate) fn is_host_control_proto_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.is::<localdesk_proto::ProtoError>())
}

fn log_host_control_close(err: &anyhow::Error) {
    if is_host_control_proto_error(err) {
        warn!(
            error = %err,
            "host control channel protocol error (possible client/host version mismatch)"
        );
    } else {
        debug!(error = %err, "host control channel closed");
    }
}

async fn handle_unlock_session(mut session: HostSession, unlock_coord: Arc<UnlockCoordinator>) {
    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match session.control_rx.recv_control().await {
                Ok(ControlMsg::UnlockRequest { password }) => {
                    let reply = unlock_coord.unlock(password).await;
                    let _ = session.control_tx.send_control(&reply).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    session.close("unlock complete");
                    break;
                }
                Ok(ControlMsg::Ping { client_us }) => {
                    let _ = session
                        .control_tx
                        .send_control(&ControlMsg::Pong {
                            client_us,
                            host_us: unix_now_us(),
                        })
                        .await;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    })
    .await;
}

fn dispatch_encoded_frame(
    tx: &mpsc::Sender<EncodedPacket>,
    counters: &HostSessionCounters,
    fk_cap: &AtomicBool,
    last_emitted_seq: &mut Option<u64>,
    res: Result<EncodedPacket>,
    key: bool,
) {
    match res {
        Ok(mut pkt) => {
            ensure_monotonic_frame_seq(last_emitted_seq, &mut pkt.header);
            let wait_t0 = (tx.capacity() == 0).then(Instant::now);
            if tx.blocking_send(pkt).is_err() {
                counters.send_dropped.fetch_add(1, Ordering::Relaxed);
                if key {
                    fk_cap.store(true, Ordering::Release);
                }
            } else if wait_t0.is_some_and(|t0| t0.elapsed() >= Duration::from_millis(5)) {
                counters.queue_backpressure.fetch_add(1, Ordering::Relaxed);
            }
        }
        Err(err) => {
            counters.encode_errors.fetch_add(1, Ordering::Relaxed);
            if key {
                fk_cap.store(true, Ordering::Release);
            }
            warn!(error = %err, "frame encode failed");
        }
    }
}

// Monitor switches can restart capture numbering. A cached keyframe needs a
// new wire sequence but must retain the original capture time and pixels.
fn ensure_monotonic_frame_seq(last_emitted_seq: &mut Option<u64>, header: &mut VideoFrameHeader) {
    if let Some(prev) = *last_emitted_seq {
        header.seq = header.seq.max(prev.saturating_add(1));
    }
    *last_emitted_seq = Some(header.seq);
}

fn recycle_capture(capturer: &mut dyn ScreenCapturer, frame: Arc<CapturedFrame>) {
    if let Some(buf) = Arc::into_inner(frame).and_then(CapturedFrame::into_recyclable_buffer) {
        capturer.recycle_frame_buffer(buf);
    }
}

/// Runs a persistent multi-session Host lifecycle: capture, encoder, and input
/// injector outlive individual Viewer connections, invalid pairing tokens are
/// rejected without stopping the Host, and a newly authenticated Viewer cleanly
/// takes over any active session while guaranteeing anti-stuck-key release.
pub async fn serve_sessions(prepared: PreparedHost, stop: Arc<AtomicBool>) -> Result<()> {
    serve_sessions_inner(prepared, stop, false).await
}

async fn serve_sessions_inner(
    prepared: PreparedHost,
    stop: Arc<AtomicBool>,
    single_session: bool,
) -> Result<()> {
    let PreparedHost {
        quic_host,
        mut capturer,
        mut encoder,
        mut encoder_cfg,
        mut encoder_observer,
        injector,
        clipboard,
        fps,
        pace_to_fps,
    } = prepared;

    let quic_host = Arc::new(quic_host);
    let can_unlock_gdm = Arc::new(AtomicBool::new(if single_session {
        false
    } else {
        compute_can_unlock().await
    }));
    let session_mode = if single_session { "single" } else { "persistent" };
    let unlock_coord = Arc::new(UnlockCoordinator::new());
    let init_available = capturer.is_available();
    let init_state = capturer.availability_state();
    let capture_state = Arc::new(AtomicU8::new(init_state as u8));
    let input_guard = Arc::new(std::sync::Mutex::new(InputGuard::new(injector)));
    let clipboard_backend = Arc::new(std::sync::Mutex::new(clipboard));
    let active_pkt_tx: Arc<
        std::sync::Mutex<Option<(u64, mpsc::Sender<EncodedPacket>, Arc<HostSessionCounters>)>>,
    > = Arc::new(std::sync::Mutex::new(None));
    let active_ctrl_tx: Arc<
        std::sync::Mutex<Option<(u64, mpsc::UnboundedSender<ControlMsg>)>>,
    > = Arc::new(std::sync::Mutex::new(None));
    let send_initial_cursor = Arc::new(AtomicBool::new(false));
    let send_initial_monitors = Arc::new(AtomicBool::new(false));
    let pending_monitor_switch: Arc<std::sync::Mutex<Option<usize>>> =
        Arc::new(std::sync::Mutex::new(None));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let stream_paused = Arc::new(AtomicBool::new(false));
    let capture_dead = Arc::new(AtomicBool::new(false));
    let max_bitrate_kbps = encoder_cfg.bitrate_kbps;
    let target_bitrate = Arc::new(AtomicU32::new(max_bitrate_kbps));

    let stop_cap = Arc::clone(&stop);
    let capture_stop = Arc::new(AtomicBool::new(false));
    let capture_stop_thread = Arc::clone(&capture_stop);
    let fk_cap = Arc::clone(&force_keyframe);
    let stream_paused_cap = Arc::clone(&stream_paused);
    let dead_cap = Arc::clone(&capture_dead);
    let state_cap = Arc::clone(&capture_state);
    let tx_slot_cap = Arc::clone(&active_pkt_tx);
    let ctrl_slot_cap = Arc::clone(&active_ctrl_tx);
    let init_cursor_cap = Arc::clone(&send_initial_cursor);
    let init_monitors_cap = Arc::clone(&send_initial_monitors);
    let monitor_switch_cap = Arc::clone(&pending_monitor_switch);
    let target_bitrate_cap = Arc::clone(&target_bitrate);
    let input_guard_cap = Arc::clone(&input_guard);
    let quic_host_cap = Arc::clone(&quic_host);
    let frame_interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));

    let capture_thread = thread::Builder::new()
        .name("localdesk-host-encode".to_string())
        .spawn(move || {
            let mut last_frame: Option<Arc<CapturedFrame>> = None;
            let mut deferred_for = None;
            let mut last_emitted_seq: Option<u64> = None;
            let mut was_available = init_available;
            let mut prev_state = init_state;
            let mut capture_active = true;
            let mut redraw_pacer = ContinuousRedrawPacer::new(frame_interval);
            let mut published = None;
            let mut encode = |encoder: &mut DesktopEncoder, frame: &Arc<CapturedFrame>,
                              key: bool, sid: u64, counters: &HostSessionCounters| {
                let desired = target_bitrate_cap.load(Ordering::Acquire);
                let packet = encoder.update_rate(desired)
                    .and_then(|()| encoder.encode_shared(frame, key));
                if let Some(observe) = &mut encoder_observer {
                    observe(encoder);
                }
                // Capture may switch backends on resize, device loss or RC failure.
                let state = (sid, encoder.name(), encoder.needs_drop_spacing());
                if published != Some(state) {
                    if let Ok(mut b) = counters.backend.lock() {
                        *b = Some((state.1, state.2));
                    }
                    let (w, h) = encoder.output_resolution();
                    quic_host_cap.update_stream_info(w, h, encoder.codec(), state.1);
                    published = Some(state);
                }
                packet
            };
            while !stop_cap.load(Ordering::Acquire) && !capture_stop_thread.load(Ordering::Acquire) {
                let avail = capturer.is_available();
                let cur_state = capturer.availability_state();
                state_cap.store(cur_state as u8, Ordering::Release);
                if cur_state != prev_state {
                    info!(
                        prev_state = prev_state.as_str(),
                        cur_state = cur_state.as_str(),
                        "capture availability state changed"
                    );
                    prev_state = cur_state;
                }
                if init_monitors_cap.swap(false, Ordering::AcqRel) {
                    if let Some(ctrl_tx) = ctrl_slot_cap
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|(_, tx)| tx.clone()))
                    {
                        let _ = ctrl_tx.send(build_monitor_list_msg(&*capturer));
                    }
                }
                if !avail {
                    if was_available {
                        was_available = false;
                        if let Some(prev) = last_frame.take() {
                            recycle_capture(capturer.as_mut(), prev);
                        }
                        redraw_pacer.reset();
                        fk_cap.store(true, Ordering::Release);
                        if let Ok(mut guard) = input_guard_cap.lock() {
                            guard.release_all();
                        }
                        warn!(
                            state = cur_state.as_str(),
                            "capture backend unavailable; quarantined cached frame and released held inputs"
                        );
                    }
                    thread::sleep(Duration::from_millis(50));
                    continue;
                } else if !was_available {
                    was_available = true;
                    redraw_pacer.reset();
                    fk_cap.store(true, Ordering::Release);
                    info!("capture backend recovered; requesting fresh IDR keyframe");
                }

                let has_active = tx_slot_cap
                    .lock()
                    .ok()
                    .is_some_and(|g| g.is_some());
                let want_capture = has_active && !stream_paused_cap.load(Ordering::Acquire);
                if want_capture != capture_active {
                    if let Err(err) = capturer.set_capture_active(want_capture) {
                        warn!(want_capture, error = %err, "failed to toggle capture active state");
                    } else {
                        info!(active = want_capture, has_active, "updated screen capture active state");
                    }
                    capture_active = want_capture;
                    redraw_pacer.reset();
                    if want_capture {
                        fk_cap.store(true, Ordering::Release);
                    }
                }

                if !want_capture {
                    redraw_pacer.reset();
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }

                if let Some(target_idx) = monitor_switch_cap
                    .lock()
                    .ok()
                    .and_then(|mut g| g.take())
                {
                    let switch_started = Instant::now();
                    if let Ok(mut guard) = input_guard_cap.lock() {
                        guard.release_all();
                    }
                    match capturer.switch_monitor(target_idx) {
                        Ok(true) => {
                            if let Some(prev) = last_frame.take() {
                                recycle_capture(capturer.as_mut(), prev);
                            }
                            redraw_pacer.reset();
                            fk_cap.store(true, Ordering::Release);
                            init_cursor_cap.store(true, Ordering::Release);
                            info!(
                                target_index = target_idx,
                                switch_ms = switch_started.elapsed().as_secs_f64() * 1000.0,
                                "switched capture monitor"
                            );
                        }
                        Ok(false) => {
                            debug!(
                                target_index = target_idx,
                                "monitor switch request matched current active monitor or unsupported"
                            );
                        }
                        Err(err) => {
                            warn!(
                                target_index = target_idx,
                                error = %err,
                                "monitor switch failed; staying on current monitor"
                            );
                        }
                    }
                    if let Some(ctrl_tx) = ctrl_slot_cap
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|(_, tx)| tx.clone()))
                    {
                        let _ = ctrl_tx.send(build_monitor_list_msg(&*capturer));
                    }
                }

                // Cap continuous damage-driven redraws (e.g. 144Hz compositor) to
                // the configured `--fps` before pulling the freshest captured frame,
                // while keeping the first frame after an idle period at 0ms delay.
                if let Some(rem) = redraw_pacer.sleep_duration(
                    Instant::now(),
                    pace_to_fps || capturer.is_self_paced(),
                    fk_cap.load(Ordering::Acquire),
                ) {
                    thread::sleep(rem);
                }

                let tick_start = Instant::now();
                let cap_res = capturer.next_captured_frame();
                let ctrl_tx_opt = ctrl_slot_cap
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|(_, tx)| tx.clone()));
                flush_capturer_cursor(&mut *capturer, ctrl_tx_opt.as_ref(), &init_cursor_cap);
                // Re-read the active session AFTER `next_captured_frame()` (which may block up
                // to 50ms in DXGI) so an IDR keyframe is never consumed by an evicted
                // session and dropped right across a Takeover boundary.
                let slot_opt = tx_slot_cap
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|(sid, tx, c)| (*sid, tx.clone(), Arc::clone(c))));

                match cap_res {
                    Ok(Some(raw)) => {
                        let raw_w = raw.width();
                        let raw_h = raw.height();
                        let target_w = (raw_w & !1).max(16);
                        let target_h = (raw_h & !1).max(16);
                        if target_w != encoder_cfg.width || target_h != encoder_cfg.height {
                            let old_w = encoder_cfg.width;
                            let old_h = encoder_cfg.height;
                            let rebuild_start = Instant::now();
                            if let Ok(mut guard) = input_guard_cap.lock() {
                                guard.release_all();
                            }
                            let mut next_cfg = encoder_cfg.clone();
                            next_cfg.width = target_w;
                            next_cfg.height = target_h;
                            next_cfg.bitrate_kbps = max_bitrate_kbps;
                            match encoder.rebuild(next_cfg) {
                                Ok(()) => {
                                    encoder_cfg = next_cfg;
                                    let (enc_w, enc_h) = encoder.output_resolution();
                                    quic_host_cap.update_stream_info(
                                        enc_w,
                                        enc_h,
                                        encoder.codec(),
                                        encoder.name(),
                                    );
                                    fk_cap.store(true, Ordering::Release);
                                    redraw_pacer.reset();
                                    info!(
                                        old_w,
                                        old_h,
                                        new_w = enc_w,
                                        new_h = enc_h,
                                        encoder = encoder.name(),
                                        recovery_ms = rebuild_start.elapsed().as_secs_f64() * 1000.0,
                                        "rebuilt host encoder after capture resolution change"
                                    );
                                }
                                Err(err) => {
                                    warn!(
                                        error = %err,
                                        old_w,
                                        old_h,
                                        new_w = raw_w,
                                        new_h = raw_h,
                                        "failed to rebuild encoder for new capture resolution"
                                    );
                                }
                            }
                        }
                        if let Some(prev) = last_frame.replace(Arc::new(raw)) {
                            recycle_capture(capturer.as_mut(), prev);
                        }
                        deferred_for = None;
                        if let Some((sid, tx, counters)) = slot_opt {
                            let key = fk_cap.swap(false, Ordering::AcqRel);
                            let desired_kbps = target_bitrate_cap.load(Ordering::Acquire);
                            let send_stalled = counters.should_defer(
                                key, tx.capacity(), tx.max_capacity(), desired_kbps,
                            );
                            if send_stalled {
                                // A damage-driven desktop may never produce another update.
                                deferred_for = Some(sid);
                                counters.queue_backpressure.fetch_add(1, Ordering::Relaxed);
                            } else if let Some(frame_ref) = last_frame.as_ref() {
                                let encode_start = Instant::now();
                                let pace_anchor = frame_pace_anchor(
                                    encode_start,
                                    tick_start,
                                    frame_ref.capture_us(),
                                    unix_now_us(),
                                    frame_interval,
                                );
                                let res = encode(&mut encoder, frame_ref, key, sid, &counters);
                                if res.is_ok() {
                                    redraw_pacer.mark_encoded(pace_anchor);
                                } else {
                                    deferred_for = Some(sid);
                                }
                                dispatch_encoded_frame(
                                    &tx, &counters, &fk_cap, &mut last_emitted_seq, res, key,
                                );
                            }
                        }
                    }
                    Ok(None) => {
                        if let Some((sid, tx, counters)) = slot_opt {
                            let key = fk_cap.swap(false, Ordering::AcqRel);
                            let pending = deferred_for == Some(sid);
                            if key || (pending && tx.capacity() > 0 && capturer.is_available()
                                && !stream_paused_cap.load(Ordering::Acquire))
                            {
                                if let Some(cached) = last_frame.as_ref() {
                                    // Bypass admission once the queue drains. Keep the
                                    // last update pending if encoding itself failed.
                                    let res = encode(&mut encoder, cached, key, sid, &counters);
                                    if res.is_ok() {
                                        deferred_for = None;
                                    }
                                    dispatch_encoded_frame(
                                        &tx, &counters, &fk_cap, &mut last_emitted_seq, res, key,
                                    );
                                } else if key {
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
    let unlock_accept = Arc::clone(&unlock_coord);
    let accept_task = tokio::spawn(async move {
        while let Some(incoming) = quic_accept.accept_incoming().await {
            let quic_hs = Arc::clone(&quic_accept);
            let stx = session_tx.clone();
            let uc = Arc::clone(&unlock_accept);
            tokio::spawn(async move {
                match quic_hs.complete_handshake(incoming).await {
                    Ok(session) => {
                        if session.client_name == UNLOCK_CLIENT_NAME {
                            handle_unlock_session(session, uc).await;
                        } else {
                            let _ = stx.send(session).await;
                        }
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
            maybe_new = session_rx.recv(), if !single_session || active.is_none() => {
                let Some(new_session) = maybe_new else {
                    break;
                };
                if let Some(cur) = active.take() {
                    info!(old_id = cur.id, "new viewer authenticated; taking over active session");
                    teardown_active_session(
                        cur,
                        CLOSE_CODE_EVICTED_TAKEOVER,
                        b"replaced by new viewer session",
                        &active_pkt_tx,
                        &active_ctrl_tx,
                        &input_guard,
                    )
                    .await;
                }
                next_sid += 1;
                stream_paused.store(false, Ordering::Release);
                let live_meta = HostTelemetryMeta::from_host_info(&quic_host.host_info());
                active = Some(spawn_session_task(
                    next_sid,
                    session_mode,
                    new_session,
                    live_meta,
                    HostSessionShared {
                        max_bitrate_kbps,
                        target_bitrate: &target_bitrate,
                        active_pkt_tx: &active_pkt_tx,
                        active_ctrl_tx: &active_ctrl_tx,
                        send_initial_cursor: &send_initial_cursor,
                        send_initial_monitors: &send_initial_monitors,
                        pending_monitor_switch: &pending_monitor_switch,
                        force_keyframe: &force_keyframe,
                        stream_paused: &stream_paused,
                        input_guard: &input_guard,
                        clipboard_backend: &clipboard_backend,
                        capture_state: &capture_state,
                        can_unlock_gdm: &can_unlock_gdm,
                        single_session,
                        unlock_coord: &unlock_coord,
                    },
                ));
            }
            _ = async {
                if let Some(cur) = active.as_mut() {
                    let _ = (&mut cur.handle).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if active.is_some() => {
                if let Some(finished) = active.take() {
                    if let Ok(mut guard) = input_guard.lock() {
                        guard.end_session(finished.id);
                    }
                }
                stream_paused.store(false, Ordering::Release);
                if single_session {
                    break;
                }
                info!("viewer session ended; waiting for next connection");
            }
            _ = stop_tick.tick() => {}
        }
    }

    if let Some(cur) = active.take() {
        teardown_active_session(
            cur,
            CLOSE_CODE_NORMAL,
            b"host shutting down",
            &active_pkt_tx,
            &active_ctrl_tx,
            &input_guard,
        )
        .await;
    }
    if let Ok(mut slot) = active_pkt_tx.lock() {
        *slot = None;
    }
    if let Ok(mut slot) = active_ctrl_tx.lock() {
        *slot = None;
    }
    capture_stop.store(true, Ordering::Release);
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

    if !single_session && capture_dead.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
        bail!("screen capture terminated unexpectedly");
    }
    Ok(())
}

fn compute_host_status(state: CaptureAvailabilityState, can_unlock_gdm: bool) -> (bool, bool) {
    let locked = state != CaptureAvailabilityState::Ready;
    let can_unlock = state == CaptureAvailabilityState::Locked && can_unlock_gdm;
    (locked, can_unlock)
}

fn build_monitor_list_msg(capturer: &dyn ScreenCapturer) -> ControlMsg {
    let (monitors, active_index) = capturer.monitors();
    ControlMsg::MonitorList {
        monitors: monitors
            .into_iter()
            .map(|m| MonitorInfoMsg {
                index: m.index as u32,
                name: m.name,
                width: m.width,
                height: m.height,
                is_primary: m.is_primary,
            })
            .collect(),
        active_index: active_index as u32,
    }
}

struct HostSessionShared<'a> {
    max_bitrate_kbps: u32,
    target_bitrate: &'a Arc<AtomicU32>,
    active_pkt_tx:
        &'a Arc<std::sync::Mutex<Option<(u64, mpsc::Sender<EncodedPacket>, Arc<HostSessionCounters>)>>>,
    active_ctrl_tx: &'a Arc<std::sync::Mutex<Option<(u64, mpsc::UnboundedSender<ControlMsg>)>>>,
    send_initial_cursor: &'a Arc<AtomicBool>,
    send_initial_monitors: &'a Arc<AtomicBool>,
    pending_monitor_switch: &'a Arc<std::sync::Mutex<Option<usize>>>,
    force_keyframe: &'a Arc<AtomicBool>,
    stream_paused: &'a Arc<AtomicBool>,
    input_guard: &'a Arc<std::sync::Mutex<InputGuard>>,
    clipboard_backend: &'a Arc<std::sync::Mutex<Option<Box<dyn ClipboardBackend>>>>,
    capture_state: &'a Arc<AtomicU8>,
    can_unlock_gdm: &'a Arc<AtomicBool>,
    single_session: bool,
    unlock_coord: &'a Arc<UnlockCoordinator>,
}

fn spawn_session_task(
    sid: u64,
    mode: &'static str,
    session: HostSession,
    meta: HostTelemetryMeta,
    shared: HostSessionShared<'_>,
) -> ActiveSession {
    let HostSessionShared {
        max_bitrate_kbps,
        target_bitrate,
        active_pkt_tx,
        active_ctrl_tx,
        send_initial_cursor,
        send_initial_monitors,
        pending_monitor_switch,
        force_keyframe,
        stream_paused,
        input_guard,
        clipboard_backend,
        capture_state,
        can_unlock_gdm,
        single_session,
        unlock_coord,
    } = shared;
    let session_stop = Arc::new(AtomicBool::new(false));
    let conn = session.handle();
    if let Ok(mut guard) = input_guard.lock() {
        guard.begin_session(sid, session.ordered_pointer_enabled());
    }
    let dgram_tx = session.datagram_sender();
    let dgram_rx = session.datagram_receiver();
    let bulk_tx = session.bulk_sender();
    let bulk_rx = session.bulk_receiver();
    let peer = conn.remote_address().to_string();
    let counters = Arc::new(HostSessionCounters::default());
    let mut control_tx = session.control_tx;
    let mut control_rx = session.control_rx;
    let video_tx = session.video;

    let mut abr_loop = HostAbrLoop::new(
        max_bitrate_kbps,
        Arc::clone(target_bitrate),
        conn.stats(),
        false, // published by the encoder before its first packet
    );
    let target_bitrate_reset = Arc::clone(target_bitrate);

    let (pkt_tx, pkt_rx) = mpsc::channel::<EncodedPacket>(2);
    force_keyframe.store(true, Ordering::Release);
    if let Ok(mut slot) = active_pkt_tx.lock() {
        *slot = Some((sid, pkt_tx, Arc::clone(&counters)));
    }
    info!(sid, datagrams = dgram_tx.is_some(), "viewer authenticated and connected");

    let stop_dgram_rx = Arc::clone(&session_stop);
    let guard_dgram_rx = Arc::clone(input_guard);
    let dgram_recv_task = dgram_rx.map(|rx| {
        tokio::spawn(async move {
            loop {
                if stop_dgram_rx.load(Ordering::Relaxed) {
                    break;
                }
                match rx.recv_datagram().await {
                    Ok(DatagramMsg::MouseMoveAbs(movement)) => {
                        if let Ok(mut guard) = guard_dgram_rx.lock() {
                            guard.handle_datagram_move(sid, movement);
                        }
                    }
                    Ok(DatagramMsg::CursorPos { .. }) => {}
                    Err(_) => break,
                }
            }
        })
    });

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMsg>();
    if let Ok(mut slot) = active_ctrl_tx.lock() {
        *slot = Some((sid, ctrl_out_tx.clone()));
    }
    send_initial_cursor.store(true, Ordering::Release);
    send_initial_monitors.store(true, Ordering::Release);
    let init_state = CaptureAvailabilityState::from_u8(capture_state.load(Ordering::Acquire));
    let (mut last_locked, mut last_can_unlock) =
        compute_host_status(init_state, can_unlock_gdm.load(Ordering::Acquire));
    let _ = ctrl_out_tx.send(ControlMsg::HostStatus {
        locked: last_locked,
        can_unlock: last_can_unlock,
    });
    let stop_send = Arc::clone(&session_stop);
    let ctrl_send_task = tokio::spawn(async move {
        let mut last_cursor_visible: Option<bool> = None;
        let mut pending_settle: Option<(u32, f32, f32, bool, tokio::time::Instant)> = None;
        loop {
            if stop_send.load(Ordering::Relaxed) {
                break;
            }
            tokio::select! {
                maybe_msg = ctrl_out_rx.recv() => {
                    let Some(msg) = maybe_msg else { break; };
                    if stop_send.load(Ordering::Relaxed) {
                        break;
                    }
                    if let ControlMsg::CursorPos { x, y, visible } = msg {
                        if let Some(ref tx) = dgram_tx {
                            if last_cursor_visible == Some(visible) {
                                if let Ok(seq) = tx.send_cursor_pos(x, y, visible) {
                                    pending_settle = Some((
                                        seq,
                                        x,
                                        y,
                                        visible,
                                        tokio::time::Instant::now() + crate::deadline::SETTLE_ECHO_DELAY,
                                    ));
                                    continue;
                                }
                            }
                        }
                        last_cursor_visible = Some(visible);
                        pending_settle = None;
                    }
                    if control_tx.send_control(&msg).await.is_err() {
                        stop_send.store(true, Ordering::Release);
                        break;
                    }
                }
                _ = crate::deadline::wait_until(pending_settle.map(|(_, _, _, _, at)| at)) => {
                    if let Some((seq, x, y, visible, _)) = pending_settle.take() {
                        if let Some(ref tx) = dgram_tx {
                            let _ = tx.resend_cursor_pos(seq, x, y, visible);
                        }
                    }
                }
            }
        }
    });

    let clip_guard = Arc::new(std::sync::Mutex::new(ClipboardGuard::new()));
    let img_guard = Arc::new(std::sync::Mutex::new(ClipboardImageGuard::new()));
    let latest_out_png: Arc<(std::sync::Mutex<Option<Vec<u8>>>, tokio::sync::Notify)> =
        Arc::new((std::sync::Mutex::new(None), tokio::sync::Notify::new()));

    let stop_bulk_tx = Arc::clone(&session_stop);
    let out_png_slot = Arc::clone(&latest_out_png);
    let bulk_send_task = tokio::spawn(async move {
        loop {
            if stop_bulk_tx.load(Ordering::Acquire) {
                break;
            }
            let maybe_png = out_png_slot.0.lock().ok().and_then(|mut g| g.take());
            if let Some(png) = maybe_png {
                let png_len = png.len();
                if let Err(err) = bulk_tx.send_bulk(&BulkMessage::ClipboardImagePng(png)).await {
                    warn!(bytes = png_len, error = %err, "host bulk clipboard image send failed");
                } else {
                    info!(bytes = png_len, direction = "host->viewer", "sent clipboard image sync");
                }
                continue;
            }
            tokio::select! {
                _ = out_png_slot.1.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    });

    let stop_bulk_rx = Arc::clone(&session_stop);
    let img_guard_bulk_rx = Arc::clone(&img_guard);
    let clip_backend_bulk_rx = Arc::clone(clipboard_backend);
    let bulk_recv_task = tokio::spawn(async move {
        while let Some(png) = crate::bulk::next_image(&bulk_rx, &stop_bulk_rx, "host").await {
            let accepted = img_guard_bulk_rx
                .lock()
                .ok()
                .is_some_and(|mut g| g.accept_remote(&png));
            if !accepted {
                continue;
            }
            if let Ok(mut cb_slot) = clip_backend_bulk_rx.lock() {
                if let Some(cb) = cb_slot.as_mut() {
                    if let Err(err) = cb.set_image_png(&png) {
                        warn!(error = %err, "host clipboard set_image_png failed");
                    } else {
                        info!(
                            bytes = png.len(),
                            direction = "viewer->host",
                            "applied remote clipboard image"
                        );
                    }
                }
            }
        }
    });

    let stop_clip = Arc::clone(&session_stop);
    let clip_backend_poll = Arc::clone(clipboard_backend);
    let clip_guard_poll = Arc::clone(&clip_guard);
    let img_guard_poll = Arc::clone(&img_guard);
    let out_png_poll = Arc::clone(&latest_out_png);
    let clip_tx = ctrl_out_tx.clone();
    let cap_state_poll = Arc::clone(capture_state);
    let can_unlock_poll = Arc::clone(can_unlock_gdm);
    let guard_poll = Arc::clone(input_guard);
    let clip_poll_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(200));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_gdm_probe = Instant::now() - Duration::from_secs(5);
        let mut last_input_block = InputBlockStatus::default();
        while !stop_clip.load(Ordering::Acquire) {
            interval.tick().await;
            let cur_state =
                CaptureAvailabilityState::from_u8(cap_state_poll.load(Ordering::Acquire));
            if !single_session
                && cur_state == CaptureAvailabilityState::Locked
                && !can_unlock_poll.load(Ordering::Acquire)
                && last_gdm_probe.elapsed() >= Duration::from_secs(5)
            {
                last_gdm_probe = Instant::now();
                if compute_can_unlock().await {
                    can_unlock_poll.store(true, Ordering::Release);
                }
            }
            let (cur_locked, cur_can_unlock) =
                compute_host_status(cur_state, can_unlock_poll.load(Ordering::Acquire));
            if cur_locked != last_locked || cur_can_unlock != last_can_unlock {
                last_locked = cur_locked;
                last_can_unlock = cur_can_unlock;
                if clip_tx
                    .send(ControlMsg::HostStatus {
                        locked: cur_locked,
                        can_unlock: cur_can_unlock,
                    })
                    .is_err()
                {
                    break;
                }
            }
            let cur_input_block = if cur_locked {
                InputBlockStatus::default()
            } else {
                guard_poll
                    .lock()
                    .ok()
                    .map(|mut g| g.poll_input_block_status())
                    .unwrap_or_default()
            };
            if cur_input_block != last_input_block {
                if cur_input_block.blocked {
                    warn!(
                        reason = %cur_input_block.reason,
                        "host input injection blocked; notifying viewer"
                    );
                } else {
                    info!("host input injection block cleared; notifying viewer");
                }
                last_input_block = cur_input_block.clone();
                if clip_tx
                    .send(ControlMsg::InputBlockStatus {
                        blocked: cur_input_block.blocked,
                        reason: cur_input_block.reason,
                    })
                    .is_err()
                {
                    break;
                }
            }
            let (polled_text, polled_img) = clip_backend_poll
                .lock()
                .ok()
                .map(|mut g| {
                    g.as_mut().map_or((None, None), |cb| {
                        (cb.poll_local_change(), cb.poll_local_image_png())
                    })
                })
                .unwrap_or((None, None));
            if let Some(raw_text) = polled_text {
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
            if let Some(raw_png) = polled_img {
                let send_ok = img_guard_poll
                    .lock()
                    .ok()
                    .is_some_and(|mut g| g.should_send_local(&raw_png));
                if send_ok {
                    if let Ok(mut slot) = out_png_poll.0.lock() {
                        *slot = Some(raw_png);
                    }
                    out_png_poll.1.notify_one();
                }
            }
        }
    });

    let stop_ctrl = Arc::clone(&session_stop);
    let conn_ctrl = conn.clone();
    let fk_ctrl = Arc::clone(force_keyframe);
    let stream_paused_ctrl = Arc::clone(stream_paused);
    let guard_ctrl = Arc::clone(input_guard);
    let clip_backend_rx = Arc::clone(clipboard_backend);
    let clip_guard_rx = Arc::clone(&clip_guard);
    let counters_ctrl = Arc::clone(&counters);
    let pong_tx = ctrl_out_tx;
    let uc_ctrl = Arc::clone(unlock_coord);
    let monitor_switch_ctrl = Arc::clone(pending_monitor_switch);
    let mut ctrl_task = tokio::spawn(async move {
        let mut pli_throttle = PliThrottle::new(PLI_MIN_INTERVAL);
        loop {
            if stop_ctrl.load(Ordering::Relaxed) {
                break;
            }
            match control_rx.recv_control().await {
                Ok(ControlMsg::RequestKeyframe { reason }) => {
                    if pli_throttle.allow(PliOrigin::from_wire(&reason), Instant::now()) {
                        debug!(%reason, "viewer requested keyframe");
                        counters_ctrl.pli_requests.fetch_add(1, Ordering::Relaxed);
                        fk_ctrl.store(true, Ordering::Release);
                    } else {
                        debug!(%reason, "throttled burst keyframe request (PLI)");
                    }
                }
                Ok(msg @ (ControlMsg::Input(_) | ControlMsg::Pointer { .. })) => {
                    if let Ok(mut guard) = guard_ctrl.lock() {
                        if let Err(err) = guard.handle_input(sid, &msg) {
                            warn!(error = %err, "invalid pointer command");
                            conn_ctrl.close(CLOSE_CODE_PROTOCOL_ERROR, b"invalid pointer command");
                            break;
                        }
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
                Ok(ControlMsg::UnlockRequest { password }) => {
                    let uc = Arc::clone(&uc_ctrl);
                    let tx = pong_tx.clone();
                    tokio::spawn(async move {
                        let reply = uc.unlock(password).await;
                        let _ = tx.send(reply);
                    });
                }
                Ok(ControlMsg::SwitchMonitor { index }) => {
                    info!(target_index = index, "viewer requested monitor switch");
                    if let Ok(mut slot) = monitor_switch_ctrl.lock() {
                        *slot = Some(index as usize);
                    }
                }
                Ok(ControlMsg::SetStreaming { paused }) => {
                    let prev = stream_paused_ctrl.swap(paused, Ordering::AcqRel);
                    if prev != paused {
                        info!(paused, "viewer updated streaming pause state");
                        if !paused {
                            fk_ctrl.store(true, Ordering::Release);
                        }
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    log_host_control_close(&err);
                    stop_ctrl.store(true, Ordering::Release);
                    break;
                }
            }
        }
        if let Ok(mut guard) = guard_ctrl.lock() {
            guard.end_session(sid);
        }
    });

    let stop_video = Arc::clone(&session_stop);
    let conn_video = conn.clone();
    let slot_cleanup = Arc::clone(active_pkt_tx);
    let ctrl_slot_cleanup = Arc::clone(active_ctrl_tx);
    let guard_cleanup = Arc::clone(input_guard);

    let handle = tokio::spawn(async move {
        let mut telemetry = HostTelemetryRecorder::new(
            sid,
            mode,
            peer,
            meta,
            Arc::clone(&counters),
            conn_video.stats(),
        );
        let (mut sent_rx, video_send_task) = spawn_video_send_task(
            video_tx,
            pkt_rx,
            Arc::clone(&counters),
            Arc::clone(&stop_video),
        );
        let mut abr_tick = tokio::time::interval(ABR_TICK_INTERVAL);
        abr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        abr_tick.tick().await;
        let mut telemetry_tick = tokio::time::interval(TELEMETRY_INTERVAL);
        telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        telemetry_tick.tick().await;

        let mut recent_rtt = RecentRtt::default();
        let mut ctrl_done = false;
        loop {
            tokio::select! {
                maybe_sent = sent_rx.recv() => {
                    let Some((header, payload_len, sent_done_us)) = maybe_sent else { break; };
                    if stop_video.load(Ordering::Relaxed) {
                        break;
                    }
                    let now = Instant::now();
                    if recent_rtt.due(now) {
                        let rise = recent_rtt.sample(now, conn_video.stats().rtt_us);
                        counters.rtt_rise_us.store(rise, Ordering::Relaxed);
                        counters.rtt_sample_us.store(sent_done_us, Ordering::Release);
                    }
                    telemetry.record_sent_header(&header, payload_len, sent_done_us);
                }
                _ = abr_tick.tick() => {
                    if let Ok(backend) = counters.backend.lock() {
                        if let Some((name, space)) = *backend {
                            abr_loop.space_drops = space;
                            if telemetry.meta.encoder != name {
                                telemetry.meta.encoder = name.into();
                            }
                        }
                    }
                    abr_loop.step(conn_video.stats(), &counters);
                }
                _ = telemetry_tick.tick() => {
                    telemetry.emit_interval(conn_video.stats());
                }
                _ = &mut ctrl_task => {
                    ctrl_done = true;
                    break;
                }
            }
        }
        telemetry.emit_session_end(conn_video.stats());
        target_bitrate_reset.store(max_bitrate_kbps, Ordering::Release);
        stop_video.store(true, Ordering::Release);
        video_send_task.abort();
        conn_video.close(CLOSE_CODE_NORMAL, b"host session ended");
        let _ = video_send_task.await;
        clip_poll_task.abort();
        bulk_send_task.abort();
        bulk_recv_task.abort();
        ctrl_send_task.abort();
        if let Some(ref t) = dgram_recv_task {
            t.abort();
        }
        if let Ok(mut slot) = slot_cleanup.lock() {
            if slot.as_ref().is_some_and(|(id, _, _)| *id == sid) {
                *slot = None;
            }
        }
        if let Ok(mut slot) = ctrl_slot_cleanup.lock() {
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
        let _ = bulk_send_task.await;
        let _ = bulk_recv_task.await;
        let _ = ctrl_send_task.await;
        if let Some(t) = dgram_recv_task {
            let _ = t.await;
        }
        if let Ok(mut guard) = guard_cleanup.lock() {
            guard.end_session(sid);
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
    close_code: u32,
    close_reason: &[u8],
    active_pkt_tx: &Arc<
        std::sync::Mutex<Option<(u64, mpsc::Sender<EncodedPacket>, Arc<HostSessionCounters>)>>,
    >,
    active_ctrl_tx: &Arc<std::sync::Mutex<Option<(u64, mpsc::UnboundedSender<ControlMsg>)>>>,
    input_guard: &Arc<std::sync::Mutex<InputGuard>>,
) {
    cur.session_stop.store(true, Ordering::Release);
    if let Ok(mut guard) = input_guard.lock() {
        guard.end_session(cur.id);
    }
    cur.conn.close(close_code, close_reason);
    if let Ok(mut slot) = active_pkt_tx.lock() {
        if slot.as_ref().is_some_and(|(id, _, _)| *id == cur.id) {
            *slot = None;
        }
    }
    if let Ok(mut slot) = active_ctrl_tx.lock() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_core::RawFrame;
    use localdesk_proto::{InputEvent, InputStateTracker, PixelFormat};
    use localdesk_transport::QuicClient;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Mutex;

    struct ToggleCapturer {
        width: u32,
        height: u32,
        available: Arc<AtomicBool>,
        seq: Arc<AtomicU64>,
        emitted_while_available: Arc<AtomicU64>,
    }

    impl ScreenCapturer for ToggleCapturer {
        fn resolution(&self) -> (u32, u32) {
            (self.width, self.height)
        }

        fn is_available(&self) -> bool {
            self.available.load(Ordering::Acquire)
        }

        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            if !self.is_available() {
                return Ok(None);
            }
            let seq = self.seq.fetch_add(1, Ordering::AcqRel);
            self.emitted_while_available.fetch_add(1, Ordering::Relaxed);
            // Emit one frame immediately per new availability phase, then idle `None` until forced or bumped.
            let val = ((seq % 200) + 20) as u8;
            let len = (self.width * self.height * 4) as usize;
            Ok(Some(RawFrame {
                seq,
                width: self.width,
                height: self.height,
                stride: self.width * 4,
                format: PixelFormat::Bgra,
                data: vec![val; len],
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            }))
        }
    }

    struct MockInjectorState {
        tracker: InputStateTracker,
        release_all_calls: usize,
    }

    struct MockInjector {
        state: Arc<Mutex<MockInjectorState>>,
    }

    impl InputInjector for MockInjector {
        fn inject(&mut self, event: &InputEvent) -> Result<()> {
            let mut g = self.state.lock().unwrap();
            g.tracker.apply(event);
            Ok(())
        }

        fn release_all(&mut self) -> Result<()> {
            let mut g = self.state.lock().unwrap();
            g.release_all_calls += 1;
            let _ = g.tracker.release_all();
            Ok(())
        }
    }

    #[tokio::test]
    async fn serve_sessions_quarantines_stale_frame_and_releases_keys_on_capture_unavailability() {
        let available = Arc::new(AtomicBool::new(true));
        let seq = Arc::new(AtomicU64::new(0));
        let emitted = Arc::new(AtomicU64::new(0));
        let capturer = Box::new(ToggleCapturer {
            width: 128,
            height: 64,
            available: Arc::clone(&available),
            seq: Arc::clone(&seq),
            emitted_while_available: Arc::clone(&emitted),
        });
        let inj_state = Arc::new(Mutex::new(MockInjectorState {
            tracker: InputStateTracker::new(),
            release_all_calls: 0,
        }));
        let injector = Box::new(MockInjector {
            state: Arc::clone(&inj_state),
        });

        let prepared = prepare_host_with_capturer(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            capturer,
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            30,
            true,
        )
        .expect("prepare host")
        .with_injector(Some(injector));

        let addr = prepared.local_addr().expect("addr");
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

        // 1. Viewer 1 connects while available, receives frames, and holds a key.
        let (mut s1, _) = QuicClient::connect(addr, &fp, &tok, "v1")
            .await
            .expect("v1 connect");
        let pkt1 = tokio::time::timeout(Duration::from_secs(3), s1.video.recv_video_frame())
            .await
            .expect("v1 first frame timeout")
            .expect("v1 first frame");
        assert!(pkt1.header.is_keyframe);
        let max_s1_seq = pkt1.header.seq;
        s1.control_tx
            .send_control(&ControlMsg::Input(InputEvent::Key {
                scancode: 0x04,
                pressed: true,
            }))
            .await
            .expect("send held key");

        for _ in 0..40 {
            if inj_state.lock().unwrap().tracker.active_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 1);

        // 2. Flip capture unavailable -> held inputs must be released and last_raw quarantined.
        available.store(false, Ordering::Release);
        for _ in 0..40 {
            if inj_state.lock().unwrap().tracker.active_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        {
            let g = inj_state.lock().unwrap();
            assert_eq!(g.tracker.active_count(), 0);
            assert!(g.release_all_calls >= 1);
        }
        drop(s1);
        tokio::time::sleep(Duration::from_millis(60)).await;

        // 3. Viewer 2 connects while unavailable -> must receive ZERO stale frames.
        let (s2, _) = QuicClient::connect(addr, &fp, &tok, "v2")
            .await
            .expect("v2 connect");
        let stale_attempt =
            tokio::time::timeout(Duration::from_millis(200), s2.video.recv_video_frame()).await;
        assert!(
            stale_attempt.is_err(),
            "Viewer 2 unexpectedly received a stale frame while capture was unavailable"
        );

        // 4. Flip capture available again -> Viewer 2 immediately receives a fresh IDR keyframe.
        available.store(true, Ordering::Release);
        let pkt2 = tokio::time::timeout(Duration::from_secs(3), s2.video.recv_video_frame())
            .await
            .expect("v2 recovered frame timeout")
            .expect("v2 recovered frame");
        assert!(pkt2.header.is_keyframe);
        assert!(pkt2.header.seq > max_s1_seq);

        drop(s2);
        stop.store(true, Ordering::Release);
        let _ = host_task.await;
    }

    #[tokio::test]
    async fn unlock_session_does_not_evict_active_viewer() {
        let available = Arc::new(AtomicBool::new(true));
        let capturer = Box::new(ToggleCapturer {
            width: 128,
            height: 64,
            available: Arc::clone(&available),
            seq: Arc::new(AtomicU64::new(0)),
            emitted_while_available: Arc::new(AtomicU64::new(0)),
        });

        let prepared = prepare_host_with_capturer(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            capturer,
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            30,
            true,
        )
        .expect("prepare host");

        let addr = prepared.local_addr().expect("addr");
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

        let (mut v1, _) = QuicClient::connect(addr, &fp, &tok, "viewer-keepalive")
            .await
            .expect("v1 connect");
        let first_status = v1.control_rx.recv_control().await.expect("initial HostStatus");
        assert!(matches!(first_status, ControlMsg::HostStatus { locked: false, .. }));

        // Connect isolated unlock helper; must reply cleanly AND keep v1 alive.
        let (mut unl, _) = QuicClient::connect(addr, &fp, &tok, UNLOCK_CLIENT_NAME)
            .await
            .expect("unlock connect");
        unl.control_tx
            .send_control(&ControlMsg::UnlockRequest {
                password: "dummy-password".to_string(),
            })
            .await
            .expect("send unlock");
        let res = tokio::time::timeout(Duration::from_secs(3), unl.control_rx.recv_control())
            .await
            .expect("unlock result timeout")
            .expect("unlock result");
        assert!(matches!(res, ControlMsg::UnlockResult { ok: false, .. }));

        // Active viewer v1 control stream must still respond to Ping!
        v1.control_tx
            .send_control(&ControlMsg::Ping { client_us: 42 })
            .await
            .expect("ping v1");
        let mut got_pong = false;
        for _ in 0..4 {
            let msg = tokio::time::timeout(Duration::from_secs(2), v1.control_rx.recv_control())
                .await
                .expect("v1 pong timeout")
                .expect("v1 ctrl msg");
            if matches!(msg, ControlMsg::Pong { client_us: 42, .. }) {
                got_pong = true;
                break;
            }
        }
        assert!(got_pong, "expected Pong(42) on active viewer v1");

        drop(unl);
        drop(v1);
        stop.store(true, Ordering::Release);
        let _ = host_task.await;
    }

    #[test]
    fn pli_throttle_limits_bursts_and_allows_user_override() {
        let mut throttle = PliThrottle::new(Duration::from_millis(250));
        let t0 = Instant::now();
        assert!(throttle.allow(PliOrigin::Recovery, t0));
        assert!(!throttle.allow(PliOrigin::Recovery, t0 + Duration::from_millis(50)));
        assert!(!throttle.allow(PliOrigin::Recovery, t0 + Duration::from_millis(200)));
        // Manual user request (`user ...`) always bypasses throttle.
        assert!(throttle.allow(PliOrigin::User, t0 + Duration::from_millis(210)));
        // Cooldown window restarts from the accepted user request.
        assert!(!throttle.allow(PliOrigin::Recovery, t0 + Duration::from_millis(300)));
        assert!(throttle.allow(PliOrigin::Recovery, t0 + Duration::from_millis(470)));
    }

    #[tokio::test]
    async fn bug7_bad_token_does_not_block_valid_viewer_connect() {
        let capturer = Box::new(ToggleCapturer {
            width: 128,
            height: 64,
            available: Arc::new(AtomicBool::new(true)),
            seq: Arc::new(AtomicU64::new(0)),
            emitted_while_available: Arc::new(AtomicU64::new(0)),
        });
        let prepared = prepare_host_with_capturer(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            capturer,
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            30,
            true,
        )
        .expect("prepare host");
        let addr = prepared.local_addr().unwrap();
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

        // Concurrently hammer invalid token handshakes while valid viewer connects.
        let mut bad_tasks = Vec::new();
        for i in 0..3 {
            let fp_c = fp.clone();
            bad_tasks.push(tokio::spawn(async move {
                QuicClient::connect(addr, &fp_c, "wrong-token-000", &format!("bad-{i}")).await
            }));
        }
        let (good, _) = tokio::time::timeout(
            Duration::from_secs(3),
            QuicClient::connect(addr, &fp, &tok, "valid-viewer"),
        )
        .await
        .expect("valid viewer connect timeout")
        .expect("valid viewer connect");
        let pkt = tokio::time::timeout(Duration::from_secs(3), good.video.recv_video_frame())
            .await
            .expect("first frame timeout")
            .expect("first frame");
        assert!(pkt.header.is_keyframe);
        for t in bad_tasks {
            assert!(t.await.unwrap().is_err());
        }

        drop(good);
        stop.store(true, Ordering::Release);
        let _ = host_task.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_send_delivers_last_update_once_when_capture_goes_idle() -> Result<()> {
        const LAST: u64 = 12;
        struct FiniteCapture {
            source: SyntheticCapturer,
            last_us: Option<u64>,
            idle: Option<tokio::sync::oneshot::Sender<u64>>,
        }
        impl ScreenCapturer for FiniteCapture {
            fn resolution(&self) -> (u32, u32) {
                self.source.resolution()
            }

            fn next_frame(&mut self) -> Result<Option<RawFrame>> {
                if let Some(ts) = self.last_us {
                    if let Some(idle) = self.idle.take() {
                        let _ = idle.send(ts);
                    }
                    return Ok(None);
                }
                let frame = self.source.next_frame()?.expect("synthetic frame");
                if frame.seq == LAST {
                    self.last_us = Some(frame.capture_us);
                }
                Ok(Some(frame))
            }
        }

        let (idle, idle_rx) = tokio::sync::oneshot::channel();
        let prepared = prepare_host_with_capturer(
            "127.0.0.1:0".parse()?,
            Box::new(FiniteCapture {
                source: SyntheticCapturer::new(320, 180),
                last_us: None,
                idle: Some(idle),
            }),
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            60,
            true,
        )?;
        let addr = prepared.local_addr()?;
        let fp = prepared.fingerprint().to_owned();
        let token = prepared.pairing_token().to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let host = tokio::spawn(serve_single_session(prepared, stop.clone()));
        let (client, _) = QuicClient::connect(addr, &fp, &token, "static-tail").await?;

        // Withhold stream credit until the last capture has passed the full send queue.
        let timeout = Duration::from_secs(2);
        let observed = tokio::time::timeout(timeout, async {
            let last_us = idle_rx.await?;
            let mut seqs = Vec::new();
            let last = loop {
                let header = client.video.recv_video_frame().await?.header;
                seqs.push(header.seq);
                if header.seq == LAST {
                    break header;
                }
            };
            let extra = tokio::time::timeout(
                Duration::from_millis(100),
                client.video.recv_video_frame(),
            )
            .await;
            Ok::<_, anyhow::Error>((seqs, last, last_us, extra))
        })
        .await;
        client.close("done");
        stop.store(true, Ordering::Release);
        tokio::time::timeout(timeout, host).await???;
        let (seqs, last, last_us, extra) = observed.context("static update timed out")??;
        assert_eq!(last.timestamps.capture_us, last_us);
        assert!(!last.is_keyframe, "ordinary update forced a keyframe");
        assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(seqs.len() < LAST as usize + 1, "send stall did not shed any frames");
        assert!(extra.is_err(), "duplicate update on static desktop");
        Ok(())
    }

    #[tokio::test]
    async fn bug8_and_26_static_disconnect_and_stalled_send_release_keys_fast() {
        struct ControllableStaticCapturer {
            width: u32,
            height: u32,
            emit_remaining: Arc<AtomicU64>,
            seq: u64,
        }
        impl ScreenCapturer for ControllableStaticCapturer {
            fn resolution(&self) -> (u32, u32) {
                (self.width, self.height)
            }
            fn next_frame(&mut self) -> Result<Option<RawFrame>> {
                if self.emit_remaining.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                    if v > 0 { Some(v - 1) } else { None }
                }).is_ok() {
                    let s = self.seq;
                    self.seq += 1;
                    let len = (self.width * self.height * 4) as usize;
                    return Ok(Some(RawFrame {
                        seq: s,
                        width: self.width,
                        height: self.height,
                        stride: self.width * 4,
                        format: PixelFormat::Bgra,
                        data: vec![((s % 200) + 10) as u8; len],
                        dirty_rects: Vec::new(),
                        capture_us: unix_now_us(),
                    }));
                }
                thread::sleep(Duration::from_millis(5));
                Ok(None)
            }
        }

        let emit_remaining = Arc::new(AtomicU64::new(1));
        let capturer = Box::new(ControllableStaticCapturer {
            width: 128,
            height: 64,
            emit_remaining: Arc::clone(&emit_remaining),
            seq: 0,
        });
        let inj_state = Arc::new(Mutex::new(MockInjectorState {
            tracker: InputStateTracker::new(),
            release_all_calls: 0,
        }));
        let injector = Box::new(MockInjector {
            state: Arc::clone(&inj_state),
        });
        let prepared = prepare_host_with_capturer(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            capturer,
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            60,
            false,
        )
        .expect("prepare host")
        .with_injector(Some(injector));

        let addr = prepared.local_addr().unwrap();
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

        // Bug #8: Hold key during static screen (`Ok(None)`), disconnect, verify release < 500ms.
        let (mut s1, _) = QuicClient::connect(addr, &fp, &tok, "static-v1")
            .await
            .expect("v1 connect");
        let _ = tokio::time::timeout(Duration::from_secs(3), s1.video.recv_video_frame())
            .await
            .expect("v1 initial frame")
            .expect("v1 frame");
        s1.control_tx
            .send_control(&ControlMsg::Input(InputEvent::Key {
                scancode: 0x04,
                pressed: true,
            }))
            .await
            .unwrap();
        for _ in 0..40 {
            if inj_state.lock().unwrap().tracker.active_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 1);
        let disc_start = Instant::now();
        drop(s1);
        while disc_start.elapsed() < Duration::from_millis(500) {
            if inj_state.lock().unwrap().tracker.active_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            inj_state.lock().unwrap().tracker.active_count(),
            0,
            "Bug #8: held key must release within 500ms on static screen disconnect"
        );

        // Bug #26: flood frames while viewer stops draining video channel (stalled send), then disconnect.
        let (mut s2, _) = QuicClient::connect(addr, &fp, &tok, "stalled-v2")
            .await
            .expect("v2 connect");
        emit_remaining.store(500, Ordering::Release);
        s2.control_tx
            .send_control(&ControlMsg::Input(InputEvent::Key {
                scancode: 0x05,
                pressed: true,
            }))
            .await
            .unwrap();
        for _ in 0..40 {
            if inj_state.lock().unwrap().tracker.active_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stall_disc_start = Instant::now();
        drop(s2);
        while stall_disc_start.elapsed() < Duration::from_millis(500) {
            if inj_state.lock().unwrap().tracker.active_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            inj_state.lock().unwrap().tracker.active_count(),
            0,
            "Bug #26: control channel must not starve key release when video send stalls"
        );

        stop.store(true, Ordering::Release);
        let _ = host_task.await;
    }

    #[tokio::test]
    async fn bug9_takeover_barrier_mid_next_frame_preserves_idr_for_new_viewer() {
        struct BarrierCapturer {
            arm_barrier: Arc<AtomicBool>,
            entered: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
            return_some: Arc<AtomicBool>,
            seq: u64,
        }
        impl ScreenCapturer for BarrierCapturer {
            fn resolution(&self) -> (u32, u32) {
                (128, 64)
            }
            fn next_frame(&mut self) -> Result<Option<RawFrame>> {
                if self.arm_barrier.swap(false, Ordering::AcqRel) {
                    self.entered.store(true, Ordering::Release);
                    while !self.release.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(2));
                    }
                    self.entered.store(false, Ordering::Release);
                    self.release.store(false, Ordering::Release);
                    if !self.return_some.load(Ordering::Acquire) {
                        return Ok(None);
                    }
                }
                let s = self.seq;
                self.seq += 1;
                Ok(Some(RawFrame {
                    seq: s,
                    width: 128,
                    height: 64,
                    stride: 128 * 4,
                    format: PixelFormat::Bgra,
                    data: vec![((s % 200) + 15) as u8; 128 * 64 * 4],
                    dirty_rects: Vec::new(),
                    capture_us: unix_now_us(),
                }))
            }
        }

        let arm = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let return_some = Arc::new(AtomicBool::new(true));
        let capturer = Box::new(BarrierCapturer {
            arm_barrier: Arc::clone(&arm),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            return_some: Arc::clone(&return_some),
            seq: 0,
        });
        let prepared = prepare_host_with_capturer(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            capturer,
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            30,
            true,
        )
        .expect("prepare host");
        let addr = prepared.local_addr().unwrap();
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

        let (v1, _) = QuicClient::connect(addr, &fp, &tok, "v1").await.unwrap();
        let p1 = tokio::time::timeout(Duration::from_secs(3), v1.video.recv_video_frame())
            .await
            .unwrap()
            .unwrap();
        assert!(p1.header.is_keyframe);

        // Phase A: Takeover occurs mid-next_frame() when next_frame() returns Ok(Some).
        return_some.store(true, Ordering::Release);
        arm.store(true, Ordering::Release);
        for _ in 0..100 {
            if entered.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(entered.load(Ordering::Acquire));
        let (mut v2, _) = QuicClient::connect(addr, &fp, &tok, "v2").await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), v2.control_rx.recv_control())
            .await
            .unwrap()
            .unwrap();
        release.store(true, Ordering::Release);
        let p2 = tokio::time::timeout(Duration::from_secs(3), v2.video.recv_video_frame())
            .await
            .unwrap()
            .unwrap();
        assert!(p2.header.is_keyframe, "v2 must receive fresh IDR after Ok(Some) takeover");

        // Phase B: Takeover occurs mid-next_frame() when next_frame() returns Ok(None).
        return_some.store(false, Ordering::Release);
        arm.store(true, Ordering::Release);
        for _ in 0..100 {
            if entered.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(entered.load(Ordering::Acquire));
        let (mut v3, _) = QuicClient::connect(addr, &fp, &tok, "v3").await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), v3.control_rx.recv_control())
            .await
            .unwrap()
            .unwrap();
        release.store(true, Ordering::Release);
        let p3 = tokio::time::timeout(Duration::from_secs(3), v3.video.recv_video_frame())
            .await
            .unwrap()
            .unwrap();
        assert!(
            p3.header.is_keyframe,
            "v3 must receive fresh IDR from last_raw even when next_frame returns Ok(None)"
        );

        drop(v1);
        drop(v2);
        drop(v3);
        stop.store(true, Ordering::Release);
        let _ = host_task.await;
    }

    #[tokio::test]
    async fn bug15_unlock_coordinator_cooldown_and_password_scrub() {
        let mut storage = String::from("test-口令");
        let len = storage.len();
        drop(PasswordScrub(&mut storage));
        assert_eq!(storage.as_bytes(), vec![0; len]);

        let coord = UnlockCoordinator::new();
        let empty = coord.unlock_with(String::new(), |_| Box::pin(async { Ok(()) })).await;
        assert!(matches!(empty, ControlMsg::UnlockResult { ok: false, .. }));

        let calls = Arc::new(AtomicU64::new(0));
        let c1 = Arc::clone(&calls);
        let r1 = coord
            .unlock_with("bad".to_string(), move |_| {
                Box::pin(async move {
                    c1.fetch_add(1, Ordering::Relaxed);
                    Err(UnlockPrecheck::Failed("wrong password".into()))
                })
            })
            .await;
        assert!(matches!(r1, ControlMsg::UnlockResult { ok: false, .. }));

        // Immediate retry within 1s must be rejected by cooldown without invoking attempt().
        let c2 = Arc::clone(&calls);
        let r2 = coord
            .unlock_with("bad2".to_string(), move |_| {
                Box::pin(async move {
                    c2.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })
            })
            .await;
        match r2 {
            ControlMsg::UnlockResult { ok, message } => {
                assert!(!ok);
                assert!(message.contains("rate limited"));
            }
            _ => panic!("expected UnlockResult"),
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn bug18_prop_continuous_redraw_pacer_500_seeds_never_compounds_drift() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let interval = Duration::from_micros(16_666);
        let t0 = Instant::now();
        for _seed in 0..500 {
            let mut pacer = ContinuousRedrawPacer::new(interval);
            let mut now = t0;
            // First frame after idle or forced IDR has 0 sleep.
            assert_eq!(pacer.sleep_duration(now, false, false), None);

            for _step in 0..40 {
                let encode_start = now;
                let encode_us = (next_u64() % 22_000) + 500;
                pacer.mark_encoded(encode_start);
                now += Duration::from_micros(encode_us);

                // Bypass cases never sleep.
                assert_eq!(pacer.sleep_duration(now, true, false), None);
                assert_eq!(pacer.sleep_duration(now, false, true), None);

                let sleep = pacer.sleep_duration(now, false, false);
                if Duration::from_micros(encode_us) >= interval {
                    assert_eq!(sleep, None);
                } else {
                    let s = sleep.expect("expected residual pace sleep");
                    assert_eq!(s + Duration::from_micros(encode_us), interval);
                    now += s;
                }
            }
        }
    }

    #[test]
    fn frame_pace_anchor_subtracts_capture_overhead_and_clamps() {
        let interval = Duration::from_micros(16_666);
        let tick_start = Instant::now();
        let encode_start = tick_start + Duration::from_millis(5);
        // Suppose DXGI AcquireNextFrame->Map->memcpy took 4 ms before encode_start.
        let anchor = frame_pace_anchor(encode_start, tick_start, 1_000_000, 1_004_000, interval);
        assert_eq!(encode_start.duration_since(anchor), Duration::from_millis(4));

        // With 4 ms capture + 8 ms encode = 12 ms total, residual sleep should be ~4.666 ms
        // so full cycle stays at 60 fps instead of 5ms + 16.666ms = 46 fps.
        let mut pacer = ContinuousRedrawPacer::new(interval);
        pacer.mark_encoded(anchor);
        let after_encode = encode_start + Duration::from_millis(8);
        let sleep = pacer
            .sleep_duration(after_encode, false, false)
            .expect("expected residual sleep");
        assert_eq!(
            Duration::from_millis(4) + Duration::from_millis(8) + sleep,
            interval
        );

        // Extreme/skewed timestamps clamp safely to frame_interval (never panic).
        let clamped = frame_pace_anchor(encode_start, tick_start, 1_000_000, 5_000_000, interval);
        assert_eq!(encode_start.duration_since(clamped), interval);
    }

    #[tokio::test]
    async fn bug19_mid_session_resize_updates_stream_info_releases_keys_and_emits_idr() {
        struct ResizeCapturer {
            phase: Arc<AtomicBool>, // false -> 128x64, true -> 160x96
            seq: u64,
        }
        impl ScreenCapturer for ResizeCapturer {
            fn resolution(&self) -> (u32, u32) {
                if self.phase.load(Ordering::Acquire) {
                    (160, 96)
                } else {
                    (128, 64)
                }
            }
            fn next_frame(&mut self) -> Result<Option<RawFrame>> {
                let (w, h) = self.resolution();
                let s = self.seq;
                self.seq += 1;
                Ok(Some(RawFrame {
                    seq: s,
                    width: w,
                    height: h,
                    stride: w * 4,
                    format: PixelFormat::Bgra,
                    data: vec![((s % 200) + 10) as u8; (w * h * 4) as usize],
                    dirty_rects: Vec::new(),
                    capture_us: unix_now_us(),
                }))
            }
        }

        let phase = Arc::new(AtomicBool::new(false));
        let capturer = Box::new(ResizeCapturer {
            phase: Arc::clone(&phase),
            seq: 0,
        });
        let inj_state = Arc::new(Mutex::new(MockInjectorState {
            tracker: InputStateTracker::new(),
            release_all_calls: 0,
        }));
        let injector = Box::new(MockInjector {
            state: Arc::clone(&inj_state),
        });
        let prepared = prepare_host_with_capturer(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            capturer,
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            30,
            true,
        )
        .expect("prepare host")
        .with_injector(Some(injector));

        let addr = prepared.local_addr().unwrap();
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

        let (mut s1, w1) = QuicClient::connect(addr, &fp, &tok, "resize-v1").await.unwrap();
        assert!(matches!(
            w1,
            ControlMsg::Welcome {
                width: 128,
                height: 64,
                ..
            }
        ));
        s1.control_tx
            .send_control(&ControlMsg::Input(InputEvent::Key {
                scancode: 0x04,
                pressed: true,
            }))
            .await
            .unwrap();
        for _ in 0..40 {
            if inj_state.lock().unwrap().tracker.active_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 1);

        // Trigger resolution change 128x64 -> 160x96 mid-session.
        phase.store(true, Ordering::Release);
        let mut resized_idr = None;
        for _ in 0..30 {
            let pkt = tokio::time::timeout(Duration::from_secs(2), s1.video.recv_video_frame())
                .await
                .unwrap()
                .unwrap();
            if pkt.header.width == 160 && pkt.header.height == 96 && pkt.header.is_keyframe {
                resized_idr = Some(pkt);
                break;
            }
        }
        assert!(resized_idr.is_some(), "expected 160x96 IDR after resize");
        assert_eq!(inj_state.lock().unwrap().tracker.active_count(), 0);
        assert!(inj_state.lock().unwrap().release_all_calls >= 1);

        let (s2, w2) = QuicClient::connect(addr, &fp, &tok, "resize-v2").await.unwrap();
        assert!(matches!(
            w2,
            ControlMsg::Welcome {
                width: 160,
                height: 96,
                ..
            }
        ));

        drop(s1);
        drop(s2);
        stop.store(true, Ordering::Release);
        let _ = host_task.await;
    }

    #[test]
    fn bug21_stats_truncated_tracks_overflow_accurately() {
        let meta = HostTelemetryMeta {
            width: 1920,
            height: 1080,
            chroma: ChromaFormat::Yuv420,
            encoder: "x264".into(),
        };
        let counters = Arc::new(HostSessionCounters::default());
        let mut rec = HostTelemetryRecorder::new(
            1,
            "persistent",
            "127.0.0.1:0".into(),
            meta,
            counters,
            QuicStatsSnapshot::default(),
        );
        // Push 650 frames: exceeds window_stats capacity (600) but fits session_stats (36,000).
        for seq in 0..650u64 {
            let hdr = VideoFrameHeader {
                seq,
                is_keyframe: seq == 0,
                width: 1920,
                height: 1080,
                codec: localdesk_proto::VideoCodec::H264,
                chroma: ChromaFormat::Yuv420,
                payload_len: 4096,
                timestamps: localdesk_proto::FrameTimestamps {
                    capture_us: 1000 + seq * 16_666,
                    encode_done_us: 3000 + seq * 16_666,
                    send_us: 3500 + seq * 16_666,
                    recv_us: 0,
                    decode_done_us: 0,
                    present_us: 0,
                },
            };
            rec.record_sent_header(&hdr, 4096, 3600 + seq * 16_666);
        }
        let win_sum = rec.build_summary(
            "interval",
            5000,
            5000,
            rec.win_frames,
            rec.win_bytes,
            rec.win_idr,
            HostCounterSnapshot::default(),
            QuicStatsSnapshot::default(),
            &rec.window_stats,
        );
        assert_eq!(win_sum.stats_samples, 600);
        assert!(win_sum.stats_truncated);

        let ses_sum = rec.build_summary(
            "session_end",
            5000,
            5000,
            rec.tot_frames,
            rec.tot_bytes,
            rec.tot_idr,
            HostCounterSnapshot::default(),
            QuicStatsSnapshot::default(),
            &rec.session_stats,
        );
        assert_eq!(ses_sum.stats_samples, 650);
        assert!(!ses_sum.stats_truncated);
    }

    #[test]
    fn bug24_is_host_control_proto_error_classifies_proto_vs_disconnect() {
        let proto_err: anyhow::Error = localdesk_proto::ProtoError::FrameTooLarge {
            len: 999999,
            max_len: 1024,
        }
        .into();
        assert!(is_host_control_proto_error(&proto_err.context("reading input")));
        for context in ["decode control message", "wait exceeds maximum", "peer closed"] {
            let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut);
            assert!(!is_host_control_proto_error(&anyhow::Error::new(timeout).context(context)));
        }
    }

    #[test]
    fn compute_host_status_maps_unattended_availability_states() {
        assert_eq!(
            compute_host_status(CaptureAvailabilityState::Ready, true),
            (false, false)
        );
        assert_eq!(
            compute_host_status(CaptureAvailabilityState::Locked, true),
            (true, true)
        );
        assert_eq!(
            compute_host_status(CaptureAvailabilityState::Locked, false),
            (true, false)
        );
        assert_eq!(
            compute_host_status(CaptureAvailabilityState::PortalNotReady, true),
            (true, false)
        );
        assert_eq!(
            compute_host_status(CaptureAvailabilityState::ConsentRequired, true),
            (true, false)
        );
    }

    struct StateCapturer {
        width: u32,
        height: u32,
        state: Arc<AtomicU8>,
        seq: Arc<AtomicU64>,
    }

    impl ScreenCapturer for StateCapturer {
        fn resolution(&self) -> (u32, u32) {
            (self.width, self.height)
        }

        fn is_available(&self) -> bool {
            self.availability_state() == CaptureAvailabilityState::Ready
        }

        fn availability_state(&self) -> CaptureAvailabilityState {
            CaptureAvailabilityState::from_u8(self.state.load(Ordering::Acquire))
        }

        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            if !self.is_available() {
                return Ok(None);
            }
            let seq = self.seq.fetch_add(1, Ordering::AcqRel);
            if seq > 0 {
                return Ok(None);
            }
            let len = (self.width * self.height * 4) as usize;
            Ok(Some(RawFrame {
                seq,
                width: self.width,
                height: self.height,
                stride: self.width * 4,
                format: PixelFormat::Bgra,
                data: vec![64; len],
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            }))
        }
    }

    #[tokio::test]
    async fn host_status_updates_across_consent_required_and_ready_transitions() {
        let cap_state = Arc::new(AtomicU8::new(CaptureAvailabilityState::ConsentRequired as u8));
        let capturer = StateCapturer {
            width: 320,
            height: 240,
            state: Arc::clone(&cap_state),
            seq: Arc::new(AtomicU64::new(0)),
        };
        let prepared = prepare_host_with_capturer(
            "127.0.0.1:0".parse().unwrap(),
            Box::new(capturer),
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            30,
            true,
        )
        .expect("prepare host");
        let addr = prepared.local_addr().expect("local addr");
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move {
            serve_sessions(prepared, stop_host).await.expect("serve host");
        });

        let (client, _) = QuicClient::connect(addr, &fp, &tok, "state-viewer")
            .await
            .expect("connect");
        let mut ctrl_rx = client.control_rx;

        let msg1 = tokio::time::timeout(Duration::from_secs(3), ctrl_rx.recv_control())
            .await
            .expect("initial status timeout")
            .expect("initial status");
        assert!(matches!(
            msg1,
            ControlMsg::HostStatus {
                locked: true,
                can_unlock: false
            }
        ));

        cap_state.store(CaptureAvailabilityState::Ready as u8, Ordering::Release);
        let mut saw_ready = false;
        for _ in 0..10 {
            if let Ok(Ok(msg)) =
                tokio::time::timeout(Duration::from_secs(2), ctrl_rx.recv_control()).await
            {
                if matches!(
                    msg,
                    ControlMsg::HostStatus {
                        locked: false,
                        can_unlock: false
                    }
                ) {
                    saw_ready = true;
                    break;
                }
            }
        }
        assert!(saw_ready, "viewer did not observe HostStatus locked=false after Ready");

        stop.store(true, Ordering::Release);
        let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;
    }

    struct MockSwitchCapturer {
        specs: Vec<(String, u32, u32, u8)>,
        active: usize,
        seq: u64,
    }

    impl ScreenCapturer for MockSwitchCapturer {
        fn resolution(&self) -> (u32, u32) {
            let s = &self.specs[self.active];
            (s.1, s.2)
        }

        fn monitors(&self) -> (Vec<localdesk_core::CaptureMonitor>, usize) {
            let list = self
                .specs
                .iter()
                .enumerate()
                .map(|(i, (name, w, h, _))| localdesk_core::CaptureMonitor {
                    index: i,
                    name: name.clone(),
                    width: *w,
                    height: *h,
                    is_primary: i == 0,
                })
                .collect();
            (list, self.active)
        }

        fn switch_monitor(&mut self, index: usize) -> Result<bool> {
            if index >= self.specs.len() {
                anyhow::bail!("monitor index {index} out of range");
            }
            if index == self.active {
                return Ok(false);
            }
            self.active = index;
            // Intentionally reset per-stream seq to 0 (mimics PipeWire StreamRc recreate)
            // to verify Host guarantees monotonic video frame seq across switches.
            self.seq = 0;
            Ok(true)
        }

        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            let (_, w, h, fill) = self.specs[self.active];
            let len = (w * h * 4) as usize;
            let seq = self.seq;
            self.seq += 1;
            Ok(Some(RawFrame {
                seq,
                width: w,
                height: h,
                stride: w * 4,
                format: PixelFormat::Bgra,
                data: vec![fill; len],
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            }))
        }
    }

    #[tokio::test]
    async fn host_monitor_switch_releases_keys_emits_idr_and_broadcasts_list() {
        let capturer = MockSwitchCapturer {
            specs: vec![
                ("MON-A".to_string(), 160, 120, 30),
                ("MON-B-SAME".to_string(), 160, 120, 180),
                ("MON-C-RESIZE".to_string(), 320, 180, 220),
            ],
            active: 0,
            seq: 0,
        };
        let inj_state = Arc::new(Mutex::new(MockInjectorState {
            tracker: InputStateTracker::new(),
            release_all_calls: 0,
        }));
        let injector = MockInjector {
            state: Arc::clone(&inj_state),
        };
        let prepared = prepare_host_with_capturer(
            "127.0.0.1:0".parse().unwrap(),
            Box::new(capturer),
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            60,
            true,
        )
        .expect("prepare host")
        .with_injector(Some(Box::new(injector)));

        let addr = prepared.local_addr().expect("local addr");
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move {
            serve_sessions(prepared, stop_host).await.expect("serve host");
        });

        let (client, _) = QuicClient::connect(addr, &fp, &tok, "mon-viewer")
            .await
            .expect("connect");
        let mut control_tx = client.control_tx;
        let mut ctrl_rx = client.control_rx;
        let video_rx = client.video;

        let mut saw_init = false;
        for _ in 0..8 {
            if let Ok(Ok(ControlMsg::MonitorList { monitors, active_index })) =
                tokio::time::timeout(Duration::from_secs(2), ctrl_rx.recv_control()).await
            {
                assert_eq!(monitors.len(), 3);
                assert_eq!(active_index, 0);
                saw_init = true;
                break;
            }
        }
        assert!(saw_init, "expected initial MonitorList");

        let init_pkt = tokio::time::timeout(Duration::from_secs(2), video_rx.recv_video_frame())
            .await
            .expect("init video timeout")
            .expect("init video pkt");
        let pre_switch_seq = init_pkt.header.seq;

        // Hold a modifier key before switching, then verify ReleaseAll runs on switch.
        control_tx
            .send_control(&ControlMsg::Input(InputEvent::Key {
                scancode: 0xE0,
                pressed: true,
            }))
            .await
            .expect("send key down");
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Same-resolution switch 0 -> 1 must emit fresh IDR and update active_index=1.
        control_tx
            .send_control(&ControlMsg::SwitchMonitor { index: 1 })
            .await
            .expect("switch to 1");
        let mut saw_sw1 = false;
        for _ in 0..10 {
            if let Ok(Ok(ControlMsg::MonitorList { active_index, .. })) =
                tokio::time::timeout(Duration::from_secs(2), ctrl_rx.recv_control()).await
            {
                if active_index == 1 {
                    saw_sw1 = true;
                    break;
                }
            }
        }
        assert!(saw_sw1, "expected MonitorList active_index=1");

        let mut saw_same_res_idr = false;
        let mut post_switch_seq = 0;
        for _ in 0..40 {
            let pkt = tokio::time::timeout(Duration::from_secs(2), video_rx.recv_video_frame())
                .await
                .expect("video timeout")
                .expect("video pkt");
            if pkt.header.is_keyframe
                && pkt.header.width == 160
                && pkt.header.height == 120
                && pkt.header.seq > pre_switch_seq
            {
                saw_same_res_idr = true;
                post_switch_seq = pkt.header.seq;
                break;
            }
        }
        assert!(
            saw_same_res_idr && post_switch_seq > pre_switch_seq,
            "expected monotonic-seq IDR on same-resolution monitor switch"
        );
        {
            let mut g = inj_state.lock().unwrap();
            assert!(
                g.tracker.release_all().is_empty(),
                "expected no held keys after ReleaseAll on monitor switch"
            );
            assert!(g.release_all_calls >= 1);
        }

        // Cross-resolution switch 1 -> 2 must rebuild encoder and emit 320x180 IDR.
        control_tx
            .send_control(&ControlMsg::SwitchMonitor { index: 2 })
            .await
            .expect("switch to 2");
        let mut saw_sw2 = false;
        for _ in 0..10 {
            if let Ok(Ok(ControlMsg::MonitorList { active_index, .. })) =
                tokio::time::timeout(Duration::from_secs(2), ctrl_rx.recv_control()).await
            {
                if active_index == 2 {
                    saw_sw2 = true;
                    break;
                }
            }
        }
        assert!(saw_sw2, "expected MonitorList active_index=2");

        let mut saw_resized_idr = false;
        for _ in 0..40 {
            let pkt = tokio::time::timeout(Duration::from_secs(2), video_rx.recv_video_frame())
                .await
                .expect("video timeout")
                .expect("video pkt");
            if pkt.header.is_keyframe && pkt.header.width == 320 && pkt.header.height == 180 {
                saw_resized_idr = true;
                break;
            }
        }
        assert!(saw_resized_idr, "expected 320x180 IDR on cross-resolution switch");

        stop.store(true, Ordering::Release);
        let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;
    }

    struct MockSuspendCapturer {
        active_transitions: Arc<Mutex<Vec<bool>>>,
        frames_emitted_while_paused: Arc<AtomicU64>,
        paused_flag: Arc<AtomicBool>,
        static_after_first: bool,
        emitted: u64,
    }

    impl ScreenCapturer for MockSuspendCapturer {
        fn resolution(&self) -> (u32, u32) {
            (160, 120)
        }

        fn set_capture_active(&mut self, active: bool) -> Result<()> {
            self.paused_flag.store(!active, Ordering::Release);
            self.active_transitions.lock().unwrap().push(active);
            Ok(())
        }

        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            if self.paused_flag.load(Ordering::Acquire) {
                self.frames_emitted_while_paused
                    .fetch_add(1, Ordering::Relaxed);
            }
            if self.static_after_first && self.emitted > 0 {
                std::thread::sleep(Duration::from_millis(15));
                return Ok(None);
            }
            let seq = self.emitted;
            self.emitted += 1;
            Ok(Some(RawFrame {
                seq,
                width: 160,
                height: 120,
                stride: 160 * 4,
                format: PixelFormat::Bgra,
                data: vec![0x5Au8; 160 * 120 * 4],
                dirty_rects: Vec::new(),
                capture_us: unix_now_us(),
            }))
        }
    }

    #[tokio::test]
    async fn host_suspends_capture_when_idle_or_paused_and_resumes_with_cached_idr() {
        let active_transitions = Arc::new(Mutex::new(Vec::new()));
        let frames_emitted_while_paused = Arc::new(AtomicU64::new(0));
        let paused_flag = Arc::new(AtomicBool::new(false));
        let capturer = MockSuspendCapturer {
            active_transitions: Arc::clone(&active_transitions),
            frames_emitted_while_paused: Arc::clone(&frames_emitted_while_paused),
            paused_flag: Arc::clone(&paused_flag),
            static_after_first: true,
            emitted: 0,
        };
        let prepared = prepare_host_with_capturer(
            "127.0.0.1:0".parse().unwrap(),
            Box::new(capturer),
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            60,
            true,
        )
        .expect("prepare host");
        let addr = prepared.local_addr().unwrap();
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move {
            serve_sessions(prepared, stop_host).await.unwrap();
        });

        // 1. Before any viewer connects, Host must suspend capture (`false`).
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(active_transitions.lock().unwrap().as_slice(), &[false]);
        assert_eq!(frames_emitted_while_paused.load(Ordering::Relaxed), 0);

        // 2. Connect viewer -> must activate capture (`true`) and emit initial IDR.
        let (mut client, _) = QuicClient::connect(addr, &fp, &tok, "suspend-viewer")
            .await
            .unwrap();
        let pkt1 = tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame())
            .await
            .unwrap()
            .unwrap();
        assert!(pkt1.header.is_keyframe);
        assert_eq!(
            active_transitions.lock().unwrap().as_slice(),
            &[false, true]
        );

        // 3. Send SetStreaming { paused: true } -> must suspend capture (`false`), 0 frames captured.
        client
            .control_tx
            .send_control(&ControlMsg::SetStreaming { paused: true })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(140)).await;
        assert_eq!(
            active_transitions.lock().unwrap().as_slice(),
            &[false, true, false]
        );
        assert_eq!(frames_emitted_while_paused.load(Ordering::Relaxed), 0);

        // Drain any already in-flight frame, then send SetStreaming { paused: false } ->
        // even though capturer returns Ok(None) (static desktop), Host must emit cached IDR.
        while tokio::time::timeout(Duration::from_millis(30), client.video.recv_video_frame())
            .await
            .is_ok()
        {}
        let resume_started = Instant::now();
        client
            .control_tx
            .send_control(&ControlMsg::SetStreaming { paused: false })
            .await
            .unwrap();
        let resume_pkt =
            tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame())
                .await
                .unwrap()
                .unwrap();
        assert!(resume_pkt.header.is_keyframe);
        assert!(resume_pkt.header.seq > pkt1.header.seq);
        assert_eq!(
            resume_pkt.header.timestamps.capture_us,
            pkt1.header.timestamps.capture_us,
            "a cached keyframe must identify the original capture"
        );
        assert!(resume_started.elapsed() < Duration::from_millis(300));
        assert_eq!(
            active_transitions.lock().unwrap().as_slice(),
            &[false, true, false, true]
        );
        assert_eq!(frames_emitted_while_paused.load(Ordering::Relaxed), 0);

        // 4. Disconnect -> must return capture to suspended (`false`).
        client.close("done");
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            active_transitions.lock().unwrap().as_slice(),
            &[false, true, false, true, false]
        );

        stop.store(true, Ordering::Release);
        let _ = tokio::time::timeout(Duration::from_secs(3), host_task).await;
    }

    #[test]
    fn prop_cec4b85_monotonic_seq_and_reorder_buffer_500_seeds() {
        use crate::viewer::VideoReorderBuffer;
        use localdesk_core::EncodedPacket;
        use localdesk_proto::{ChromaFormat, FrameTimestamps, VideoCodec, VideoFrameHeader};

        let mut rng: u64 = 0xCEC4_B850_1234_5678;
        let mut next_u64 = || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let base_t = Instant::now();
        for _ in 0..500 {
            let mut last_emitted = None;
            let mut reorder = VideoReorderBuffer::new(Duration::from_millis(500));
            let mut prev_observed = 0u64;
            let steps = 20 + (next_u64() % 40) as usize;
            for step in 0..steps {
                // Inject resets (seq = 0/1), duplicate seqs, backward jumps, and forward skips.
                let raw_seq = match next_u64() % 5 {
                    0 => 0,
                    1 => prev_observed,
                    2 => prev_observed.saturating_sub(next_u64() % 10),
                    _ => prev_observed.saturating_add((next_u64() % 7) + 1),
                };
                let mut pkt = EncodedPacket {
                    header: VideoFrameHeader {
                        seq: raw_seq,
                        width: 64,
                        height: 64,
                        codec: VideoCodec::Hevc,
                        chroma: ChromaFormat::Yuv444,
                        is_keyframe: step == 0,
                        timestamps: FrameTimestamps {
                            capture_us: step as u64 * 16_666,
                            ..Default::default()
                        },
                        payload_len: 4,
                    },
                    payload: vec![b'a'; 4].into(),
                };
                let timestamps = pkt.header.timestamps;
                ensure_monotonic_frame_seq(&mut last_emitted, &mut pkt.header);
                assert_eq!(pkt.header.timestamps, timestamps);
                let emitted = pkt.header.seq;
                if step > 0 {
                    assert!(
                        emitted > prev_observed,
                        "emitted={emitted} must be strictly > prev={prev_observed} (raw={raw_seq})"
                    );
                }
                let sidx = step as u64;
                let out = reorder.push(pkt, sidx, sidx * 4, base_t + Duration::from_millis(sidx));
                assert_eq!(out.dropped, 0);
                assert_eq!(out.ready.len(), 1);
                assert_eq!(out.ready[0].header.seq, emitted);
                prev_observed = emitted;
            }

            let mut raw_buf = VideoReorderBuffer::new(Duration::from_millis(500));
            let mk = |seq: u64, key: bool| EncodedPacket {
                header: VideoFrameHeader {
                    seq,
                    width: 64,
                    height: 64,
                    codec: VideoCodec::Hevc,
                    chroma: ChromaFormat::Yuv444,
                    is_keyframe: key,
                    timestamps: FrameTimestamps::default(),
                    payload_len: 4,
                },
                payload: vec![b'a'; 4].into(),
            };
            assert_eq!(raw_buf.push(mk(0, true), 0, 0, base_t).ready.len(), 1);
            assert_eq!(raw_buf.push(mk(10, false), 1, 4, base_t).ready.len(), 1);
            let stale_dup = raw_buf.push(mk(10, false), 1, 4, base_t);
            assert!(stale_dup.ready.is_empty());
            assert_eq!(stale_dup.dropped, 1);
            let stale_old = raw_buf.push(mk(0, false), 0, 0, base_t);
            assert!(stale_old.ready.is_empty());
            assert_eq!(stale_old.dropped, 1);
        }
    }

    #[test]
    fn prop_frame_pace_anchor_and_redraw_pacer_500_seeds() {
        let mut rng: u64 = 0xDEAD_BEEF_9876_5432;
        let mut next_u64 = || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let base = Instant::now();
        for _ in 0..500 {
            let interval = Duration::from_micros(8_333 + (next_u64() % 33_333));
            let tick_start = base + Duration::from_millis(next_u64() % 50);
            let encode_start = tick_start + Duration::from_millis(next_u64() % 50);
            let now_us = 1_000_000 + (next_u64() % 10_000_000);
            // Include NTP/clock steps where capture_us > now_us and huge stalls > frame_interval.
            let capture_us = if next_u64() % 10 == 0 {
                now_us + (next_u64() % 500_000)
            } else {
                now_us.saturating_sub(next_u64() % 200_000)
            };
            let anchor = frame_pace_anchor(encode_start, tick_start, capture_us, now_us, interval);
            assert!(anchor <= encode_start);
            assert!(
                encode_start.duration_since(anchor) <= interval,
                "anchor cannot lag encode_start by more than frame_interval"
            );

            let mut pacer = ContinuousRedrawPacer::new(interval);
            assert!(pacer.sleep_duration(base, false, false).is_none());
            pacer.mark_encoded(encode_start);

            let d0 = pacer.sleep_duration(encode_start, false, false);
            assert_eq!(d0, Some(interval));
            assert!(pacer.sleep_duration(encode_start, true, false).is_none());
            assert!(pacer.sleep_duration(encode_start, false, true).is_none());

            let step_us = next_u64() % (interval.as_micros() as u64 * 2 + 10);
            let d_step = pacer.sleep_duration(
                encode_start + Duration::from_micros(step_us),
                false,
                false,
            );
            if Duration::from_micros(step_us) >= interval {
                assert!(d_step.is_none());
            } else {
                assert!(d_step.unwrap() <= interval);
            }
            pacer.reset();
            assert!(pacer.sleep_duration(encode_start, false, false).is_none());
        }
    }

    #[tokio::test]
    async fn host_pushes_edge_triggered_input_block_status_transitions() {
        struct ScriptedBlockInjector {
            status: Arc<Mutex<InputBlockStatus>>,
        }

        impl InputInjector for ScriptedBlockInjector {
            fn inject(&mut self, _event: &InputEvent) -> Result<()> {
                Ok(())
            }

            fn release_all(&mut self) -> Result<()> {
                Ok(())
            }

            fn poll_input_block_status(&mut self) -> InputBlockStatus {
                self.status.lock().unwrap().clone()
            }
        }

        let block_status = Arc::new(Mutex::new(InputBlockStatus::default()));
        let injector = Box::new(ScriptedBlockInjector {
            status: Arc::clone(&block_status),
        });
        let capturer = Box::new(SyntheticCapturer::new(128, 64));
        let prepared = prepare_host_with_capturer(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            capturer,
            EncoderPreference::X264,
            ChromaFormat::Yuv420,
            2000,
            30,
            true,
        )
        .expect("prepare host")
        .with_injector(Some(injector));

        let addr = prepared.local_addr().expect("addr");
        let fp = prepared.fingerprint().to_string();
        let tok = prepared.pairing_token().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

        let (mut viewer, _) = QuicClient::connect(addr, &fp, &tok, "viewer-block-test")
            .await
            .expect("viewer connect");
        let first = tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
            .await
            .expect("first ctrl timeout")
            .expect("first ctrl");
        assert!(matches!(first, ControlMsg::HostStatus { locked: false, .. }));

        // Ensure no spurious InputBlockStatus is emitted while unblocked.
        tokio::time::sleep(Duration::from_millis(260)).await;
        viewer
            .control_tx
            .send_control(&ControlMsg::Ping { client_us: 100 })
            .await
            .expect("ping 1");
        loop {
            let msg =
                tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
                    .await
                    .expect("ctrl timeout")
                    .expect("ctrl msg");
            if matches!(msg, ControlMsg::InputBlockStatus { .. }) {
                panic!("unexpected InputBlockStatus while unblocked: {msg:?}");
            }
            if matches!(msg, ControlMsg::Pong { client_us: 100, .. }) {
                break;
            }
        }

        *block_status.lock().unwrap() = InputBlockStatus {
            blocked: true,
            reason: "UIPI: v2rayN.exe (High IL) > Host (Medium IL)".to_string(),
        };
        let mut saw_blocked = None;
        for _ in 0..8 {
            let msg =
                tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
                    .await
                    .expect("blocked ctrl timeout")
                    .expect("blocked ctrl");
            if let ControlMsg::InputBlockStatus { blocked, reason } = msg {
                saw_blocked = Some((blocked, reason));
                break;
            }
        }
        assert_eq!(
            saw_blocked,
            Some((
                true,
                "UIPI: v2rayN.exe (High IL) > Host (Medium IL)".to_string()
            ))
        );

        // Stay true across ticks -> must NOT emit duplicate InputBlockStatus.
        tokio::time::sleep(Duration::from_millis(260)).await;
        viewer
            .control_tx
            .send_control(&ControlMsg::Ping { client_us: 101 })
            .await
            .expect("ping 2");
        loop {
            let msg =
                tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
                    .await
                    .expect("ctrl timeout 2")
                    .expect("ctrl msg 2");
            if matches!(msg, ControlMsg::InputBlockStatus { .. }) {
                panic!("duplicate InputBlockStatus while state unchanged: {msg:?}");
            }
            if matches!(msg, ControlMsg::Pong { client_us: 101, .. }) {
                break;
            }
        }

        *block_status.lock().unwrap() = InputBlockStatus::default();
        let mut saw_cleared = None;
        for _ in 0..8 {
            let msg =
                tokio::time::timeout(Duration::from_secs(2), viewer.control_rx.recv_control())
                    .await
                    .expect("cleared ctrl timeout")
                    .expect("cleared ctrl");
            if let ControlMsg::InputBlockStatus { blocked, reason } = msg {
                saw_cleared = Some((blocked, reason));
                break;
            }
        }
        assert_eq!(saw_cleared, Some((false, String::new())));

        drop(viewer);
        stop.store(true, Ordering::Release);
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    }

    // Feed cumulative session counters, not decisions, through the real publication gate.
    fn abr_trace(ticks: &[AbrSample]) -> Vec<(u32, u32)> {
        abr_trace_for_encoder(ticks, true)
    }

    fn abr_trace_for_encoder(ticks: &[AbrSample], space_drops: bool) -> Vec<(u32, u32)> {
        let published = Arc::new(AtomicU32::new(0));
        let mut stats = QuicStatsSnapshot::default();
        let mut host = HostAbrLoop::new(12_000, published.clone(), stats, space_drops);
        let counters = HostSessionCounters::default();
        let start = Instant::now();
        let mut targets = Vec::new();
        for (i, tick) in ticks.iter().enumerate() {
            stats.rtt_us = tick.rtt_us;
            stats.min_rtt_us = tick.min_rtt_us;
            stats.sent_packets += tick.sent_packets;
            stats.lost_packets += tick.lost_packets;
            stats.congestion_events += tick.congestion_events;
            stats.udp_tx_bytes += tick.sent_packets * 625;
            counters
                .frames_sent
                .fetch_add(tick.active_frames, Ordering::Relaxed);
            counters
                .queue_backpressure
                .fetch_add(tick.queue_backpressure, Ordering::Relaxed);
            counters
                .send_dropped
                .fetch_add(tick.send_dropped, Ordering::Relaxed);
            host.step_at(stats, &counters, start + ABR_TICK_INTERVAL * i as u32);
            targets.push((
                host.abr.current_bitrate_kbps(),
                published.load(Ordering::Acquire),
            ));
        }
        targets
    }

    fn clean_abr_tick() -> AbrSample {
        AbrSample {
            active_frames: 30,
            sent_packets: 1_000,
            rtt_us: 3_000,
            min_rtt_us: 3_000,
            ..Default::default()
        }
    }

    #[test]
    fn abr_deferred_recovery_can_escape_a_low_encoder_cap() {
        let published = Arc::new(AtomicU32::new(0));
        let mut stats = QuicStatsSnapshot::default();
        let mut host = HostAbrLoop::new(12_000, published.clone(), stats, true);
        let counters = HostSessionCounters::default();
        let start = Instant::now();
        for i in 0..=15 {
            // A 1 ms early tick misses the 3 s publication gate. A 1,500 kbps
            // encoder cannot produce 55% of the pending 5,000 kbps target.
            let early = if i == 14 { 1 } else { 0 };
            let now = start + Duration::from_millis(i * 500 - early);
            stats.udp_tx_bytes += if i <= 8 { 625_000 } else { 87_500 };
            if i <= 8 {
                stats.congestion_events += 2;
            }
            counters.frames_sent.fetch_add(24, Ordering::Relaxed);
            host.step_at(stats, &counters, now);
            if i == 14 {
                assert_eq!(host.abr.current_bitrate_kbps(), 5_000);
                assert_eq!(published.load(Ordering::Acquire), 1_500);
            }
        }
        assert_eq!(published.load(Ordering::Acquire), 5_000);
    }

    #[test]
    fn abr_app_limited_tick_blocks_deferred_recovery_at_cap() {
        let mut ticks = [clean_abr_tick(); 24];
        ticks[0].lost_packets = 10;
        // 625 bytes per packet over 500 ms gives 530 or 370 kbps.
        for (i, tick) in ticks[6..23].iter_mut().enumerate() {
            tick.sent_packets = if i % 2 == 0 { 53 } else { 37 };
        }
        let trace = abr_trace(&ticks);
        assert!(trace[5..23].iter().all(|&pair| pair == (12_000, 10_200)));
        assert_eq!(trace[23], (12_000, 12_000));
    }

    #[test]
    fn recent_rtt_expires_and_native_drops_are_immediate() {
        let mut window = RecentRtt::default();
        let now = Instant::now();
        assert_eq!(window.sample(now, 4_000), 0);
        assert!(!window.due(now + Duration::from_millis(5)));
        assert!(window.due(now + Duration::from_millis(10)));
        assert_eq!(window.sample(now + Duration::from_millis(20), 13_000), 9_000);
        assert_eq!(window.sample(now + Duration::from_secs(1), 13_000), 0);
        let severe = AbrSample { congestion_events: 2, ..clean_abr_tick() };
        let ticks = [severe; 2];
        assert_eq!(abr_trace_for_encoder(&ticks, false)[1], (5880, 5880));
        assert_eq!(abr_trace_for_encoder(&ticks, true)[1], (5880, 8400));
    }

    fn nvenc_drop_trace() -> Vec<(u32, u32)> {
        let mut ticks = [clean_abr_tick(); 7];
        for i in [0, 1, 6] {
            ticks[i].congestion_events = 2;
        }
        abr_trace(&ticks)
    }

    #[test]
    fn abr_nvenc_spaces_drops_and_rechecks_sustained_congestion_at_floor() {
        let trace = nvenc_drop_trace();
        assert_eq!(trace[0], (8_400, 8_400));
        assert!(trace[1..6].iter().all(|&pair| pair == (5_880, 8_400)));
        assert_eq!(trace[6], (4_116, 4_116));

        let severe = AbrSample { congestion_events: 2, ..clean_abr_tick() };
        let sustained = abr_trace(&[severe; 9]);
        assert_eq!(sustained[4], (2_017, 2_017));
        assert_eq!(sustained[5], (1_500, 2_017));
        assert_eq!(sustained[8], (1_500, 1_500));
        assert_eq!(abr_trace_for_encoder(&[severe; 2], false)[1], (5_880, 5_880));
    }

    #[test]
    #[ignore = "requires HEVC NVENC 4:4:4"]
    fn abr_nvenc_drop_trace_limits_reconfiguration_keyframes() -> Result<()> {
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 12_000,
            preference: EncoderPreference::HevcNvenc,
            chroma: ChromaFormat::Yuv444,
        })?;
        let mut source = localdesk_core::FineTextCapturer::new(1280, 720);
        let rates = std::iter::once(12_000).chain(nvenc_drop_trace().into_iter().map(|(_, rate)| rate));
        let mut extra_keys = 0;
        for rate in rates {
            enc.set_bitrate_kbps(rate);
            let frame = source.next_frame()?.expect("active fine-text source");
            let packet = enc.encode(&frame, false)?;
            let key = packet.header.is_keyframe;
            eprintln!("seq={} kbps={rate} key={key} bytes={}", frame.seq, packet.payload.len());
            if frame.seq != 0 && key {
                extra_keys += 1;
            }
        }
        assert!(extra_keys <= 2, "unexpected keyframe burst: {extra_keys}");
        Ok(())
    }

    #[test]
    fn abr_reconfig_rechecks_recovery_at_first_clean_tick_after_cooldown() {
        let mut ticks = [clean_abr_tick(); 11];
        ticks[0].lost_packets = 10;
        let trace = abr_trace(&ticks);
        assert_eq!(trace[0], (10_200, 10_200));
        assert_eq!(trace[5], (12_000, 10_200)); // 2.5 s: still cooling down
        assert_eq!(trace[6], (12_000, 12_000)); // 3.0 s: no new controller change
        assert_eq!(trace[10], (12_000, 12_000));

        ticks[1..=2].fill(AbrSample::default());
        let delayed = abr_trace(&ticks);
        assert_eq!(delayed[6], (10_200, 10_200));
        assert_eq!(delayed[7], (12_000, 12_000));
    }

    #[test]
    fn abr_reconfig_defers_on_idle_or_noise_and_discards_stale_recovery() {
        let clean = clean_abr_tick();
        let mut ticks = [clean; 8];
        ticks[0].lost_packets = 10;
        for blocked in [
            AbrSample::default(),
            AbrSample { lost_packets: 1, ..clean },
            AbrSample { rtt_us: 25_000, ..clean },
            AbrSample { queue_backpressure: 1, ..clean },
        ] {
            ticks[6] = blocked;
            let trace = abr_trace(&ticks);
            assert_eq!(trace[6], (12_000, 10_200), "{blocked:?}");
            assert_eq!(trace[7], (12_000, 12_000), "{blocked:?}");
        }

        ticks[6] = AbrSample { send_dropped: 1, ..clean };
        let congested = abr_trace(&ticks);
        assert_eq!(congested[6], (8_400, 8_400));
        assert_eq!(congested[7], (8_400, 8_400));
    }

    #[test]
    fn abr_reconfig_does_not_replay_a_suppressed_low_traffic_drop() {
        let clean = clean_abr_tick();
        let quiet_loss = AbrSample { sent_packets: 100, lost_packets: 1, ..clean };
        assert_eq!(abr_trace(&[quiet_loss, clean]), [(10_200, 12_000); 2]);
    }

    #[test]
    #[ignore = "requires HEVC NVENC 4:4:4; run with --nocapture for recovery metrics"]
    fn abr_nvenc_recovery_preserves_1440p_text() -> Result<()> {
        use localdesk_core::{evaluate_bgra_quality, FineTextCapturer, VideoDecoder};
        use localdesk_media::{raw_frame_to_bgra, FfmpegH264Decoder};

        let mut ticks = [clean_abr_tick(); 9];
        ticks[0].lost_packets = 10;
        let targets = abr_trace(&ticks);
        assert_eq!(targets[0].1, 10_200);
        assert_eq!(targets[5].1, 10_200);
        assert_eq!(targets[6].1, 12_000);

        let (width, height) = (2560, 1440);
        let mut encoder = FfmpegH264Encoder::new(EncoderConfig {
            width,
            height,
            fps: 60,
            bitrate_kbps: 12_000,
            preference: EncoderPreference::HevcNvenc,
            chroma: ChromaFormat::Yuv444,
        })?;
        let mut decoder = FfmpegH264Decoder::new_for_codec(encoder.codec())?;
        // Replay identical 30-frame windows at nominal 60 Hz. Byte counts are
        // encoded payload, not measured link throughput or wall-clock latency.
        let published = std::iter::once(12_000).chain(targets.iter().map(|&(_, rate)| rate));
        for (window, rate) in published.enumerate() {
            encoder.set_bitrate_kbps(rate);
            let mut source = FineTextCapturer::new(width, height);
            let mut bytes = 0;
            for offset in 0..30 {
                let mut frame = source.next_frame()?.expect("active fine-text source");
                frame.seq = (window * 30 + offset) as u64;
                let packet = encoder.encode(&frame, false)?;
                bytes += packet.payload.len();
                let decoded = decoder.decode(&packet)?;
                assert_eq!((decoded.seq, decoded.width, decoded.height), (frame.seq, width, height));
                if window == 7 && matches!(offset, 0 | 4 | 29) {
                    let bgra = raw_frame_to_bgra(&decoded)?;
                    let q = evaluate_bgra_quality(&frame.data, &bgra, width, height);
                    eprintln!(
                        "recovery seq={} key={} bytes={} {q:?}",
                        frame.seq, packet.header.is_keyframe, packet.payload.len()
                    );
                    assert!(q.ssim_luma >= 0.96 && q.psnr_rgb_db >= 32.0 && q.stroke_retention >= 0.90);
                }
                decoder.recycle_buffer(decoded.data);
            }
            eprintln!("window={window} target_kbps={rate} payload_bytes={bytes}");
        }
        Ok(())
    }

    #[test]
    fn abr_reconfig_gate_skips_redundant_and_oscillating_steps() {
        assert!(!should_apply_abr_reconfig(12_000, 12_000, 12_000, 5_000, 0, None));

        // Drop when stream already sits well below desired cap and backpressure=0: skip NVENC IDR churn.
        assert!(!should_apply_abr_reconfig(12_000, 8_400, 12_000, 5_000, 0, None));

        // Drop when measured bitrate approaches/exceeds desired cap, or queue backpressure hits >=4: apply.
        assert!(should_apply_abr_reconfig(12_000, 8_400, 12_000, 8_000, 0, None));
        assert!(should_apply_abr_reconfig(12_000, 10_200, 12_000, 5_000, 4, None));
        assert!(should_apply_abr_reconfig(
            12_000,
            8_400,
            12_000,
            7_500,
            0,
            Some(Duration::from_millis(500))
        ));

        // Recovery requires >=3000ms cooldown AND (>=1.45x jump OR reaching max_kbps).
        assert!(!should_apply_abr_reconfig(
            6_000,
            12_000,
            12_000,
            4_000,
            0,
            Some(Duration::from_millis(2999))
        ));
        assert!(!should_apply_abr_reconfig(
            6_000,
            7_500,
            12_000,
            4_000,
            0,
            Some(Duration::from_millis(4000))
        ));
        assert!(should_apply_abr_reconfig(
            6_000,
            8_700,
            12_000,
            4_000,
            0,
            Some(Duration::from_millis(3000))
        ));
        assert!(should_apply_abr_reconfig(
            8_400,
            12_000,
            12_000,
            5_000,
            0,
            Some(Duration::from_millis(3000))
        ));
    }
}
