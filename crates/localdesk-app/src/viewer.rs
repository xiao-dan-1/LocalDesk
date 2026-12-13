use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{
    push_recycled_frame_buffer, ClockOffsetEstimator, CursorBitmap, LatencyReport, LatencyStats,
    RawFrame, StageSummary, VideoDecoder,
};
use localdesk_media::FfmpegH264Decoder;
use localdesk_proto::keymap::{hid_to_evdev, is_gui_key, HID_KEY_RIGHT_CTRL};
use localdesk_proto::{
    unix_now_us, ChromaFormat, ClipboardGuard, ControlMsg, FrameTimestamps, InputEvent,
    InputStateTracker, MonitorInfoMsg, MouseButton, PixelFormat, VideoCodec, MAX_CURSOR_DIM,
    MAX_CURSOR_IMAGE_BYTES, UNLOCK_CLIENT_NAME,
};
use localdesk_transport::{
    default_config_dir, ClientSession, DisconnectKind, KnownHostEntry, KnownHosts, QuicClient,
    QuicStatsSnapshot, SessionHandle, CLOSE_CODE_NORMAL,
};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::{Keycode, Mod};
use sdl2::mouse::{MouseButton as SdlMouseButton, MouseUtil, MouseWheelDirection};
use sdl2::pixels::PixelFormatEnum;
use sdl2::rect::Rect;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::observability::{
    chroma_tag, emit_telemetry, format_utc_rfc3339_ms, log_dropped_events, unix_now_ms,
    BackpressureSummary, TelemetrySummary, TransportSummary, SESSION_STATS_CAPACITY,
    TELEMETRY_INTERVAL,
};

const MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(8);
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(400);
const RECONNECT_INITIAL_DELAY: Duration = Duration::from_millis(500);
const RECONNECT_MAX_DELAY: Duration = Duration::from_millis(5000);
const CONN_CONNECTED: u8 = 0;
const CONN_RECONNECTING: u8 = 1;

pub(crate) type ControlTxSlot = Arc<Mutex<Option<mpsc::UnboundedSender<ControlMsg>>>>;

#[derive(Clone, Debug)]
pub(crate) struct ReconnectPolicy {
    initial: Duration,
    max: Duration,
    current: Duration,
    attempt: u32,
}

impl ReconnectPolicy {
    pub(crate) fn new(initial: Duration, max: Duration) -> Self {
        let initial = initial.max(Duration::from_millis(10));
        let max = max.max(initial);
        Self {
            initial,
            max,
            current: initial,
            attempt: 0,
        }
    }

    pub(crate) fn next_delay(&mut self) -> (u32, Duration) {
        self.attempt = self.attempt.saturating_add(1);
        let delay = self.current.min(self.max);
        self.current = self.current.saturating_mul(2).min(self.max);
        (self.attempt, delay)
    }

    pub(crate) fn reset(&mut self) {
        self.attempt = 0;
        self.current = self.initial;
    }
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self::new(RECONNECT_INITIAL_DELAY, RECONNECT_MAX_DELAY)
    }
}

pub(crate) fn is_non_retryable_connect_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("invalid pairing token")
        || msg.contains("host rejected pairing")
        || msg.contains("certificate")
        || msg.contains("fingerprint")
        || msg.contains("unexpected handshake response")
        || msg.contains("missing --token")
        || msg.contains("unknown host")
}

#[derive(Clone)]
pub struct ViewerOptions {
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub token: Option<String>,
    pub tofu: bool,
    pub persist_known_host: bool,
    pub headless_frames: Option<usize>,
    pub encoder_label: String,
    pub enable_input: bool,
    pub auto_reconnect: bool,
}

impl std::fmt::Debug for ViewerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerOptions")
            .field("addr", &self.addr)
            .field("fingerprint", &self.fingerprint)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("tofu", &self.tofu)
            .field("persist_known_host", &self.persist_known_host)
            .field("headless_frames", &self.headless_frames)
            .field("encoder_label", &self.encoder_label)
            .field("enable_input", &self.enable_input)
            .field("auto_reconnect", &self.auto_reconnect)
            .finish()
    }
}

#[derive(Clone)]
struct ViewerTelemetryMeta {
    peer: String,
    width: u32,
    height: u32,
    chroma: ChromaFormat,
    encoder: String,
    decoder: Arc<Mutex<String>>,
}

struct ViewerTelemetryCounters {
    video_bytes: AtomicU64,
    frames_received: AtomicU64,
    idr_frames: AtomicU64,
    seq_gap_dropped: AtomicU64,
    decode_errors: AtomicU64,
    present_overwritten: AtomicU64,
    pli_requests: AtomicU64,
    ping_min_rtt_us: AtomicU64,
}

impl Default for ViewerTelemetryCounters {
    fn default() -> Self {
        Self {
            video_bytes: AtomicU64::new(0),
            frames_received: AtomicU64::new(0),
            idr_frames: AtomicU64::new(0),
            seq_gap_dropped: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            present_overwritten: AtomicU64::new(0),
            pli_requests: AtomicU64::new(0),
            ping_min_rtt_us: AtomicU64::new(u64::MAX),
        }
    }
}

#[derive(Default, Clone, Copy)]
struct ViewerCounterSnapshot {
    video_bytes: u64,
    frames_received: u64,
    idr_frames: u64,
    seq_gap_dropped: u64,
    decode_errors: u64,
    present_overwritten: u64,
    pli_requests: u64,
}

impl ViewerTelemetryCounters {
    fn snapshot(&self) -> ViewerCounterSnapshot {
        ViewerCounterSnapshot {
            video_bytes: self.video_bytes.load(Ordering::Relaxed),
            frames_received: self.frames_received.load(Ordering::Relaxed),
            idr_frames: self.idr_frames.load(Ordering::Relaxed),
            seq_gap_dropped: self.seq_gap_dropped.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            present_overwritten: self.present_overwritten.load(Ordering::Relaxed),
            pli_requests: self.pli_requests.load(Ordering::Relaxed),
        }
    }
}

struct ViewerTelemetryRecorder {
    session_id: u64,
    mode: &'static str,
    meta: ViewerTelemetryMeta,
    conn_handle: SessionHandle,
    counters: Arc<ViewerTelemetryCounters>,
    clock_offset_us: Arc<AtomicI64>,
    session_start: Instant,
    window_start: Instant,
    window_stats: LatencyStats,
    session_stats: LatencyStats,
    win_presented: u64,
    tot_presented: u64,
    prev_counters: ViewerCounterSnapshot,
    prev_quic: QuicStatsSnapshot,
    base_quic: QuicStatsSnapshot,
}

impl ViewerTelemetryRecorder {
    fn new(
        session_id: u64,
        mode: &'static str,
        meta: ViewerTelemetryMeta,
        conn_handle: SessionHandle,
        counters: Arc<ViewerTelemetryCounters>,
        clock_offset_us: Arc<AtomicI64>,
    ) -> Self {
        let initial_quic = conn_handle.stats();
        let now = Instant::now();
        Self {
            session_id,
            mode,
            meta,
            conn_handle,
            counters,
            clock_offset_us,
            session_start: now,
            window_start: now,
            window_stats: LatencyStats::new(600),
            session_stats: LatencyStats::new(SESSION_STATS_CAPACITY),
            win_presented: 0,
            tot_presented: 0,
            prev_counters: ViewerCounterSnapshot::default(),
            prev_quic: initial_quic,
            base_quic: initial_quic,
        }
    }

    fn record_presented(&mut self, ts: FrameTimestamps, offset_us: i64) {
        self.window_stats.push_timestamps_with_offset(ts, offset_us);
        self.session_stats.push_timestamps_with_offset(ts, offset_us);
        self.win_presented += 1;
        self.tot_presented += 1;
    }

    fn update_resolution(&mut self, width: u32, height: u32) {
        self.meta.width = width;
        self.meta.height = height;
    }

    fn maybe_emit_interval(&mut self) {
        if self.window_start.elapsed() < TELEMETRY_INTERVAL {
            return;
        }
        let window_ms = self.window_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur = self.counters.snapshot();
        let cur_quic = self.conn_handle.stats();
        let quic_delta = cur_quic.delta_since(&self.prev_quic);

        let d_bytes = cur.video_bytes.saturating_sub(self.prev_counters.video_bytes);
        let d_idr = cur.idr_frames.saturating_sub(self.prev_counters.idr_frames);
        let d_pli = cur.pli_requests.saturating_sub(self.prev_counters.pli_requests);
        let d_gap = cur
            .seq_gap_dropped
            .saturating_sub(self.prev_counters.seq_gap_dropped);
        let d_over = cur
            .present_overwritten
            .saturating_sub(self.prev_counters.present_overwritten);
        let d_dec_err = cur.decode_errors.saturating_sub(self.prev_counters.decode_errors);
        let d_rx = cur
            .frames_received
            .saturating_sub(self.prev_counters.frames_received);
        let frames = if self.win_presented > 0 {
            self.win_presented
        } else {
            d_rx
        };

        let rep = self.window_stats.report();
        let stats_samples = self.window_stats.len() as u64;
        let stats_truncated = self.win_presented > stats_samples;
        let summary = self.build_summary(
            "interval",
            elapsed_ms,
            window_ms,
            rep.as_ref(),
            frames,
            stats_samples,
            stats_truncated,
            BackpressureSummary {
                frames_dropped: d_gap.saturating_add(d_over),
                queue_overwrites: d_over,
                queue_backpressure: 0,
                seq_gap_dropped: d_gap,
                codec_errors: d_dec_err,
            },
            TransportSummary::from_quic(&quic_delta, d_bytes, window_ms, d_idr, d_pli),
        );
        emit_telemetry(&summary);

        self.window_stats.clear();
        self.window_start = Instant::now();
        self.win_presented = 0;
        self.prev_counters = cur;
        self.prev_quic = cur_quic;
    }

    fn emit_session_end(&self) {
        let elapsed_ms = self.session_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let cur = self.counters.snapshot();
        let cur_quic = self.conn_handle.stats();
        let quic_tot = cur_quic.delta_since(&self.base_quic);
        let frames = if self.tot_presented > 0 {
            self.tot_presented
        } else {
            cur.frames_received
        };

        let rep = self.session_stats.report();
        let stats_samples = self.session_stats.len() as u64;
        let stats_truncated = self.tot_presented > stats_samples;
        let summary = self.build_summary(
            "session_end",
            elapsed_ms,
            elapsed_ms,
            rep.as_ref(),
            frames,
            stats_samples,
            stats_truncated,
            BackpressureSummary {
                frames_dropped: cur.seq_gap_dropped.saturating_add(cur.present_overwritten),
                queue_overwrites: cur.present_overwritten,
                queue_backpressure: 0,
                seq_gap_dropped: cur.seq_gap_dropped,
                codec_errors: cur.decode_errors,
            },
            TransportSummary::from_quic(
                &quic_tot,
                cur.video_bytes,
                elapsed_ms,
                cur.idr_frames,
                cur.pli_requests,
            ),
        );
        emit_telemetry(&summary);
    }

    #[allow(clippy::too_many_arguments)]
    fn build_summary(
        &self,
        event: &'static str,
        elapsed_ms: u64,
        window_ms: u64,
        rep: Option<&localdesk_core::LatencyReport>,
        frames: u64,
        stats_samples: u64,
        stats_truncated: bool,
        backpressure: BackpressureSummary,
        transport: TransportSummary,
    ) -> TelemetrySummary {
        let encode_ms: StageSummary = rep.map(|r| r.encode).unwrap_or_default();
        let net_ms = rep.map(|r| r.net);
        let decode_ms = rep.map(|r| r.decode);
        let present_ms = rep.map(|r| r.present);
        let total_ms = rep.map(|r| r.total);
        let fps = rep.map(|r| r.fps).unwrap_or(0.0);
        let inter_frame_jitter_ms = rep.map(|r| r.jitter).unwrap_or_default();
        let ping_min_rtt_ms = match self.counters.ping_min_rtt_us.load(Ordering::Acquire) {
            u64::MAX => None,
            us => Some(us as f64 / 1000.0),
        };

        let decoder_name = self
            .meta
            .decoder
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "unknown".to_string());
        TelemetrySummary {
            schema_version: 1,
            ts_utc: format_utc_rfc3339_ms(unix_now_ms()),
            event,
            session_id: self.session_id,
            version: env!("CARGO_PKG_VERSION"),
            role: "viewer",
            mode: self.mode,
            peer: self.meta.peer.clone(),
            width: self.meta.width,
            height: self.meta.height,
            chroma: chroma_tag(self.meta.chroma),
            encoder: self.meta.encoder.clone(),
            decoder: Some(decoder_name),
            elapsed_ms,
            window_ms,
            encode_ms,
            net_ms,
            decode_ms,
            present_ms,
            total_ms,
            clock_offset_us: self.clock_offset_us.load(Ordering::Acquire),
            ping_min_rtt_ms,
            frames,
            stats_samples,
            stats_truncated,
            fps,
            inter_frame_jitter_ms,
            backpressure,
            transport,
            log_dropped_events: log_dropped_events(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct UnlockOptions {
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub token: Option<String>,
    pub tofu: bool,
    pub persist_known_host: bool,
}

async fn connect_client_session(
    addr: SocketAddr,
    fingerprint: Option<&str>,
    token_opt: Option<&str>,
    tofu: bool,
    persist_known_host: bool,
    client_name: &str,
) -> Result<(ClientSession, ControlMsg)> {
    let mut known_hosts = if persist_known_host {
        default_config_dir()
            .map(|dir| KnownHosts::load(dir.join("known_hosts")))
            .transpose()?
    } else {
        None
    };

    let saved_entry = known_hosts
        .as_ref()
        .and_then(|kh| kh.get(&addr))
        .cloned();

    if let Some(explicit_fp) = fingerprint {
        let normalized_fp = explicit_fp.replace(':', "").to_ascii_lowercase();
        if let Some(ref saved) = saved_entry {
            if saved.fingerprint != normalized_fp {
                let kh_path = known_hosts
                    .as_ref()
                    .map(|kh| kh.path().display().to_string())
                    .unwrap_or_else(|| "known_hosts".to_string());
                bail!(
                    "fingerprint mismatch for {} (saved {}, provided {}); remove stale entry from {} if the host identity intentionally changed",
                    addr,
                    saved.fingerprint,
                    normalized_fp,
                    kh_path
                );
            }
        }
        let token = token_opt
            .map(ToString::to_string)
            .or_else(|| saved_entry.as_ref().map(|e| e.token.clone()))
            .ok_or_else(|| anyhow!("missing --token for {}", addr))?;
        let res = QuicClient::connect(addr, &normalized_fp, &token, client_name)
            .await
            .context("connect to LocalDesk host")?;
        if let Some(ref mut kh) = known_hosts {
            kh.upsert(
                addr,
                KnownHostEntry {
                    fingerprint: normalized_fp,
                    token,
                },
            );
            kh.save()?;
        }
        Ok(res)
    } else if let Some(saved) = saved_entry {
        let token = token_opt
            .map(ToString::to_string)
            .unwrap_or_else(|| saved.token.clone());
        info!(%addr, fingerprint = %saved.fingerprint, "reusing pinned known_hosts identity");
        let res = QuicClient::connect(addr, &saved.fingerprint, &token, client_name)
            .await
            .context("connect to known LocalDesk host")?;
        if token_opt.is_some() && token != saved.token {
            if let Some(ref mut kh) = known_hosts {
                kh.upsert(
                    addr,
                    KnownHostEntry {
                        fingerprint: saved.fingerprint,
                        token,
                    },
                );
                kh.save()?;
            }
        }
        Ok(res)
    } else if tofu {
        let token = token_opt
            .map(ToString::to_string)
            .ok_or_else(|| anyhow!("--tofu requires --token <PAIRING_TOKEN> on first connect"))?;
        let (sess, welcome, pinned_fp) = QuicClient::connect_tofu(addr, &token, client_name)
            .await
            .context("TOFU connect to LocalDesk host")?;
        info!(%addr, fingerprint = %pinned_fp, "TOFU pinned new host certificate");
        if let Some(ref mut kh) = known_hosts {
            kh.upsert(
                addr,
                KnownHostEntry {
                    fingerprint: pinned_fp,
                    token,
                },
            );
            kh.save()?;
            info!(path = %kh.path().display(), "saved host to known_hosts");
        }
        Ok((sess, welcome))
    } else {
        bail!(
            "unknown host {}: pass --tofu --token <TOKEN> for first connect, or --fingerprint <SHA256> --token <TOKEN>",
            addr
        );
    }
}

pub async fn run_unlock(opts: UnlockOptions) -> Result<()> {
    let (mut session, welcome) = connect_client_session(
        opts.addr,
        opts.fingerprint.as_deref(),
        opts.token.as_deref(),
        opts.tofu,
        opts.persist_known_host,
        UNLOCK_CLIENT_NAME,
    )
    .await?;

    let host_name = match welcome {
        ControlMsg::Welcome { host_name, .. } => host_name,
        other => bail!("unexpected welcome message: {other:?}"),
    };

    let password = tokio::task::spawn_blocking(move || read_password_masked(&host_name))
        .await
        .context("join password prompt task")??;
    if password.is_empty() {
        session.close("empty password");
        bail!("unlock password must not be empty");
    }

    session
        .control_tx
        .send_control(&ControlMsg::UnlockRequest { password })
        .await
        .context("send unlock request")?;

    let outcome = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match session.control_rx.recv_control().await {
                Ok(ControlMsg::UnlockResult { ok, message }) => return Ok((ok, message)),
                Ok(_) => continue,
                Err(err) => return Err(err).context("wait for unlock response"),
            }
        }
    })
    .await;

    session.close("unlock complete");

    match outcome {
        Ok(Ok((true, message))) => {
            println!("Unlock succeeded: {message}");
            Ok(())
        }
        Ok(Ok((false, message))) => bail!("{message}"),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!("timed out waiting for unlock response from {}", opts.addr),
    }
}

fn read_password_masked(host_name: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};

    let mut line = String::new();
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        stdin
            .lock()
            .read_line(&mut line)
            .context("read unlock password from stdin")?;
        return Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string());
    }

    eprint!("Password for remote host '{host_name}': ");
    let _ = std::io::stderr().flush();

    #[cfg(unix)]
    struct EchoGuard;
    #[cfg(unix)]
    impl EchoGuard {
        fn disable() -> Result<Self> {
            let status = std::process::Command::new("stty")
                .arg("-echo")
                .status()
                .context("disable terminal echo via stty")?;
            if !status.success() {
                bail!("stty -echo failed with status {status}");
            }
            Ok(Self)
        }
    }
    #[cfg(unix)]
    impl Drop for EchoGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("stty").arg("echo").status();
        }
    }

    #[cfg(windows)]
    struct EchoGuard {
        handle: isize,
        orig_mode: u32,
    }
    #[cfg(windows)]
    impl EchoGuard {
        fn disable() -> Result<Self> {
            #[link(name = "kernel32")]
            extern "system" {
                fn GetStdHandle(n_std_handle: u32) -> isize;
                fn GetConsoleMode(h_console_handle: isize, lp_mode: *mut u32) -> i32;
                fn SetConsoleMode(h_console_handle: isize, dw_mode: u32) -> i32;
            }
            const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
            const INVALID_HANDLE_VALUE: isize = -1;
            const ENABLE_ECHO_INPUT: u32 = 0x0004;

            let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
            if handle == 0 || handle == INVALID_HANDLE_VALUE {
                bail!("failed to acquire Windows console stdin handle");
            }
            let mut orig_mode = 0u32;
            if unsafe { GetConsoleMode(handle, &mut orig_mode) } == 0 {
                bail!("GetConsoleMode failed on stdin");
            }
            if unsafe { SetConsoleMode(handle, orig_mode & !ENABLE_ECHO_INPUT) } == 0 {
                bail!("SetConsoleMode failed to mask console echo");
            }
            Ok(Self { handle, orig_mode })
        }
    }
    #[cfg(windows)]
    impl Drop for EchoGuard {
        fn drop(&mut self) {
            #[link(name = "kernel32")]
            extern "system" {
                fn SetConsoleMode(h_console_handle: isize, dw_mode: u32) -> i32;
            }
            unsafe {
                let _ = SetConsoleMode(self.handle, self.orig_mode);
            }
        }
    }

    #[cfg(any(unix, windows))]
    let _echo_guard = EchoGuard::disable()?;

    let read_res = stdin.lock().read_line(&mut line);
    eprintln!();
    read_res.context("read unlock password")?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
}

#[derive(Clone)]
struct ViewerDisplayMeta {
    host_name: String,
    encoder_label: String,
    monitors: Vec<MonitorInfoMsg>,
    active_monitor: u32,
}

#[derive(Clone)]
struct WelcomeInfo {
    host_name: String,
    stream_w: u32,
    stream_h: u32,
    host_codec: VideoCodec,
    raw_encoder_name: String,
    stream_chroma: ChromaFormat,
    encoder_label: String,
}

fn parse_welcome_info(welcome: ControlMsg, fallback_label: &str) -> Result<WelcomeInfo> {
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

struct ViewerUiShared {
    latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)>,
    recycle_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    ui_closed: Arc<AtomicBool>,
    host_locked: Arc<AtomicBool>,
    clock_offset_us: Arc<AtomicI64>,
    incoming_clip: Arc<Mutex<Option<String>>>,
    remote_cursor: Arc<Mutex<RemoteCursorState>>,
    ctrl_slot: ControlTxSlot,
    conn_state: Arc<AtomicU8>,
    reconnect_banner: Arc<Mutex<Option<String>>>,
    display_meta: Arc<Mutex<ViewerDisplayMeta>>,
    monitor_meta_dirty: Arc<AtomicBool>,
    recorder_slot: Arc<Mutex<Option<ViewerTelemetryRecorder>>>,
}

impl ViewerUiShared {
    fn new(host_name: String, encoder_label: String) -> Self {
        Self {
            latest: Arc::new((Mutex::new(None), Condvar::new())),
            recycle_pool: Arc::new(Mutex::new(Vec::with_capacity(2))),
            ui_closed: Arc::new(AtomicBool::new(false)),
            host_locked: Arc::new(AtomicBool::new(false)),
            clock_offset_us: Arc::new(AtomicI64::new(0)),
            incoming_clip: Arc::new(Mutex::new(None)),
            remote_cursor: Arc::new(Mutex::new(RemoteCursorState::default())),
            ctrl_slot: Arc::new(Mutex::new(None)),
            conn_state: Arc::new(AtomicU8::new(CONN_CONNECTED)),
            reconnect_banner: Arc::new(Mutex::new(None)),
            display_meta: Arc::new(Mutex::new(ViewerDisplayMeta {
                host_name,
                encoder_label,
                monitors: Vec::new(),
                active_monitor: 0,
            })),
            monitor_meta_dirty: Arc::new(AtomicBool::new(false)),
            recorder_slot: Arc::new(Mutex::new(None)),
        }
    }
}

struct SessionWorkers {
    conn_handle: SessionHandle,
    ctrl_out_tx: mpsc::UnboundedSender<ControlMsg>,
    telemetry_meta: ViewerTelemetryMeta,
    telemetry_counters: Arc<ViewerTelemetryCounters>,
    session_stop: Arc<AtomicBool>,
    ctrl_send_task: tokio::task::JoinHandle<()>,
    ctrl_recv_task: tokio::task::JoinHandle<()>,
    ping_task: tokio::task::JoinHandle<()>,
    decode_task: tokio::task::JoinHandle<()>,
}

impl SessionWorkers {
    fn abort_and_close(self, close_reason: &[u8]) {
        self.session_stop.store(true, Ordering::Release);
        self.conn_handle.close(CLOSE_CODE_NORMAL, close_reason);
        self.decode_task.abort();
        self.ping_task.abort();
        self.ctrl_send_task.abort();
        self.ctrl_recv_task.abort();
    }
}

fn spawn_session_workers(
    session: ClientSession,
    info: &WelcomeInfo,
    decoder: FfmpegH264Decoder,
    peer_addr: SocketAddr,
    shared: &ViewerUiShared,
    wake_ui_on_stop: bool,
) -> SessionWorkers {
    let mut decoder_name = decoder.name().to_string();
    let conn_handle = session.handle();
    let decoder_slot = Arc::new(Mutex::new(decoder_name.clone()));
    let telemetry_meta = ViewerTelemetryMeta {
        peer: peer_addr.to_string(),
        width: info.stream_w,
        height: info.stream_h,
        chroma: info.stream_chroma,
        encoder: info.raw_encoder_name.clone(),
        decoder: Arc::clone(&decoder_slot),
    };
    let telemetry_counters = Arc::new(ViewerTelemetryCounters::default());
    let session_stop = Arc::new(AtomicBool::new(false));

    let mut control_tx = session.control_tx;
    let mut control_rx = session.control_rx;
    let video_rx = session.video;

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMsg>();

    let stop_ctrl_tx = Arc::clone(&session_stop);
    let counters_ctrl_tx = Arc::clone(&telemetry_counters);
    let ctrl_send_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            if matches!(msg, ControlMsg::RequestKeyframe { .. }) {
                counters_ctrl_tx.pli_requests.fetch_add(1, Ordering::Relaxed);
            }
            if control_tx.send_control(&msg).await.is_err() {
                stop_ctrl_tx.store(true, Ordering::Release);
                break;
            }
        }
    });

    let stop_ctrl_rx = Arc::clone(&session_stop);
    let offset_ctrl_rx = Arc::clone(&shared.clock_offset_us);
    let clip_ctrl_rx = Arc::clone(&shared.incoming_clip);
    let counters_ctrl_rx = Arc::clone(&telemetry_counters);
    let locked_ctrl_rx = Arc::clone(&shared.host_locked);
    let latest_ctrl_rx = Arc::clone(&shared.latest);
    let cursor_ctrl_rx = Arc::clone(&shared.remote_cursor);
    let display_meta_ctrl_rx = Arc::clone(&shared.display_meta);
    let monitor_dirty_ctrl_rx = Arc::clone(&shared.monitor_meta_dirty);
    let ui_closed_ctrl_rx = Arc::clone(&shared.ui_closed);
    let ctrl_recv_task = tokio::spawn(async move {
        let mut estimator = ClockOffsetEstimator::new(16);
        loop {
            let msg = match control_rx.recv_control().await {
                Ok(msg) => msg,
                Err(err) => {
                    if !stop_ctrl_rx.load(Ordering::Acquire)
                        && !ui_closed_ctrl_rx.load(Ordering::Acquire)
                    {
                        warn!(error = %err, "viewer control channel closed; ending session");
                    } else {
                        debug!(error = %err, "viewer control channel closed");
                    }
                    break;
                }
            };
            match msg {
                ControlMsg::Pong { client_us, host_us } => {
                    let t3 = unix_now_us();
                    let (best_offset, best_rtt) = estimator.record_pong(client_us, host_us, t3);
                    offset_ctrl_rx.store(best_offset, Ordering::Release);
                    counters_ctrl_rx
                        .ping_min_rtt_us
                        .store(best_rtt, Ordering::Release);
                    debug!(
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
                        debug!(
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
                    if let Some(pos) = normalize_cursor_pos(x, y) {
                        let mut should_wake = false;
                        if let Ok(mut guard) = cursor_ctrl_rx.lock() {
                            guard.pos = Some(pos);
                            guard.visible = visible;
                            if guard.active {
                                guard.dirty = true;
                                should_wake = true;
                            }
                        }
                        if should_wake {
                            wake_viewer_latest(&latest_ctrl_rx, false);
                        }
                    }
                }
                ControlMsg::HostStatus { locked, can_unlock } => {
                    let prev = locked_ctrl_rx.swap(locked, Ordering::AcqRel);
                    if locked != prev {
                        if locked {
                            if can_unlock {
                                warn!(
                                    addr = %peer_addr,
                                    can_unlock,
                                    "remote host screen is locked; run: localdesk unlock --addr {peer_addr}"
                                );
                            } else {
                                warn!(
                                    addr = %peer_addr,
                                    can_unlock,
                                    "remote host capture unavailable (locked without GDM unlock, recovering, or awaiting local portal consent); check host logs or run 'localdesk doctor' on host"
                                );
                            }
                        } else {
                            info!("remote host screen unlocked/restored; resuming stream");
                        }
                        wake_viewer_latest(&latest_ctrl_rx, false);
                    }
                }
                ControlMsg::MonitorList {
                    monitors,
                    active_index,
                } => {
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
                    info!(count, active_index, "updated remote host monitor list");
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

    let latest_rx = Arc::clone(&shared.latest);
    let stop_rx = Arc::clone(&session_stop);
    let ui_closed_rx = Arc::clone(&shared.ui_closed);
    let ctrl_pli = ctrl_out_tx.clone();
    let counters_rx = Arc::clone(&telemetry_counters);
    let recycle_rx = Arc::clone(&shared.recycle_pool);
    let decode_task = tokio::spawn(async move {
        let mut decoder = decoder;
        let mut seq_tracker = VideoSeqTracker::default();

        loop {
            let pkt = match video_rx.recv_video_frame().await {
                Ok(p) => p,
                Err(err) => {
                    debug!(error = %err, "video receive loop ended");
                    break;
                }
            };

            match seq_tracker.observe(pkt.header.seq) {
                SeqObserve::Accept { gap_dropped } => {
                    if gap_dropped > 0 {
                        counters_rx
                            .seq_gap_dropped
                            .fetch_add(gap_dropped, Ordering::Relaxed);
                    }
                }
                SeqObserve::StaleOutOfOrder => {
                    counters_rx.seq_gap_dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            counters_rx
                .video_bytes
                .fetch_add(pkt.payload.len() as u64, Ordering::Relaxed);
            counters_rx.frames_received.fetch_add(1, Ordering::Relaxed);
            if pkt.header.is_keyframe {
                counters_rx.idr_frames.fetch_add(1, Ordering::Relaxed);
            }

            if pkt.header.codec != decoder.codec() {
                let from_codec = decoder.codec();
                match FfmpegH264Decoder::new_for_codec(pkt.header.codec) {
                    Ok(new_dec) => {
                        info!(
                            ?from_codec,
                            to_codec = ?pkt.header.codec,
                            active = new_dec.name(),
                            "rebuilt video decoder for packet codec change"
                        );
                        decoder = new_dec;
                        decoder_name = decoder.name().to_string();
                        if let Ok(mut slot) = decoder_slot.lock() {
                            *slot = decoder_name.clone();
                        }
                    }
                    Err(err) => {
                        warn!(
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

            match decoder.decode_with_timestamps(&pkt) {
                Ok((frame, ts)) => {
                    let cur_name = decoder.name();
                    if cur_name != decoder_name {
                        decoder_name = cur_name.to_string();
                        if let Ok(mut slot) = decoder_slot.lock() {
                            *slot = decoder_name.clone();
                        }
                    }
                    let (lock, cvar) = &*latest_rx;
                    let overwritten = if let Ok(mut guard) = lock.lock() {
                        let prev = guard.replace((frame, ts));
                        cvar.notify_one();
                        prev
                    } else {
                        None
                    };
                    if let Some((old_frame, _)) = overwritten {
                        counters_rx.present_overwritten.fetch_add(1, Ordering::Relaxed);
                        push_recycled_frame_buf(&recycle_rx, old_frame.data);
                    }
                }
                Err(err) => {
                    counters_rx.decode_errors.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        seq = pkt.header.seq,
                        error = %err,
                        "video decode failed; requesting keyframe"
                    );
                    let _ = ctrl_pli.send(ControlMsg::RequestKeyframe {
                        reason: "decoder error".to_string(),
                    });
                }
            }
        }

        stop_rx.store(true, Ordering::Release);
        if wake_ui_on_stop {
            ui_closed_rx.store(true, Ordering::Release);
        }
        wake_viewer_latest(&latest_rx, true);
    });

    SessionWorkers {
        conn_handle,
        ctrl_out_tx,
        telemetry_meta,
        telemetry_counters,
        session_stop,
        ctrl_send_task,
        ctrl_recv_task,
        ping_task,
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

async fn supervise_session_lifecycle(
    opts: ViewerOptions,
    initial_session: ClientSession,
    initial_info: WelcomeInfo,
    initial_decoder: FfmpegH264Decoder,
    shared: Arc<ViewerUiShared>,
    mut ui_closed_rx: tokio::sync::watch::Receiver<bool>,
    telemetry_mode: &'static str,
    policy: ReconnectPolicy,
    event_tx: Option<mpsc::UnboundedSender<SupervisorEvent>>,
) {
    let mut policy = policy;
    let mut session_id: u64 = 1;
    let mut cur_session = initial_session;
    let mut cur_info = initial_info;
    let mut cur_decoder = initial_decoder;

    'supervisor: loop {
        shared.host_locked.store(false, Ordering::Release);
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
        shared.conn_state.store(CONN_CONNECTED, Ordering::Release);
        wake_viewer_latest(&shared.latest, true);
        if let Some(ref tx) = event_tx {
            let _ = tx.send(SupervisorEvent::Connected(session_id));
        }

        tokio::select! {
            _ = &mut workers.decode_task => {}
            _ = &mut workers.ctrl_recv_task => {}
            _ = &mut workers.ctrl_send_task => {}
            res = ui_closed_rx.changed(), if !*ui_closed_rx.borrow() => {
                let _ = res;
            }
        }

        let kind = workers.conn_handle.disconnect_kind();
        workers.abort_and_close(b"viewer session ended");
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
                    warn!("viewer session evicted by another viewer takeover; not reconnecting");
                }
                DisconnectKind::AuthRejected | DisconnectKind::ProtocolError => {
                    warn!(?kind, "viewer session terminated without reconnect");
                }
                DisconnectKind::LocalClose => {
                    info!("viewer session closed locally");
                }
                DisconnectKind::Recoverable(reason) => {
                    info!(%reason, "viewer disconnected (--no-reconnect active)");
                }
            }
            shared.ui_closed.store(true, Ordering::Release);
            wake_viewer_latest(&shared.latest, true);
            if let Some(ref tx) = event_tx {
                let _ = tx.send(SupervisorEvent::Stopped(kind));
            }
            break;
        }

        warn!(?kind, "viewer connection lost; starting auto-reconnect");
        shared.conn_state.store(CONN_RECONNECTING, Ordering::Release);
        shared.host_locked.store(false, Ordering::Release);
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
                            warn!(error = %err, "unexpected handshake welcome on reconnect; stopping");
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
                            warn!(error = %err, "failed to create decoder after reconnect; retrying");
                            sess.close("decoder init failed");
                            continue;
                        }
                    };
                    info!(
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
                        warn!(error = %err, "non-retryable reconnect failure; stopping");
                        shared.ui_closed.store(true, Ordering::Release);
                        wake_viewer_latest(&shared.latest, true);
                        if let Some(ref tx) = event_tx {
                            let _ = tx.send(SupervisorEvent::Stopped(DisconnectKind::AuthRejected));
                        }
                        break 'supervisor;
                    }
                    warn!(attempt, error = %err, "reconnect attempt failed; backing off");
                }
            }
        }
    }
}

pub async fn run_viewer(opts: ViewerOptions) -> Result<()> {
    // Pre-initialize shared HW decode device (e.g. CUDA/D3D11VA) before handshake
    // so cold device startup never stalls early frames in the QUIC receive buffer.
    let _ = tokio::task::spawn_blocking(localdesk_media::prewarm_hw_decoder).await;

    let (session, welcome) = connect_client_session(
        opts.addr,
        opts.fingerprint.as_deref(),
        opts.token.as_deref(),
        opts.tofu,
        opts.persist_known_host,
        "localdesk-viewer",
    )
    .await?;

    let info = parse_welcome_info(welcome, &opts.encoder_label)?;
    let decoder = FfmpegH264Decoder::new_for_codec(info.host_codec)
        .with_context(|| format!("create {:?} decoder", info.host_codec))?;
    info!(
        host_name = %info.host_name,
        stream_w = info.stream_w,
        stream_h = info.stream_h,
        ?info.host_codec,
        encoder_label = %info.encoder_label,
        decoder = %decoder.name(),
        "connected to host"
    );

    let shared = Arc::new(ViewerUiShared::new(
        info.host_name.clone(),
        info.encoder_label.clone(),
    ));

    if let Some(target_frames) = opts.headless_frames {
        let workers =
            spawn_session_workers(session, &info, decoder, opts.addr, &shared, true);
        let ui_result = run_headless_loop(
            target_frames,
            info.host_name.clone(),
            info.stream_w,
            info.stream_h,
            info.encoder_label.clone(),
            Arc::clone(&shared.latest),
            Arc::clone(&shared.recycle_pool),
            Arc::clone(&shared.ui_closed),
            Arc::clone(&shared.clock_offset_us),
            workers.conn_handle.clone(),
            workers.telemetry_meta.clone(),
            Arc::clone(&workers.telemetry_counters),
        )
        .await;
        workers.abort_and_close(b"viewer closed");
        return ui_result;
    }

    let (ui_closed_tx, ui_closed_rx) = tokio::sync::watch::channel(false);
    let enable_input = opts.enable_input;
    let init_w = info.stream_w;
    let init_h = info.stream_h;
    let shared_sdl = Arc::clone(&shared);
    let mut sdl_handle = tokio::task::spawn_blocking(move || {
        let res = run_sdl_loop(init_w, init_h, enable_input, &shared_sdl);
        shared_sdl.ui_closed.store(true, Ordering::Release);
        let _ = ui_closed_tx.send(true);
        res
    });

    let mut sup_handle = tokio::spawn(supervise_session_lifecycle(
        opts,
        session,
        info,
        decoder,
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

fn wake_viewer_latest(
    latest: &(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar),
    all: bool,
) {
    let _guard = latest.0.lock();
    if all {
        latest.1.notify_all();
    } else {
        latest.1.notify_one();
    }
}

fn normalize_cursor_pos(x: f32, y: f32) -> Option<(f32, f32)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeqObserve {
    Accept { gap_dropped: u64 },
    StaleOutOfOrder,
}

#[derive(Default, Debug)]
pub(crate) struct VideoSeqTracker {
    max_seq: Option<u64>,
}

impl VideoSeqTracker {
    pub(crate) fn observe(&mut self, seq: u64) -> SeqObserve {
        let Some(prev) = self.max_seq else {
            self.max_seq = Some(seq);
            return SeqObserve::Accept { gap_dropped: 0 };
        };
        if seq <= prev {
            return SeqObserve::StaleOutOfOrder;
        }
        let gap_dropped = seq.saturating_sub(prev).saturating_sub(1);
        self.max_seq = Some(seq);
        SeqObserve::Accept { gap_dropped }
    }
}

fn push_recycled_frame_buf(pool: &Mutex<Vec<Vec<u8>>>, buf: Vec<u8>) {
    if buf.capacity() == 0 {
        return;
    }
    if let Ok(mut guard) = pool.lock() {
        push_recycled_frame_buffer(&mut guard, buf, 2);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_headless_loop(
    target_frames: usize,
    host_name: String,
    mut stream_w: u32,
    mut stream_h: u32,
    encoder_label: String,
    latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)>,
    recycle_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    closed: Arc<AtomicBool>,
    clock_offset_us: Arc<AtomicI64>,
    conn_handle: SessionHandle,
    meta: ViewerTelemetryMeta,
    counters: Arc<ViewerTelemetryCounters>,
) -> Result<()> {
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
                let popped = {
                    let (lock, cvar) = &*latest;
                    let mut guard = lock
                        .lock()
                        .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
                    if guard.is_none() && !closed.load(Ordering::Acquire) {
                        let (next_guard, _) = cvar
                            .wait_timeout(guard, Duration::from_millis(50))
                            .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
                        guard = next_guard;
                    }
                    guard.take()
                };
                if let Some((frame, mut ts)) = popped {
                    if frame.width != stream_w || frame.height != stream_h {
                        info!(
                            old_w = stream_w,
                            old_h = stream_h,
                            new_w = frame.width,
                            new_h = frame.height,
                            "headless viewer stream resolution changed"
                        );
                        stream_w = frame.width;
                        stream_h = frame.height;
                        recorder.update_resolution(stream_w, stream_h);
                    }
                    ts.present_us = unix_now_us();
                    push_recycled_frame_buf(&recycle_pool, frame.data);
                    let offset = clock_offset_us.load(Ordering::Acquire);
                    stats.push_timestamps_with_offset(ts, offset);
                    recorder.record_presented(ts, offset);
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

#[allow(clippy::too_many_arguments)]
fn run_sdl_loop(
    initial_w: u32,
    initial_h: u32,
    enable_input: bool,
    shared: &ViewerUiShared,
) -> Result<()> {
    run_sdl_inner(initial_w, initial_h, enable_input, shared)
}

#[derive(Default)]
struct RemoteCursorState {
    active: bool,
    visible: bool,
    pos: Option<(f32, f32)>,
    shape: Option<Arc<CursorBitmap>>,
    shape_version: u64,
    dirty: bool,
}

#[derive(Clone)]
struct CursorSnapshot {
    active: bool,
    visible: bool,
    pos: Option<(f32, f32)>,
    shape: Option<Arc<CursorBitmap>>,
    shape_version: u64,
}

#[derive(Default, Debug)]
pub(crate) struct ViewerRedrawState {
    needs_redraw: bool,
}

impl ViewerRedrawState {
    pub(crate) fn request_redraw(&mut self) {
        self.needs_redraw = true;
    }

    pub(crate) fn should_wait_for_frame(&self, has_pending_frame: bool) -> bool {
        !has_pending_frame && !self.needs_redraw
    }

    pub(crate) fn on_frame_presented(&mut self) {
        self.needs_redraw = false;
    }

    pub(crate) fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.needs_redraw)
    }
}

pub(crate) fn viewer_sdl_hints() -> &'static [(&'static str, &'static str)] {
    &[
        ("SDL_RENDER_SCALE_QUALITY", "2"),
        ("SDL_IME_SHOW_UI", "0"),
        ("SDL_ALLOW_ALT_TAB_WHILE_GRABBED", "0"),
        ("SDL_GRAB_KEYBOARD", "1"),
        #[cfg(target_os = "windows")]
        ("SDL_RENDER_DRIVER", "direct3d11"),
    ]
}

pub(crate) fn should_stop_text_input(enable_input: bool) -> bool {
    enable_input
}

#[allow(clippy::too_many_arguments)]
fn refresh_viewer_title(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    display_meta: &Mutex<ViewerDisplayMeta>,
    stream_w: u32,
    stream_h: u32,
    one_to_one: bool,
    enable_input: bool,
    grabbed: bool,
    host_locked: bool,
    reconnect_banner: Option<&str>,
    stats: &LatencyStats,
    last_hud: &mut Instant,
) {
    let report = stats.report();
    let (host_name, encoder_label, monitor_badge) = display_meta
        .lock()
        .map(|g| {
            (
                g.host_name.clone(),
                g.encoder_label.clone(),
                format_monitor_badge(&g.monitors, g.active_monitor),
            )
        })
        .unwrap_or_else(|_| ("host".to_string(), "video".to_string(), None));
    let title = format_viewer_title_full(
        &host_name,
        stream_w,
        stream_h,
        &encoder_label,
        one_to_one,
        enable_input,
        grabbed,
        host_locked,
        reconnect_banner,
        monitor_badge.as_deref(),
        report.as_ref(),
    );
    let _ = canvas.window_mut().set_title(&title);
    *last_hud = Instant::now();
}

impl RemoteCursorState {
    fn snapshot_and_clear_dirty(&mut self) -> (CursorSnapshot, bool) {
        let was_dirty = self.dirty;
        self.dirty = false;
        let snap = CursorSnapshot {
            active: self.active,
            visible: self.visible,
            pos: self.pos,
            shape: self.shape.clone(),
            shape_version: self.shape_version,
        };
        (snap, was_dirty)
    }
}

pub(crate) fn should_hide_local_cursor(
    enable_input: bool,
    mouse_in_viewport: bool,
    window_focused: bool,
    host_locked: bool,
    remote_cursor_active: bool,
) -> bool {
    enable_input && mouse_in_viewport && window_focused && !host_locked && remote_cursor_active
}

struct LocalCursorGuard<'a>(&'a MouseUtil);

impl Drop for LocalCursorGuard<'_> {
    fn drop(&mut self) {
        self.0.show_cursor(true);
    }
}

struct ViewCursorOverlay<'tex, 'r> {
    tex: &'r sdl2::render::Texture<'tex>,
    shape_w: u32,
    shape_h: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    norm_x: f32,
    norm_y: f32,
}

struct CachedOverlayCursor<'a> {
    shape_version: u64,
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    texture: sdl2::render::Texture<'a>,
}

#[allow(clippy::too_many_arguments)]
fn run_sdl_inner(
    initial_w: u32,
    initial_h: u32,
    enable_input: bool,
    shared: &ViewerUiShared,
) -> Result<()> {
    let latest = &shared.latest;
    let recycle_pool = &shared.recycle_pool;
    let closed = &shared.ui_closed;
    let host_locked = &shared.host_locked;
    let ctrl_tx = &shared.ctrl_slot;
    let clock_offset_us = &shared.clock_offset_us;
    let incoming_clip = &shared.incoming_clip;
    let remote_cursor = &shared.remote_cursor;

    let sdl = sdl2::init().map_err(|e| anyhow!("sdl2::init: {e}"))?;
    for &(key, val) in viewer_sdl_hints() {
        let _ = sdl2::hint::set(key, val);
    }
    let video = sdl.video().map_err(|e| anyhow!("sdl2 video: {e}"))?;
    if should_stop_text_input(enable_input) {
        video.text_input().stop();
    }

    let mut stream_w = initial_w.max(16);
    let mut stream_h = initial_h.max(16);
    let mut last_host_locked = host_locked.load(Ordering::Acquire);
    let (win_w, win_h) = fit_window_size(initial_w, initial_h, 1280, 720);
    let (init_host_name, init_encoder_label) = shared
        .display_meta
        .lock()
        .map(|g| (g.host_name.clone(), g.encoder_label.clone()))
        .unwrap_or_else(|_| ("host".to_string(), "video".to_string()));
    let initial_title = format_viewer_title(
        &init_host_name,
        stream_w,
        stream_h,
        &init_encoder_label,
        false,
        enable_input,
        false,
        last_host_locked,
        None,
    );
    let window = video
        .window(&initial_title, win_w, win_h)
        .position_centered()
        .resizable()
        .allow_highdpi()
        .build()
        .context("create SDL2 window")?;

    let mut key_grab = ViewerKeyGrab::new(&window, Arc::clone(latest));
    let mut hook_events: Vec<(u32, bool)> = Vec::with_capacity(32);

    let mut canvas = window
        .into_canvas()
        .accelerated()
        .build()
        .context("create SDL2 accelerated canvas")?;
    let texture_creator = canvas.texture_creator();

    let mut tex_w = stream_w;
    let mut tex_h = stream_h;
    let mut tex_format = PixelFormat::I420;
    let mut texture = texture_creator
        .create_texture_streaming(PixelFormatEnum::IYUV, tex_w, tex_h)
        .context("create SDL2 IYUV streaming texture")?;
    let mut last_frame: Option<RawFrame> = None;
    let mut redraw_state = ViewerRedrawState::default();

    let mut event_pump = sdl.event_pump().map_err(|e| anyhow!("sdl2 event_pump: {e}"))?;
    let mut stats = LatencyStats::new(120);
    let mut last_hud = Instant::now();
    let mut one_to_one = false;
    let mut grabbed = false;
    let mut last_rctrl_tap: Option<Instant> = None;
    let mut tracker = InputStateTracker::new();
    let mut coalescer = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
    let mut clip_guard = ClipboardGuard::new();
    let mut last_local_clip: Option<String> = video.clipboard().clipboard_text().ok();
    let mut last_clip_poll = Instant::now();
    let mut window_focused = true;
    let mut mouse_in_viewport = true;
    let mouse_util = sdl.mouse();
    let _local_cursor_guard = LocalCursorGuard(&mouse_util);
    let mut local_cursor_hidden = false;
    let mut overlay_cursor: Option<CachedOverlayCursor<'_>> = None;
    let mut last_conn_state = shared.conn_state.load(Ordering::Acquire);
    let mut last_banner: Option<String> = None;

    'main: loop {
        if closed.load(Ordering::Acquire) {
            break;
        }

        let cur_conn_state = shared.conn_state.load(Ordering::Acquire);
        let cur_banner = shared
            .reconnect_banner
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let banner_changed = cur_banner != last_banner || cur_conn_state != last_conn_state;
        if cur_conn_state == CONN_RECONNECTING && last_conn_state != CONN_RECONNECTING {
            last_rctrl_tap = None;
            if grabbed {
                grabbed = false;
                key_grab.set_grabbed(canvas.window_mut(), false);
            }
            if local_cursor_hidden {
                mouse_util.show_cursor(true);
                local_cursor_hidden = false;
            }
            let _ = tracker.release_all();
            let _ = coalescer.flush_pending(Instant::now());
            stats.clear();
        } else if cur_conn_state == CONN_CONNECTED && last_conn_state == CONN_RECONNECTING {
            let _ = tracker.release_all();
            stats.clear();
        }
        last_conn_state = cur_conn_state;
        last_banner = cur_banner.clone();

        if banner_changed {
            refresh_viewer_title(
                &mut canvas,
                &shared.display_meta,
                stream_w,
                stream_h,
                one_to_one,
                enable_input,
                grabbed,
                last_host_locked,
                cur_banner.as_deref(),
                &stats,
                &mut last_hud,
            );
        }

        let is_connected = cur_conn_state == CONN_CONNECTED;

        for event in event_pump.poll_iter() {
            let now = Instant::now();
            let (cur_win_w, cur_win_h) = canvas.window().size();
            let vp_win = compute_viewport_rect(cur_win_w, cur_win_h, stream_w, stream_h);

            match event {
                Event::Quit { .. } => break 'main,
                Event::Window { win_event, .. } => match win_event {
                    WindowEvent::FocusGained => {
                        window_focused = true;
                        if should_stop_text_input(enable_input) {
                            video.text_input().stop();
                        }
                        if enable_input && is_connected {
                            sync_local_clipboard_to_host(
                                &video,
                                ctrl_tx,
                                &mut clip_guard,
                                &mut last_local_clip,
                            );
                        }
                    }
                    WindowEvent::Resized(..)
                    | WindowEvent::SizeChanged(..)
                    | WindowEvent::Exposed => {
                        redraw_state.request_redraw();
                    }
                    WindowEvent::Leave => {
                        mouse_in_viewport = false;
                    }
                    WindowEvent::FocusLost | WindowEvent::Minimized | WindowEvent::Hidden => {
                        window_focused = false;
                        mouse_in_viewport = false;
                        last_rctrl_tap = None;
                        if grabbed {
                            grabbed = false;
                            key_grab.set_grabbed(canvas.window_mut(), false);
                            info!("viewer keyboard grab released on focus loss");
                            refresh_viewer_title(
                                &mut canvas,
                                &shared.display_meta,
                                stream_w,
                                stream_h,
                                one_to_one,
                                enable_input,
                                grabbed,
                                last_host_locked,
                                cur_banner.as_deref(),
                                &stats,
                                &mut last_hud,
                            );
                        }
                        if enable_input {
                            emit_release_all(ctrl_tx, &mut tracker);
                        }
                    }
                    _ => {}
                },
                Event::KeyDown {
                    keycode,
                    scancode,
                    keymod,
                    repeat,
                    ..
                } => {
                    if !is_connected {
                        if matches!(keycode, Some(Keycode::Escape)) {
                            break 'main;
                        }
                        continue;
                    }
                    if !enable_input {
                        match keycode {
                            Some(Keycode::Escape) => break 'main,
                            Some(Keycode::K) if !repeat => {
                                send_control_msg(
                                    ctrl_tx,
                                    ControlMsg::RequestKeyframe {
                                        reason: "user key K".to_string(),
                                    },
                                );
                            }
                            Some(Keycode::Num1) if !repeat => {
                                toggle_one_to_one(&mut canvas, &mut one_to_one, stream_w, stream_h);
                                redraw_state.request_redraw();
                            }
                            Some(Keycode::M) if !repeat => {
                                if let Some(target_idx) =
                                    next_monitor_from_meta(&shared.display_meta)
                                {
                                    send_control_msg(
                                        ctrl_tx,
                                        ControlMsg::SwitchMonitor { index: target_idx },
                                    );
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if !grabbed
                        && !repeat
                        && keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
                        && keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD)
                    {
                        match keycode {
                            Some(Keycode::K) => {
                                emit_release_all(ctrl_tx, &mut tracker);
                                send_control_msg(
                                    ctrl_tx,
                                    ControlMsg::RequestKeyframe {
                                        reason: "user Ctrl+Shift+K".to_string(),
                                    },
                                );
                                continue;
                            }
                            Some(Keycode::Num1) => {
                                emit_release_all(ctrl_tx, &mut tracker);
                                toggle_one_to_one(&mut canvas, &mut one_to_one, stream_w, stream_h);
                                redraw_state.request_redraw();
                                continue;
                            }
                            Some(Keycode::M) => {
                                emit_release_all(ctrl_tx, &mut tracker);
                                if let Some(target_idx) =
                                    next_monitor_from_meta(&shared.display_meta)
                                {
                                    send_control_msg(
                                        ctrl_tx,
                                        ControlMsg::SwitchMonitor { index: target_idx },
                                    );
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }

                    let Some(sc) = scancode else { continue };
                    let hid = sc as i32 as u32;
                    if !repeat {
                        if hid == HID_KEY_RIGHT_CTRL {
                            if last_rctrl_tap.is_some_and(|t| t.elapsed() <= DOUBLE_TAP_WINDOW) {
                                last_rctrl_tap = None;
                                grabbed = !grabbed;
                                key_grab.set_grabbed(canvas.window_mut(), grabbed);
                                emit_release_all(ctrl_tx, &mut tracker);
                                info!(grabbed, "viewer keyboard grab state changed");
                                refresh_viewer_title(
                                    &mut canvas,
                                    &shared.display_meta,
                                    stream_w,
                                    stream_h,
                                    one_to_one,
                                    enable_input,
                                    grabbed,
                                    last_host_locked,
                                    cur_banner.as_deref(),
                                    &stats,
                                    &mut last_hud,
                                );
                                continue;
                            }
                            last_rctrl_tap = Some(now);
                        } else {
                            last_rctrl_tap = None;
                        }

                        if should_forward_sdl_key(grabbed, key_grab.is_hook_active(), hid)
                            && hid_to_evdev(hid).is_some()
                        {
                            emit_input(
                                ctrl_tx,
                                &mut tracker,
                                InputEvent::Key {
                                    scancode: hid,
                                    pressed: true,
                                },
                            );
                        }
                    }
                }
                Event::KeyUp { scancode, .. } => {
                    if !enable_input || !is_connected {
                        continue;
                    }
                    let Some(sc) = scancode else { continue };
                    let hid = sc as i32 as u32;
                    if should_forward_sdl_key(grabbed, key_grab.is_hook_active(), hid)
                        && hid_to_evdev(hid).is_some()
                    {
                        emit_input(
                            ctrl_tx,
                            &mut tracker,
                            InputEvent::Key {
                                scancode: hid,
                                pressed: false,
                            },
                        );
                    }
                }
                Event::MouseMotion { x, y, .. } if enable_input && is_connected => {
                    if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                        mouse_in_viewport = true;
                        if let Some(ev) = coalescer.push_move(nx, ny, now) {
                            emit_input(ctrl_tx, &mut tracker, ev);
                        }
                    } else {
                        mouse_in_viewport = false;
                    }
                }
                Event::MouseButtonDown {
                    mouse_btn, x, y, ..
                } if enable_input && is_connected => {
                    if let Some(btn) = sdl_mouse_button(mouse_btn) {
                        if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                            mouse_in_viewport = true;
                            let _ = coalescer.flush_pending(now);
                            emit_input(
                                ctrl_tx,
                                &mut tracker,
                                InputEvent::MouseMoveAbs { x: nx, y: ny },
                            );
                            emit_input(
                                ctrl_tx,
                                &mut tracker,
                                InputEvent::MouseButton {
                                    button: btn,
                                    pressed: true,
                                },
                            );
                        }
                    }
                }
                Event::MouseButtonUp {
                    mouse_btn, x, y, ..
                } if enable_input && is_connected => {
                    if let Some(btn) = sdl_mouse_button(mouse_btn) {
                        if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                            let _ = coalescer.flush_pending(now);
                            emit_input(
                                ctrl_tx,
                                &mut tracker,
                                InputEvent::MouseMoveAbs { x: nx, y: ny },
                            );
                        }
                        emit_input(
                            ctrl_tx,
                            &mut tracker,
                            InputEvent::MouseButton {
                                button: btn,
                                pressed: false,
                            },
                        );
                    }
                }
                Event::MouseWheel {
                    x, y, direction, ..
                } if enable_input && is_connected => {
                    if let Some(ev) = coalescer.flush_pending(now) {
                        emit_input(ctrl_tx, &mut tracker, ev);
                    }
                    let (dx, dy) = match direction {
                        MouseWheelDirection::Flipped => (-x, -y),
                        _ => (x, y),
                    };
                    if dx != 0 || dy != 0 {
                        emit_input(ctrl_tx, &mut tracker, InputEvent::MouseWheel { dx, dy });
                    }
                }
                Event::ClipboardUpdate { .. } if enable_input && is_connected => {
                    sync_local_clipboard_to_host(
                        &video,
                        ctrl_tx,
                        &mut clip_guard,
                        &mut last_local_clip,
                    );
                }
                _ => {}
            }
        }

        if enable_input && is_connected {
            hook_events.clear();
            let release_needed = key_grab.drain_events(&mut hook_events);
            if grabbed && window_focused && !release_needed {
                for &(hid, pressed) in &hook_events {
                    if hid_to_evdev(hid).is_some() {
                        emit_input(
                            ctrl_tx,
                            &mut tracker,
                            InputEvent::Key {
                                scancode: hid,
                                pressed,
                            },
                        );
                    }
                }
            }
            if release_needed {
                window_focused = false;
                last_rctrl_tap = None;
                if grabbed {
                    grabbed = false;
                    key_grab.set_grabbed(canvas.window_mut(), false);
                    info!("viewer keyboard grab released on foreground change");
                    refresh_viewer_title(
                        &mut canvas,
                        &shared.display_meta,
                        stream_w,
                        stream_h,
                        one_to_one,
                        enable_input,
                        grabbed,
                        last_host_locked,
                        cur_banner.as_deref(),
                        &stats,
                        &mut last_hud,
                    );
                }
                emit_release_all(ctrl_tx, &mut tracker);
            }

            if let Some(ev) = coalescer.poll_due(Instant::now()) {
                emit_input(ctrl_tx, &mut tracker, ev);
            }
            if let Some(remote_text) = incoming_clip.lock().ok().and_then(|mut g| g.take()) {
                if let Some(clean_text) = clip_guard.accept_remote(&remote_text) {
                    if video.clipboard().set_clipboard_text(&clean_text).is_ok() {
                        last_local_clip = Some(clean_text);
                    }
                }
            }
            if window_focused && last_clip_poll.elapsed() >= Duration::from_millis(250) {
                sync_local_clipboard_to_host(
                    &video,
                    ctrl_tx,
                    &mut clip_guard,
                    &mut last_local_clip,
                );
                last_clip_poll = Instant::now();
            }
        }

        let (cursor_snap, cursor_dirty) = remote_cursor
            .lock()
            .map(|mut g| g.snapshot_and_clear_dirty())
            .unwrap_or_else(|_| {
                (
                    CursorSnapshot {
                        active: false,
                        visible: true,
                        pos: None,
                        shape: None,
                        shape_version: 0,
                    },
                    false,
                )
            });
        let cur_host_locked_for_cursor = host_locked.load(Ordering::Acquire);
        let hide_local = should_hide_local_cursor(
            enable_input && is_connected,
            mouse_in_viewport,
            window_focused,
            cur_host_locked_for_cursor,
            cursor_snap.active,
        );
        if hide_local != local_cursor_hidden {
            mouse_util.show_cursor(!hide_local);
            local_cursor_hidden = hide_local;
        }
        if cursor_snap.active && cursor_dirty {
            redraw_state.request_redraw();
        }
        if is_connected && cursor_snap.active && cursor_snap.visible && !cur_host_locked_for_cursor
        {
            if let Some(ref bmp) = cursor_snap.shape {
                let needs_tex = overlay_cursor
                    .as_ref()
                    .is_none_or(|c| c.shape_version != cursor_snap.shape_version);
                if needs_tex {
                    if let Ok(mut tex) = texture_creator.create_texture_streaming(
                        PixelFormatEnum::RGBA32,
                        bmp.width,
                        bmp.height,
                    ) {
                        if tex.update(None, &bmp.rgba, (bmp.width as usize) * 4).is_ok() {
                            tex.set_blend_mode(sdl2::render::BlendMode::Blend);
                            overlay_cursor = Some(CachedOverlayCursor {
                                shape_version: cursor_snap.shape_version,
                                width: bmp.width,
                                height: bmp.height,
                                hotspot_x: bmp.hotspot_x,
                                hotspot_y: bmp.hotspot_y,
                                texture: tex,
                            });
                        }
                    }
                }
            }
        } else {
            overlay_cursor = None;
        }

        let maybe_frame = {
            let (lock, cvar) = &**latest;
            let mut guard = lock
                .lock()
                .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
            if redraw_state.should_wait_for_frame(guard.is_some()) {
                let wait_cap = if enable_input && grabbed && is_connected {
                    Duration::from_millis(8)
                } else {
                    Duration::from_millis(16)
                };
                let (next_guard, _) = cvar
                    .wait_timeout(guard, wait_cap)
                    .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
                guard = next_guard;
            }
            guard.take()
        };

        let overlay_ref = if is_connected
            && cursor_snap.active
            && cursor_snap.visible
            && !cur_host_locked_for_cursor
        {
            match (overlay_cursor.as_ref(), cursor_snap.pos) {
                (Some(c), Some((nx, ny))) => Some(ViewCursorOverlay {
                    tex: &c.texture,
                    shape_w: c.width,
                    shape_h: c.height,
                    hotspot_x: c.hotspot_x,
                    hotspot_y: c.hotspot_y,
                    norm_x: nx,
                    norm_y: ny,
                }),
                _ => None,
            }
        } else {
            None
        };

        let mut resolution_changed = false;
        if let Some((frame, mut ts)) = maybe_frame {
            let old_w = stream_w;
            let old_h = stream_h;
            let changed_started = if frame.width != stream_w || frame.height != stream_h {
                Some(Instant::now())
            } else {
                None
            };
            stream_w = frame.width;
            stream_h = frame.height;
            if changed_started.is_some() {
                resolution_changed = true;
                if let Ok(mut rec) = shared.recorder_slot.lock() {
                    if let Some(r) = rec.as_mut() {
                        r.update_resolution(stream_w, stream_h);
                    }
                }
                if enable_input {
                    emit_release_all(ctrl_tx, &mut tracker);
                }
                if one_to_one {
                    let _ = canvas.window_mut().set_size(stream_w, stream_h);
                }
            }
            let uploaded = present_frame(
                &mut canvas,
                &texture_creator,
                &mut texture,
                &mut tex_w,
                &mut tex_h,
                &mut tex_format,
                &frame,
                overlay_ref.as_ref(),
            )?;
            if let Some(started) = changed_started {
                info!(
                    old_w,
                    old_h,
                    new_w = stream_w,
                    new_h = stream_h,
                    one_to_one,
                    recovery_ms = started.elapsed().as_secs_f64() * 1000.0,
                    "stream resolution changed; rebuilt viewer texture and viewport"
                );
            }
            if let Some(old) = last_frame.replace(frame) {
                push_recycled_frame_buf(recycle_pool, old.data);
            }
            redraw_state.on_frame_presented();
            if uploaded {
                ts.present_us = unix_now_us();
                let offset = clock_offset_us.load(Ordering::Acquire);
                stats.push_timestamps_with_offset(ts, offset);
                if let Ok(mut rec) = shared.recorder_slot.lock() {
                    if let Some(r) = rec.as_mut() {
                        r.record_presented(ts, offset);
                    }
                }
            }
        } else if redraw_state.take_redraw() {
            if let Some(ref frame) = last_frame {
                if frame.width == tex_w && frame.height == tex_h && frame.format == tex_format {
                    render_viewport_with_cursor(
                        &mut canvas,
                        &texture,
                        frame.width,
                        frame.height,
                        overlay_ref.as_ref(),
                    )?;
                } else {
                    let _ = present_frame(
                        &mut canvas,
                        &texture_creator,
                        &mut texture,
                        &mut tex_w,
                        &mut tex_h,
                        &mut tex_format,
                        frame,
                        overlay_ref.as_ref(),
                    )?;
                }
            }
        }

        if let Ok(mut rec) = shared.recorder_slot.lock() {
            if let Some(r) = rec.as_mut() {
                r.maybe_emit_interval();
            }
        }

        let cur_host_locked = host_locked.load(Ordering::Acquire);
        let locked_changed = cur_host_locked != last_host_locked;
        if locked_changed {
            last_host_locked = cur_host_locked;
        }
        let monitor_meta_changed = shared.monitor_meta_dirty.swap(false, Ordering::AcqRel);
        if locked_changed
            || resolution_changed
            || monitor_meta_changed
            || last_hud.elapsed() >= Duration::from_millis(500)
        {
            refresh_viewer_title(
                &mut canvas,
                &shared.display_meta,
                stream_w,
                stream_h,
                one_to_one,
                enable_input,
                grabbed,
                last_host_locked,
                cur_banner.as_deref(),
                &stats,
                &mut last_hud,
            );
        }
    }

    if enable_input {
        if grabbed {
            key_grab.set_grabbed(canvas.window_mut(), false);
        }
        emit_release_all(ctrl_tx, &mut tracker);
    }

    Ok(())
}

/// Filters SDL2 keyboard events for mode isolation and Windows hook deduplication.
///
/// - In Non-Grab mode (`!grabbed`), GUI (`Win`/`Super`) keys belong to the local OS and must never
///   leak to the remote host.
/// - When the foreground-scoped Windows `WH_KEYBOARD_LL` hook is active (`hook_active`), GUI keys
///   are forwarded strictly by the hook channel so SDL2 cannot deliver duplicates.
pub(crate) fn should_forward_sdl_key(grabbed: bool, hook_active: bool, hid: u32) -> bool {
    if is_gui_key(hid) {
        grabbed && !hook_active
    } else {
        true
    }
}

/// Formats the Viewer window title, placing `RECONNECTING`, `HOST LOCKED`, or `GRABBED` and
/// escape hints at the front so narrow windows never truncate active status.
#[allow(clippy::too_many_arguments)]
pub(crate) fn format_viewer_title(
    host_name: &str,
    stream_w: u32,
    stream_h: u32,
    encoder_label: &str,
    one_to_one: bool,
    enable_input: bool,
    grabbed: bool,
    host_locked: bool,
    report: Option<&LatencyReport>,
) -> String {
    format_viewer_title_with_status(
        host_name,
        stream_w,
        stream_h,
        encoder_label,
        one_to_one,
        enable_input,
        grabbed,
        host_locked,
        None,
        report,
    )
}

pub(crate) fn next_monitor_index(monitors: &[MonitorInfoMsg], active: u32) -> Option<u32> {
    if monitors.len() <= 1 {
        return None;
    }
    let pos = monitors
        .iter()
        .position(|m| m.index == active)
        .unwrap_or(0);
    Some(monitors[(pos + 1) % monitors.len()].index)
}

pub(crate) fn format_monitor_badge(
    monitors: &[MonitorInfoMsg],
    active: u32,
) -> Option<String> {
    if monitors.len() <= 1 {
        return None;
    }
    let pos = monitors
        .iter()
        .position(|m| m.index == active)
        .unwrap_or(0);
    let name = monitors[pos].name.trim();
    let short_name = name.strip_prefix("\\\\.\\").unwrap_or(name);
    if short_name.is_empty() {
        Some(format!("Mon {}/{}", pos + 1, monitors.len()))
    } else {
        Some(format!("Mon {}/{}: {}", pos + 1, monitors.len(), short_name))
    }
}

fn next_monitor_from_meta(display_meta: &Mutex<ViewerDisplayMeta>) -> Option<u32> {
    display_meta
        .lock()
        .ok()
        .and_then(|g| next_monitor_index(&g.monitors, g.active_monitor))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn format_viewer_title_with_status(
    host_name: &str,
    stream_w: u32,
    stream_h: u32,
    encoder_label: &str,
    one_to_one: bool,
    enable_input: bool,
    grabbed: bool,
    host_locked: bool,
    reconnect_banner: Option<&str>,
    report: Option<&LatencyReport>,
) -> String {
    format_viewer_title_full(
        host_name,
        stream_w,
        stream_h,
        encoder_label,
        one_to_one,
        enable_input,
        grabbed,
        host_locked,
        reconnect_banner,
        None,
        report,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn format_viewer_title_full(
    host_name: &str,
    stream_w: u32,
    stream_h: u32,
    encoder_label: &str,
    one_to_one: bool,
    enable_input: bool,
    grabbed: bool,
    host_locked: bool,
    reconnect_banner: Option<&str>,
    monitor_badge: Option<&str>,
    report: Option<&LatencyReport>,
) -> String {
    let scale_mode = if one_to_one { "1:1" } else { "Fit" };
    let metrics = match report {
        Some(r) => format!(
            " | {:.1} fps | enc {:.1}/{:.1}ms net {:.1}/{:.1}ms dec {:.1}/{:.1}ms tot {:.1}/{:.1}ms",
            r.fps,
            r.encode.p50_ms,
            r.encode.p95_ms,
            r.net.p50_ms,
            r.net.p95_ms,
            r.decode.p50_ms,
            r.decode.p95_ms,
            r.total.p50_ms,
            r.total.p95_ms
        ),
        None => String::new(),
    };
    let mon_prefix = match monitor_badge {
        Some(b) => format!("[{b}] "),
        None => String::new(),
    };
    if let Some(banner) = reconnect_banner {
        return format!(
            "[{banner} | Esc=Quit] LocalDesk | {host_name} ({stream_w}x{stream_h}) [{encoder_label} {scale_mode}]"
        );
    }
    if host_locked {
        return format!(
            "[HOST LOCKED | run: localdesk unlock] {mon_prefix}LocalDesk | {host_name} ({stream_w}x{stream_h}) [{encoder_label} {scale_mode}]{metrics}"
        );
    }
    match (enable_input, grabbed) {
        (false, _) => {
            let hint = if monitor_badge.is_some() {
                "1=1:1 K=Keyframe M=Mon"
            } else {
                "1=1:1 K=Keyframe"
            };
            format!(
                "{mon_prefix}LocalDesk | {host_name} ({stream_w}x{stream_h}) [{encoder_label} {scale_mode}]{metrics} [{hint}]"
            )
        }
        (true, false) => {
            let hint = if monitor_badge.is_some() {
                "2xRCtrl=Grab | Win=Local | C+S+1=1:1 | C+S+M=Mon"
            } else {
                "2xRCtrl=Grab | Win=Local | C+S+1=1:1"
            };
            format!(
                "{mon_prefix}LocalDesk | {host_name} ({stream_w}x{stream_h}) [{encoder_label} {scale_mode}]{metrics} [{hint}]"
            )
        }
        (true, true) => format!(
            "[GRABBED | 2xRCtrl=Release] {mon_prefix}LocalDesk | {host_name} ({stream_w}x{stream_h}) [{encoder_label} {scale_mode}]{metrics}"
        ),
    }
}

#[cfg(target_os = "windows")]
fn sdl_window_hwnd(window: &sdl2::video::Window) -> Option<isize> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct WinWmInfoWin {
        window: *mut std::ffi::c_void,
        hdc: *mut std::ffi::c_void,
        hinstance: *mut std::ffi::c_void,
    }

    #[repr(C)]
    union WinWmInfoUnion {
        win: WinWmInfoWin,
        raw: [u8; 64],
    }

    const _: () = assert!(std::mem::size_of::<WinWmInfoUnion>() == 64);

    #[repr(C)]
    struct SdlWinSysWmInfo {
        version: sdl2::sys::SDL_version,
        subsystem: u32,
        info: WinWmInfoUnion,
    }

    extern "C" {
        fn SDL_GetWindowWMInfo(window: *mut sdl2::sys::SDL_Window, info: *mut SdlWinSysWmInfo) -> i32;
    }

    const SDL_SYSWM_WINDOWS: u32 = 1;
    let mut info: SdlWinSysWmInfo = unsafe { std::mem::zeroed() };
    unsafe {
        sdl2::sys::SDL_GetVersion(&mut info.version);
        if SDL_GetWindowWMInfo(window.raw(), &mut info) == 0 {
            return None;
        }
    }
    let hwnd = unsafe { info.info.win.window };
    if info.subsystem != SDL_SYSWM_WINDOWS || hwnd.is_null() {
        return None;
    }
    Some(hwnd as isize)
}

#[cfg(target_os = "windows")]
struct ViewerKeyGrab {
    viewer_hwnd: Option<isize>,
    wake_notify: Arc<dyn Fn() + Send + Sync>,
    hook: Option<localdesk_capture_windows::WindowsKeyGrabHook>,
    scratch: Vec<localdesk_capture_windows::GrabbedKeyEvent>,
}

#[cfg(target_os = "windows")]
impl ViewerKeyGrab {
    fn new(
        window: &sdl2::video::Window,
        latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)>,
    ) -> Self {
        let viewer_hwnd = sdl_window_hwnd(window);
        if viewer_hwnd.is_none() {
            warn!("SDL_GetWindowWMInfo did not return a Win32 HWND; Windows key-grab will fall back to SDL2 grab");
        }
        let wake_notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_viewer_latest(&latest, false);
        });
        Self {
            viewer_hwnd,
            wake_notify,
            hook: None,
            scratch: Vec::with_capacity(32),
        }
    }

    fn set_grabbed(&mut self, window: &mut sdl2::video::Window, enable: bool) {
        if !enable {
            self.hook.take();
            window.set_keyboard_grab(false);
            return;
        }
        if let Some(hwnd) = self.viewer_hwnd {
            if self.hook.is_none() {
                match localdesk_capture_windows::WindowsKeyGrabHook::start(
                    hwnd,
                    Arc::clone(&self.wake_notify),
                ) {
                    Ok(hook) => {
                        self.hook = Some(hook);
                        window.set_keyboard_grab(false);
                    }
                    Err(err) => {
                        warn!(error = %err, "Windows key-grab hook failed; falling back to SDL2 grab");
                        window.set_keyboard_grab(true);
                    }
                }
            }
        } else {
            window.set_keyboard_grab(true);
        }
    }

    fn is_hook_active(&self) -> bool {
        self.hook.is_some()
    }

    fn drain_events(&mut self, out: &mut Vec<(u32, bool)>) -> bool {
        let Some(ref hook) = self.hook else {
            return false;
        };
        self.scratch.clear();
        let release_needed = hook.drain_events(&mut self.scratch);
        for ev in self.scratch.drain(..) {
            out.push((ev.hid, ev.pressed));
        }
        release_needed
    }
}

#[cfg(not(target_os = "windows"))]
struct ViewerKeyGrab;

#[cfg(not(target_os = "windows"))]
impl ViewerKeyGrab {
    fn new(
        _window: &sdl2::video::Window,
        _latest: Arc<(Mutex<Option<(RawFrame, FrameTimestamps)>>, Condvar)>,
    ) -> Self {
        Self
    }

    fn set_grabbed(&mut self, window: &mut sdl2::video::Window, enable: bool) {
        window.set_keyboard_grab(enable);
    }

    fn is_hook_active(&self) -> bool {
        false
    }

    fn drain_events(&mut self, _out: &mut Vec<(u32, bool)>) -> bool {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn present_frame<'a, 'ov>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    texture_creator: &'a sdl2::render::TextureCreator<sdl2::video::WindowContext>,
    texture: &mut sdl2::render::Texture<'a>,
    tex_w: &mut u32,
    tex_h: &mut u32,
    tex_format: &mut PixelFormat,
    frame: &RawFrame,
    cursor_overlay: Option<&ViewCursorOverlay<'a, 'ov>>,
) -> Result<bool> {
    if frame.width != *tex_w || frame.height != *tex_h || frame.format != *tex_format {
        *tex_w = frame.width.max(1);
        *tex_h = frame.height.max(1);
        *tex_format = frame.format;
        let sdl_fmt = match *tex_format {
            PixelFormat::Bgra => PixelFormatEnum::BGRA32,
            PixelFormat::I420 => PixelFormatEnum::IYUV,
            other => bail!("unsupported SDL presentation pixel format: {other:?}"),
        };
        *texture = texture_creator
            .create_texture_streaming(sdl_fmt, *tex_w, *tex_h)
            .context("recreate SDL2 streaming texture")?;
    }

    let uploaded = match frame.format {
        PixelFormat::Bgra => {
            let min_stride = (frame.width as usize).checked_mul(4);
            let needed = (frame.stride as usize).checked_mul(frame.height as usize);
            if let (Some(ms), Some(n)) = (min_stride, needed) {
                if (frame.stride as usize) >= ms && frame.data.len() >= n {
                    texture
                        .update(None, &frame.data[..n], frame.stride as usize)
                        .map_err(|e| anyhow!("SDL2 update BGRA failed: {e}"))?;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        PixelFormat::I420 => {
            let y_len = (frame.width as usize).checked_mul(frame.height as usize);
            let uv_w = (frame.width / 2) as usize;
            let uv_h = (frame.height / 2) as usize;
            let uv_len = uv_w.checked_mul(uv_h);
            let total_needed = y_len
                .and_then(|y| uv_len.and_then(|uv| uv.checked_mul(2).and_then(|u2| y.checked_add(u2).map(|tot| (y, uv, tot)))));
            if let Some((y_len, uv_len, total)) = total_needed {
                if frame.width > 0 && frame.height > 0 && frame.data.len() >= total {
                    let y_plane = &frame.data[..y_len];
                    let u_plane = &frame.data[y_len..y_len + uv_len];
                    let v_plane = &frame.data[y_len + uv_len..y_len + 2 * uv_len];
                    texture
                        .update_yuv(
                            None,
                            y_plane,
                            frame.width as usize,
                            u_plane,
                            uv_w,
                            v_plane,
                            uv_w,
                        )
                        .map_err(|e| anyhow!("SDL2 update_yuv failed: {e}"))?;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        _ => false,
    };

    if uploaded {
        render_viewport_with_cursor(canvas, texture, frame.width, frame.height, cursor_overlay)?;
    }
    Ok(uploaded)
}

fn render_viewport_with_cursor<'a, 'ov>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    texture: &sdl2::render::Texture<'a>,
    frame_w: u32,
    frame_h: u32,
    cursor_overlay: Option<&ViewCursorOverlay<'a, 'ov>>,
) -> Result<()> {
    let (out_w, out_h) = canvas
        .output_size()
        .unwrap_or_else(|_| canvas.window().size());
    let (vx, vy, vw, vh) = compute_viewport_rect(out_w, out_h, frame_w, frame_h);
    canvas.clear();
    canvas
        .copy(texture, None, Some(Rect::new(vx, vy, vw, vh)))
        .map_err(|e| anyhow!("SDL2 canvas copy failed: {e}"))?;
    if let Some(ov) = cursor_overlay {
        let scale_x = vw as f32 / frame_w.max(1) as f32;
        let scale_y = vh as f32 / frame_h.max(1) as f32;
        let dst_w = ((ov.shape_w as f32 * scale_x).round() as i32).max(1) as u32;
        let dst_h = ((ov.shape_h as f32 * scale_y).round() as i32).max(1) as u32;
        let hx = (ov.hotspot_x as f32 * scale_x).round() as i32;
        let hy = (ov.hotspot_y as f32 * scale_y).round() as i32;
        let cx = vx + (ov.norm_x.clamp(0.0, 1.0) * (vw.saturating_sub(1) as f32)).round() as i32;
        let cy = vy + (ov.norm_y.clamp(0.0, 1.0) * (vh.saturating_sub(1) as f32)).round() as i32;
        canvas
            .copy(ov.tex, None, Some(Rect::new(cx - hx, cy - hy, dst_w, dst_h)))
            .map_err(|e| anyhow!("SDL2 cursor overlay copy failed: {e}"))?;
    }
    canvas.present();
    Ok(())
}

fn toggle_one_to_one(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    one_to_one: &mut bool,
    tex_w: u32,
    tex_h: u32,
) {
    *one_to_one = !*one_to_one;
    let (target_w, target_h) = if *one_to_one {
        (tex_w, tex_h)
    } else {
        fit_window_size(tex_w, tex_h, 1280, 720)
    };
    let _ = canvas.window_mut().set_size(target_w, target_h);
}

fn send_control_msg(ctrl_slot: &ControlTxSlot, msg: ControlMsg) {
    if let Ok(guard) = ctrl_slot.lock() {
        if let Some(ref tx) = *guard {
            let _ = tx.send(msg);
        }
    }
}

fn emit_input(ctrl_slot: &ControlTxSlot, tracker: &mut InputStateTracker, event: InputEvent) {
    tracker.apply(&event);
    send_control_msg(ctrl_slot, ControlMsg::Input(event));
}

fn emit_release_all(ctrl_slot: &ControlTxSlot, tracker: &mut InputStateTracker) {
    let _ = tracker.release_all();
    send_control_msg(ctrl_slot, ControlMsg::Input(InputEvent::ReleaseAll));
}

fn sync_local_clipboard_to_host(
    video: &sdl2::VideoSubsystem,
    ctrl_slot: &ControlTxSlot,
    clip_guard: &mut ClipboardGuard,
    last_local_clip: &mut Option<String>,
) {
    if let Ok(text) = video.clipboard().clipboard_text() {
        if last_local_clip.as_deref() != Some(text.as_str()) {
            *last_local_clip = Some(text.clone());
            if let Some(to_send) = clip_guard.should_send_local(&text) {
                send_control_msg(ctrl_slot, ControlMsg::ClipboardText(to_send));
            }
        }
    }
}

fn sdl_mouse_button(btn: SdlMouseButton) -> Option<MouseButton> {
    match btn {
        SdlMouseButton::Left => Some(MouseButton::Left),
        SdlMouseButton::Right => Some(MouseButton::Right),
        SdlMouseButton::Middle => Some(MouseButton::Middle),
        SdlMouseButton::X1 => Some(MouseButton::X1),
        SdlMouseButton::X2 => Some(MouseButton::X2),
        SdlMouseButton::Unknown => None,
    }
}

/// Computes the aspect-ratio-preserving centered viewport `(x, y, w, h)` inside a window.
pub(crate) fn compute_viewport_rect(
    win_w: u32,
    win_h: u32,
    stream_w: u32,
    stream_h: u32,
) -> (i32, i32, u32, u32) {
    if win_w == 0 || win_h == 0 || stream_w == 0 || stream_h == 0 {
        return (0, 0, win_w.max(1), win_h.max(1));
    }
    let scale = (win_w as f64 / stream_w as f64).min(win_h as f64 / stream_h as f64);
    let vp_w = ((stream_w as f64 * scale).round() as u32).clamp(1, win_w);
    let vp_h = ((stream_h as f64 * scale).round() as u32).clamp(1, win_h);
    let vp_x = ((win_w - vp_w) / 2) as i32;
    let vp_y = ((win_h - vp_h) / 2) as i32;
    (vp_x, vp_y, vp_w, vp_h)
}

/// Maps window mouse coordinates `(mx, my)` into normalized `[0.0, 1.0]` stream
/// coordinates relative to the letterboxed viewport, returning `None` inside bars.
pub(crate) fn window_pos_to_normalized(
    mx: i32,
    my: i32,
    vp: (i32, i32, u32, u32),
) -> Option<(f32, f32)> {
    let (vx, vy, vw, vh) = vp;
    if vw == 0 || vh == 0 {
        return None;
    }
    if mx < vx || my < vy || mx >= vx + vw as i32 || my >= vy + vh as i32 {
        return None;
    }
    let nx = ((mx - vx) as f32 / vw as f32).clamp(0.0, 1.0);
    let ny = ((my - vy) as f32 / vh as f32).clamp(0.0, 1.0);
    Some((nx, ny))
}

/// Rate-limits absolute mouse motion events while preserving latest coordinates
/// so rapid movement bursts do not saturate the QUIC control stream.
#[derive(Debug)]
pub(crate) struct MouseCoalescer {
    min_interval: Duration,
    last_sent: Option<Instant>,
    pending: Option<(f32, f32)>,
}

impl MouseCoalescer {
    pub(crate) fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_sent: None,
            pending: None,
        }
    }

    pub(crate) fn push_move(&mut self, x: f32, y: f32, now: Instant) -> Option<InputEvent> {
        let ready = self
            .last_sent
            .is_none_or(|t| now.duration_since(t) >= self.min_interval);
        if ready {
            self.pending = None;
            self.last_sent = Some(now);
            Some(InputEvent::MouseMoveAbs { x, y })
        } else {
            self.pending = Some((x, y));
            None
        }
    }

    pub(crate) fn flush_pending(&mut self, now: Instant) -> Option<InputEvent> {
        self.pending.take().map(|(x, y)| {
            self.last_sent = Some(now);
            InputEvent::MouseMoveAbs { x, y }
        })
    }

    pub(crate) fn poll_due(&mut self, now: Instant) -> Option<InputEvent> {
        if self.pending.is_some()
            && self
                .last_sent
                .is_none_or(|t| now.duration_since(t) >= self.min_interval)
        {
            self.flush_pending(now)
        } else {
            None
        }
    }
}

fn fit_window_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w <= max_w && src_h <= max_h {
        return (src_w.max(320), src_h.max(240));
    }
    let scale_w = max_w as f64 / src_w.max(1) as f64;
    let scale_h = max_h as f64 / src_h.max(1) as f64;
    let scale = scale_w.min(scale_h);
    (
        ((src_w as f64 * scale).round() as u32).max(320),
        ((src_h as f64 * scale).round() as u32).max(240),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_viewport_centers_and_rejects_black_bars() {
        // 1920x1080 (16:9) inside a 1000x1000 square window -> 1000x563 centered at y=218.
        let vp = compute_viewport_rect(1000, 1000, 1920, 1080);
        assert_eq!(vp, (0, 218, 1000, 563));

        // Top and bottom black bars return None.
        assert_eq!(window_pos_to_normalized(500, 100, vp), None);
        assert_eq!(window_pos_to_normalized(500, 900, vp), None);

        // Top-left and center inside viewport normalize accurately.
        let tl = window_pos_to_normalized(0, 218, vp).unwrap();
        assert!((tl.0 - 0.0).abs() < 1e-4);
        assert!((tl.1 - 0.0).abs() < 1e-4);

        let mid = window_pos_to_normalized(500, 218 + 281, vp).unwrap();
        assert!((mid.0 - 0.5).abs() < 0.01);
        assert!((mid.1 - 0.5).abs() < 0.01);
    }

    #[test]
    fn mouse_coalescer_caps_rate_and_flushes_latest_on_click() {
        let mut coalescer = MouseCoalescer::new(Duration::from_millis(8));
        let t0 = Instant::now();

        assert_eq!(
            coalescer.push_move(0.1, 0.1, t0),
            Some(InputEvent::MouseMoveAbs { x: 0.1, y: 0.1 })
        );
        // Rapid burst within 8ms coalesces to latest coordinate only.
        assert_eq!(coalescer.push_move(0.2, 0.2, t0 + Duration::from_millis(2)), None);
        assert_eq!(coalescer.push_move(0.3, 0.4, t0 + Duration::from_millis(5)), None);
        assert_eq!(coalescer.poll_due(t0 + Duration::from_millis(6)), None);

        // Immediate flush before MouseButtonDown emits the final (0.3, 0.4).
        assert_eq!(
            coalescer.flush_pending(t0 + Duration::from_millis(6)),
            Some(InputEvent::MouseMoveAbs { x: 0.3, y: 0.4 })
        );
        assert_eq!(coalescer.flush_pending(t0 + Duration::from_millis(6)), None);

        // Next due poll after interval sends pending trailing move.
        assert_eq!(coalescer.push_move(0.8, 0.9, t0 + Duration::from_millis(9)), None);
        assert_eq!(
            coalescer.poll_due(t0 + Duration::from_millis(15)),
            Some(InputEvent::MouseMoveAbs { x: 0.8, y: 0.9 })
        );
    }

    #[test]
    fn scancode_discriminants_match_usb_hid() {
        use localdesk_proto::keymap::{HID_KEY_LEFT_GUI, HID_KEY_RIGHT_GUI};
        use sdl2::keyboard::Scancode;
        assert_eq!(Scancode::A as i32 as u32, 0x04);
        assert_eq!(Scancode::LCtrl as i32 as u32, 0xE0);
        assert_eq!(Scancode::RCtrl as i32 as u32, HID_KEY_RIGHT_CTRL);
        assert_eq!(Scancode::LGui as i32 as u32, HID_KEY_LEFT_GUI);
        assert_eq!(Scancode::RGui as i32 as u32, HID_KEY_RIGHT_GUI);
    }

    #[test]
    fn sdl_key_forwarding_enforces_mode_isolation_and_hook_dedup() {
        use localdesk_proto::keymap::{HID_KEY_L, HID_KEY_LEFT_GUI, HID_KEY_RIGHT_GUI};

        // Non-Grab mode: Win/Super must stay local and never leak to remote; regular keys pass.
        assert!(!should_forward_sdl_key(false, false, HID_KEY_LEFT_GUI));
        assert!(!should_forward_sdl_key(false, false, HID_KEY_RIGHT_GUI));
        assert!(should_forward_sdl_key(false, false, HID_KEY_L));

        // Grab mode without Windows native hook (e.g. Linux): SDL forwards Super.
        assert!(should_forward_sdl_key(true, false, HID_KEY_LEFT_GUI));
        assert!(should_forward_sdl_key(true, false, HID_KEY_RIGHT_GUI));
        assert!(should_forward_sdl_key(true, false, HID_KEY_L));

        // Grab mode with active Windows WH_KEYBOARD_LL hook: hook forwards Super, SDL deduplicates.
        assert!(!should_forward_sdl_key(true, true, HID_KEY_LEFT_GUI));
        assert!(!should_forward_sdl_key(true, true, HID_KEY_RIGHT_GUI));
        assert!(should_forward_sdl_key(true, true, HID_KEY_L));
    }

    #[test]
    fn viewer_title_highlights_grab_state_immediately_even_without_stats() {
        let non_grab =
            format_viewer_title("msi", 1920, 1080, "h264_nvenc", false, true, false, false, None);
        assert!(non_grab.contains("2xRCtrl=Grab"));
        assert!(non_grab.contains("Win=Local"));
        assert!(!non_grab.starts_with("[GRABBED"));

        let grabbed =
            format_viewer_title("msi", 1920, 1080, "h264_nvenc", false, true, true, false, None);
        assert!(grabbed.starts_with("[GRABBED | 2xRCtrl=Release]"));
        assert!(grabbed.contains("msi (1920x1080)"));

        let locked =
            format_viewer_title("msi", 1920, 1080, "h264_nvenc", false, true, false, true, None);
        assert!(locked.starts_with("[HOST LOCKED | run: localdesk unlock]"));
        assert!(locked.contains("msi (1920x1080)"));

        let stats = LatencyReport {
            sample_count: 30,
            fps: 60.0,
            encode: StageSummary { p50_ms: 4.1, p95_ms: 6.2, p99_ms: 7.0 },
            net: StageSummary { p50_ms: 0.4, p95_ms: 0.8, p99_ms: 1.0 },
            decode: StageSummary { p50_ms: 2.0, p95_ms: 3.1, p99_ms: 3.5 },
            present: StageSummary { p50_ms: 0.2, p95_ms: 0.4, p99_ms: 0.5 },
            total: StageSummary { p50_ms: 7.0, p95_ms: 10.5, p99_ms: 11.2 },
            jitter: StageSummary { p50_ms: 0.5, p95_ms: 1.2, p99_ms: 1.5 },
        };
        let grabbed_with_stats = format_viewer_title(
            "msi",
            1920,
            1080,
            "h264_nvenc",
            true,
            true,
            true,
            false,
            Some(&stats),
        );
        assert!(grabbed_with_stats.starts_with("[GRABBED | 2xRCtrl=Release]"));
        assert!(grabbed_with_stats.contains("60.0 fps"));
        assert!(grabbed_with_stats.contains("[h264_nvenc 1:1]"));
    }

    #[test]
    fn local_cursor_hide_policy_enforces_viewport_focus_lock_and_active_bounds() {
        // Hide local OS cursor only when controlling, inside viewport, focused, unlocked,
        // and out-of-band remote cursor state is active.
        assert!(should_hide_local_cursor(true, true, true, false, true));
        // View-only (--no-input): always keep local OS cursor visible.
        assert!(!should_hide_local_cursor(false, true, true, false, true));
        // Letterbox / outside window.
        assert!(!should_hide_local_cursor(true, false, true, false, true));
        // Unfocused window.
        assert!(!should_hide_local_cursor(true, true, false, false, true));
        // Host locked overlay.
        assert!(!should_hide_local_cursor(true, true, true, true, true));
        // Host does not have active out-of-band cursor (e.g., Embedded fallback).
        assert!(!should_hide_local_cursor(true, true, true, false, false));
    }

    #[test]
    fn bug4_sdl_hints_have_no_redundant_hint_prefix_and_focus_gained_stops_ime() {
        for &(key, _val) in viewer_sdl_hints() {
            assert!(key.starts_with("SDL_"));
            assert!(
                !key.starts_with("SDL_HINT_"),
                "rust-sdl2 expects raw SDL_* hint names without SDL_HINT_ prefix: {key}"
            );
        }
        assert!(should_stop_text_input(true));
        assert!(!should_stop_text_input(false));
    }

    #[test]
    fn bug5_viewer_redraw_state_triggers_present_without_new_frame() {
        let mut st = ViewerRedrawState::default();
        assert!(st.should_wait_for_frame(false));
        st.request_redraw();
        // Exposed / Resized / cursor dirty wakes main loop even with no new video frame.
        assert!(!st.should_wait_for_frame(false));
        assert!(st.take_redraw());
        assert!(!st.take_redraw());
        st.request_redraw();
        st.on_frame_presented();
        assert!(st.should_wait_for_frame(false));
    }

    #[test]
    fn prop_video_seq_tracker_500_seeds_monotonic_and_overflow_safe() {
        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for _seed in 0..500 {
            let mut tr = VideoSeqTracker::default();
            let mut highest = None::<u64>;
            for _step in 0..50 {
                let candidate = match next_u64() % 10 {
                    0 => u64::MAX - (next_u64() % 3),
                    _ => highest.unwrap_or(0).saturating_add(next_u64() % 5),
                };
                // Also inject occasional older seq to verify monotonicity & zero rewind.
                let seq = if (next_u64() % 7) == 0 && highest.is_some() {
                    highest.unwrap().saturating_sub((next_u64() % 4) + 1)
                } else {
                    candidate
                };
                match tr.observe(seq) {
                    SeqObserve::Accept { gap_dropped } => {
                        if let Some(prev) = highest {
                            assert!(seq > prev);
                            assert_eq!(gap_dropped, seq - prev - 1);
                        } else {
                            assert_eq!(gap_dropped, 0);
                        }
                        highest = Some(seq);
                    }
                    SeqObserve::StaleOutOfOrder => {
                        let prev = highest.expect("first seq cannot be stale");
                        assert!(seq <= prev);
                    }
                }
            }
        }
    }

    #[test]
    fn counterexamples_cursor_pos_nan_rejected_and_bitmap_arc_zero_copy() {
        assert_eq!(normalize_cursor_pos(f32::NAN, 0.5), None);
        assert_eq!(normalize_cursor_pos(0.5, f32::NEG_INFINITY), None);
        assert_eq!(normalize_cursor_pos(-0.5, 1.5), Some((0.0, 1.0)));

        let bmp = Arc::new(CursorBitmap {
            shape_hash: 42,
            width: 64,
            height: 64,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255u8; 64 * 64 * 4],
        });
        let mut st = RemoteCursorState {
            active: true,
            visible: true,
            pos: Some((0.5, 0.5)),
            shape: Some(Arc::clone(&bmp)),
            shape_version: 1,
            dirty: true,
        };
        let (snap1, dirty1) = st.snapshot_and_clear_dirty();
        assert!(dirty1);
        let (snap2, dirty2) = st.snapshot_and_clear_dirty();
        assert!(!dirty2);
        assert!(Arc::ptr_eq(snap1.shape.as_ref().unwrap(), &bmp));
        assert!(Arc::ptr_eq(snap2.shape.as_ref().unwrap(), &bmp));
    }

    #[test]
    fn reconnect_policy_exponential_backoff_caps_and_resets() {
        let mut policy =
            ReconnectPolicy::new(Duration::from_millis(500), Duration::from_millis(5000));
        assert_eq!(policy.next_delay(), (1, Duration::from_millis(500)));
        assert_eq!(policy.next_delay(), (2, Duration::from_millis(1000)));
        assert_eq!(policy.next_delay(), (3, Duration::from_millis(2000)));
        assert_eq!(policy.next_delay(), (4, Duration::from_millis(4000)));
        assert_eq!(policy.next_delay(), (5, Duration::from_millis(5000)));
        assert_eq!(policy.next_delay(), (6, Duration::from_millis(5000)));
        policy.reset();
        assert_eq!(policy.next_delay(), (1, Duration::from_millis(500)));
    }

    #[test]
    fn non_retryable_connect_errors_detected() {
        assert!(is_non_retryable_connect_error(&anyhow!(
            "host rejected pairing: invalid pairing token"
        )));
        assert!(is_non_retryable_connect_error(&anyhow!(
            "fingerprint mismatch for 127.0.0.1:9443"
        )));
        assert!(is_non_retryable_connect_error(&anyhow!(
            "invalid peer certificate"
        )));
        assert!(!is_non_retryable_connect_error(&anyhow!(
            "QUIC pairing handshake timed out"
        )));
        assert!(!is_non_retryable_connect_error(&anyhow!(
            "connection refused"
        )));
    }

    #[test]
    fn viewer_title_shows_reconnecting_banner() {
        let title = format_viewer_title_with_status(
            "msi",
            1920,
            1080,
            "hevc_nvenc 4:4:4",
            false,
            true,
            true,
            true,
            Some("RECONNECTING #2 (1.0s)"),
            None,
        );
        assert!(title.starts_with("[RECONNECTING #2 (1.0s) | Esc=Quit]"));
        assert!(title.contains("msi (1920x1080)"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervise_viewer_reconnects_on_host_restart_and_stops_on_takeover_or_auth_reject() {
        use localdesk_core::{RawFrame, VideoEncoder};
        use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};
        use localdesk_transport::{
            HostIdentity, HostInfo, QuicHost, CLOSE_CODE_EVICTED_TAKEOVER, CLOSE_CODE_NORMAL,
        };
        use std::net::{IpAddr, Ipv4Addr};

        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: 320,
            height: 240,
            fps: 60,
            bitrate_kbps: 1500,
            preference: EncoderPreference::X264,
            chroma: ChromaFormat::Yuv420,
        })
        .expect("x264 test encoder");
        let idr_raw = RawFrame {
            seq: 0,
            width: 320,
            height: 240,
            stride: 320 * 4,
            format: PixelFormat::Bgra,
            data: vec![64u8; 320 * 240 * 4],
            dirty_rects: Vec::new(),
            capture_us: unix_now_us(),
        };
        let pkt0 = enc.encode(&idr_raw, true).expect("encode idr");
        let pkt1 = pkt0.clone();

        // Part A: Recoverable host restart auto-reconnects and restores video + control.
        let id_a = HostIdentity::generate().expect("identity A");
        let fp_a = id_a.fingerprint_sha256.clone();
        let tok_a = id_a.pairing_token.clone();
        let info_a = HostInfo {
            host_name: "restart-host".to_string(),
            width: 320,
            height: 240,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv420,
        };
        let host1 = QuicHost::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            id_a.clone(),
            info_a.clone(),
        )
        .expect("bind host1");
        let addr_a = host1.local_addr().expect("addr_a");

        let host_task_a = tokio::spawn(async move {
            let s1 = host1.accept().await.expect("accept s1");
            s1.video.send_video_frame(&pkt0).await.expect("send pkt0");
            tokio::time::sleep(Duration::from_millis(80)).await;
            s1.handle().close(CLOSE_CODE_NORMAL, b"host shutting down");
            drop(s1);
            host1.close();
            drop(host1);
            tokio::time::sleep(Duration::from_millis(120)).await;

            let host2 = loop {
                match QuicHost::bind(addr_a, id_a.clone(), info_a.clone()) {
                    Ok(h) => break h,
                    Err(_) => tokio::time::sleep(Duration::from_millis(40)).await,
                }
            };
            let s2 = host2.accept().await.expect("accept reconnected s2");
            s2.video.send_video_frame(&pkt1).await.expect("send pkt1");
            (s2, host2)
        });

        let (sess_a, wel_a) = connect_client_session(
            addr_a,
            Some(&fp_a),
            Some(&tok_a),
            false,
            false,
            "test-viewer",
        )
        .await
        .expect("initial connect A");
        let parsed_a = parse_welcome_info(wel_a, "libx264").expect("welcome A");
        let dec_a = FfmpegH264Decoder::new_for_codec(parsed_a.host_codec).expect("dec A");
        let shared_a = Arc::new(ViewerUiShared::new(
            parsed_a.host_name.clone(),
            parsed_a.encoder_label.clone(),
        ));
        let (ui_tx_a, ui_rx_a) = tokio::sync::watch::channel(false);
        let (ev_tx_a, mut ev_rx_a) = mpsc::unbounded_channel();
        let opts_a = ViewerOptions {
            addr: addr_a,
            fingerprint: Some(fp_a.clone()),
            token: Some(tok_a.clone()),
            tofu: false,
            persist_known_host: false,
            headless_frames: None,
            encoder_label: "libx264".to_string(),
            enable_input: true,
            auto_reconnect: true,
        };
        let sup_a = tokio::spawn(supervise_session_lifecycle(
            opts_a,
            sess_a,
            parsed_a,
            dec_a,
            Arc::clone(&shared_a),
            ui_rx_a,
            "test",
            ReconnectPolicy::new(Duration::from_millis(60), Duration::from_millis(200)),
            Some(ev_tx_a),
        ));

        let mut events_a = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ev)) =
                tokio::time::timeout(Duration::from_millis(500), ev_rx_a.recv()).await
            {
                events_a.push(ev.clone());
                if matches!(ev, SupervisorEvent::Connected(2)) {
                    break;
                }
            }
        }
        assert!(
            events_a.contains(&SupervisorEvent::Reconnecting(1)),
            "expected reconnect attempt, got {events_a:?}"
        );
        assert!(
            events_a.contains(&SupervisorEvent::Connected(2)),
            "expected reconnected session 2, got {events_a:?}"
        );
        // Confirm IDR frame from reconnected Host #2 arrived.
        let got_reconnected_frame = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(mut g) = shared_a.latest.0.lock() {
                    if let Some((f, _)) = g.take() {
                        if f.width == 320 && f.height == 240 {
                            return true;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(got_reconnected_frame, "expected decoded frame after reconnect");

        shared_a.ui_closed.store(true, Ordering::Release);
        let _ = ui_tx_a.send(true);
        let _ = sup_a.await;
        let (_s2, host2) = host_task_a.await.expect("host_task_a");
        host2.close();

        // Part B: Takeover eviction stops immediately with 0 reconnect attempts.
        let id_b = HostIdentity::generate().expect("identity B");
        let fp_b = id_b.fingerprint_sha256.clone();
        let tok_b = id_b.pairing_token.clone();
        let host_b = QuicHost::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            id_b,
            HostInfo {
                host_name: "takeover-host".to_string(),
                width: 320,
                height: 240,
                codec: VideoCodec::H264,
                encoder_name: "libx264".to_string(),
                chroma: ChromaFormat::Yuv420,
            },
        )
        .expect("bind host_b");
        let addr_b = host_b.local_addr().expect("addr_b");
        let host_task_b = tokio::spawn(async move {
            let s1 = host_b.accept().await.expect("accept b");
            tokio::time::sleep(Duration::from_millis(50)).await;
            s1.handle()
                .close(CLOSE_CODE_EVICTED_TAKEOVER, b"replaced by new viewer session");
            tokio::time::sleep(Duration::from_millis(50)).await;
            host_b
        });
        let (sess_b, wel_b) =
            connect_client_session(addr_b, Some(&fp_b), Some(&tok_b), false, false, "evict-v")
                .await
                .expect("connect B");
        let parsed_b = parse_welcome_info(wel_b, "libx264").expect("welcome B");
        let dec_b = FfmpegH264Decoder::new_for_codec(parsed_b.host_codec).expect("dec B");
        let shared_b = Arc::new(ViewerUiShared::new(
            parsed_b.host_name.clone(),
            parsed_b.encoder_label.clone(),
        ));
        let (_ui_tx_b, ui_rx_b) = tokio::sync::watch::channel(false);
        let (ev_tx_b, mut ev_rx_b) = mpsc::unbounded_channel();
        let sup_b = tokio::spawn(supervise_session_lifecycle(
            ViewerOptions {
                addr: addr_b,
                fingerprint: Some(fp_b),
                token: Some(tok_b),
                tofu: false,
                persist_known_host: false,
                headless_frames: None,
                encoder_label: "libx264".to_string(),
                enable_input: true,
                auto_reconnect: true,
            },
            sess_b,
            parsed_b,
            dec_b,
            shared_b,
            ui_rx_b,
            "test",
            ReconnectPolicy::new(Duration::from_millis(50), Duration::from_millis(100)),
            Some(ev_tx_b),
        ));
        let _ = sup_b.await;
        let mut events_b = Vec::new();
        while let Ok(ev) = ev_rx_b.try_recv() {
            events_b.push(ev);
        }
        assert!(
            !events_b
                .iter()
                .any(|e| matches!(e, SupervisorEvent::Reconnecting(_))),
            "takeover eviction must never trigger reconnect: {events_b:?}"
        );
        assert!(
            events_b.contains(&SupervisorEvent::Stopped(DisconnectKind::EvictedByTakeover)),
            "expected EvictedByTakeover stop, got {events_b:?}"
        );
        let host_b = host_task_b.await.expect("host_task_b");
        host_b.close();

        // Part C: Auth / cert mismatch on reconnect stops immediately after 1 attempt.
        let id_c1 = HostIdentity::generate().expect("identity C1");
        let fp_c1 = id_c1.fingerprint_sha256.clone();
        let tok_c = id_c1.pairing_token.clone();
        let id_c2 = HostIdentity::generate()
            .expect("identity C2")
            .with_token(tok_c.clone());
        let info_c = HostInfo {
            host_name: "cert-change-host".to_string(),
            width: 320,
            height: 240,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv420,
        };
        let host_c1 = QuicHost::bind(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            id_c1,
            info_c.clone(),
        )
        .expect("bind host_c1");
        let addr_c = host_c1.local_addr().expect("addr_c");
        let host_task_c = tokio::spawn(async move {
            let s1 = host_c1.accept().await.expect("accept c1");
            tokio::time::sleep(Duration::from_millis(40)).await;
            s1.handle().close(CLOSE_CODE_NORMAL, b"host restarting");
            drop(s1);
            host_c1.close();
            drop(host_c1);
            tokio::time::sleep(Duration::from_millis(80)).await;
            let host_c2 = loop {
                match QuicHost::bind(addr_c, id_c2.clone(), info_c.clone()) {
                    Ok(h) => break h,
                    Err(_) => tokio::time::sleep(Duration::from_millis(40)).await,
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(2), host_c2.accept()).await;
            host_c2
        });
        let (sess_c, wel_c) =
            connect_client_session(addr_c, Some(&fp_c1), Some(&tok_c), false, false, "auth-v")
                .await
                .expect("connect C");
        let parsed_c = parse_welcome_info(wel_c, "libx264").expect("welcome C");
        let dec_c = FfmpegH264Decoder::new_for_codec(parsed_c.host_codec).expect("dec C");
        let shared_c = Arc::new(ViewerUiShared::new(
            parsed_c.host_name.clone(),
            parsed_c.encoder_label.clone(),
        ));
        let (_ui_tx_c, ui_rx_c) = tokio::sync::watch::channel(false);
        let (ev_tx_c, mut ev_rx_c) = mpsc::unbounded_channel();
        let sup_c = tokio::spawn(supervise_session_lifecycle(
            ViewerOptions {
                addr: addr_c,
                fingerprint: Some(fp_c1),
                token: Some(tok_c),
                tofu: false,
                persist_known_host: false,
                headless_frames: None,
                encoder_label: "libx264".to_string(),
                enable_input: true,
                auto_reconnect: true,
            },
            sess_c,
            parsed_c,
            dec_c,
            shared_c,
            ui_rx_c,
            "test",
            ReconnectPolicy::new(Duration::from_millis(250), Duration::from_millis(500)),
            Some(ev_tx_c),
        ));
        let _ = sup_c.await;
        let mut events_c = Vec::new();
        while let Ok(ev) = ev_rx_c.try_recv() {
            events_c.push(ev);
        }
        assert_eq!(
            events_c,
            vec![
                SupervisorEvent::Connected(1),
                SupervisorEvent::Reconnecting(1),
                SupervisorEvent::Stopped(DisconnectKind::AuthRejected),
            ]
        );
        let host_c2 = host_task_c.await.expect("host_task_c");
        host_c2.close();
    }

    #[test]
    fn next_monitor_index_cycles_and_ignores_single_monitor() {
        assert_eq!(next_monitor_index(&[], 0), None);
        let single = vec![MonitorInfoMsg {
            index: 0,
            name: "eDP-1".to_string(),
            width: 1920,
            height: 1080,
            is_primary: true,
        }];
        assert_eq!(next_monitor_index(&single, 0), None);
        assert_eq!(format_monitor_badge(&single, 0), None);

        let dual = vec![
            MonitorInfoMsg {
                index: 0,
                name: "\\\\.\\DISPLAY1".to_string(),
                width: 1920,
                height: 1080,
                is_primary: false,
            },
            MonitorInfoMsg {
                index: 2,
                name: "\\\\.\\DISPLAY3".to_string(),
                width: 2560,
                height: 1440,
                is_primary: true,
            },
        ];
        assert_eq!(next_monitor_index(&dual, 0), Some(2));
        assert_eq!(next_monitor_index(&dual, 2), Some(0));
        assert_eq!(next_monitor_index(&dual, 99), Some(2));
        assert_eq!(
            format_monitor_badge(&dual, 2).as_deref(),
            Some("Mon 2/2: DISPLAY3")
        );
    }

    #[test]
    fn viewer_title_displays_multi_monitor_badge() {
        let badge = Some("Mon 1/2: HDMI-1");
        let t_ctrl = format_viewer_title_full(
            "msi",
            1920,
            1080,
            "hevc_nvenc",
            false,
            true,
            false,
            false,
            None,
            badge,
            None,
        );
        assert!(t_ctrl.starts_with("[Mon 1/2: HDMI-1] LocalDesk | msi (1920x1080)"));
        assert!(t_ctrl.contains("C+S+M=Mon"));

        let t_view = format_viewer_title_full(
            "msi",
            1920,
            1080,
            "hevc_nvenc",
            false,
            false,
            false,
            false,
            None,
            badge,
            None,
        );
        assert!(t_view.contains("M=Mon"));

        let t_grab = format_viewer_title_full(
            "msi",
            1920,
            1080,
            "hevc_nvenc",
            false,
            true,
            true,
            false,
            None,
            badge,
            None,
        );
        assert!(t_grab.starts_with("[GRABBED | 2xRCtrl=Release] [Mon 1/2: HDMI-1]"));
    }
}
