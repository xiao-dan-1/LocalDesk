use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
#[cfg(target_os = "windows")]
use localdesk_core::ClipboardBackend as _;
#[cfg(target_os = "linux")]
use crate::cuda_gl::{CudaGlPresenter, GlCursorOverlay, GlHudOverlay};
#[cfg(target_os = "linux")]
use crate::linux_clipboard::{LinuxClipboard, LinuxClipboardEvent};
use crate::osd::{
    choose_osd_scale, compute_osd_rect, format_input_block_banner_rows, format_osd_lines,
    OsdRasterCache, OsdSampler, OsdSnapshot, OsdSourceSnapshot, OSD_REFRESH_INTERVAL,
};
use localdesk_core::{
    push_recycled_frame_buffer, ClockOffsetEstimator, CursorBitmap, EncodedPacket, LatencyReport,
    LatencyStats, RawFrame, StageSummary, VideoDecoder,
};
use localdesk_media::{DecodedFrame, FfmpegH264Decoder};
use localdesk_proto::keymap::{hid_to_evdev, is_gui_key, HID_KEY_RIGHT_CTRL};
use localdesk_proto::{
    unix_now_us, ChromaFormat, ClipboardGuard, ClipboardImageGuard, ControlMsg, DatagramMsg,
    DatagramSeqGuard, FrameTimestamps, InputEvent, InputStateTracker, MonitorInfoMsg, MouseButton,
    PixelFormat, VideoCodec, MAX_CURSOR_DIM, MAX_CURSOR_IMAGE_BYTES, UNLOCK_CLIENT_NAME,
};
use localdesk_transport::{
    default_config_dir, sanitize_host_alias, validate_host_alias, BulkMessage, ClientSession,
    DisconnectKind, KnownHostEntry, KnownHosts, QuicClient, QuicStatsSnapshot, SessionHandle,
    CLOSE_CODE_NORMAL,
};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::{Keycode, Mod};
use sdl2::mouse::{
    Cursor as SdlCursor, MouseButton as SdlMouseButton, MouseUtil, MouseWheelDirection,
    SystemCursor,
};
use sdl2::pixels::PixelFormatEnum;
use sdl2::rect::Rect;
use sdl2::surface::Surface;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::observability::{
    chroma_tag, emit_telemetry, format_utc_rfc3339_ms, log_dropped_events, unix_now_ms,
    BackpressureSummary, TelemetrySummary, TransportSummary, SESSION_STATS_CAPACITY,
    TELEMETRY_INTERVAL,
};

const MOUSE_COALESCE_INTERVAL: Duration = Duration::from_millis(4);
const MAX_CONCURRENT_VIDEO_RECV: usize = 3;
const MAX_REORDER_QUEUE: usize = 4;
const VIDEO_STALL_TIMEOUT: Duration = Duration::from_millis(500);
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(400);
const RECONNECT_INITIAL_DELAY: Duration = Duration::from_millis(500);
const RECONNECT_MAX_DELAY: Duration = Duration::from_millis(5000);
const CONN_CONNECTED: u8 = 0;
const CONN_RECONNECTING: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum DatagramMouseCmd {
    Move(f32, f32),
    CancelSettle,
}

pub(crate) type ControlTxSlot = Arc<Mutex<Option<mpsc::UnboundedSender<ControlMsg>>>>;
pub(crate) type DatagramTxSlot = Arc<Mutex<Option<mpsc::UnboundedSender<DatagramMouseCmd>>>>;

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
    pub alias: Option<String>,
    pub tofu: bool,
    pub persist_known_host: bool,
    pub headless_frames: Option<usize>,
    pub encoder_label: String,
    pub enable_input: bool,
    pub auto_reconnect: bool,
    pub fullscreen: bool,
    pub osd: bool,
}

impl std::fmt::Debug for ViewerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerOptions")
            .field("addr", &self.addr)
            .field("fingerprint", &self.fingerprint)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("alias", &self.alias)
            .field("tofu", &self.tofu)
            .field("persist_known_host", &self.persist_known_host)
            .field("headless_frames", &self.headless_frames)
            .field("encoder_label", &self.encoder_label)
            .field("enable_input", &self.enable_input)
            .field("auto_reconnect", &self.auto_reconnect)
            .field("fullscreen", &self.fullscreen)
            .field("osd", &self.osd)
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

    fn record_presented(&mut self, ts: FrameTimestamps, offset_us: i64, decode_start_us: u64) {
        self.window_stats
            .push_timestamps_with_decode_start(ts, offset_us, decode_start_us);
        self.session_stats
            .push_timestamps_with_decode_start(ts, offset_us, decode_start_us);
        self.win_presented += 1;
        self.tot_presented += 1;
    }

    fn update_resolution(&mut self, width: u32, height: u32) {
        self.meta.width = width;
        self.meta.height = height;
    }

    fn osd_source_snapshot(&self) -> OsdSourceSnapshot {
        let cur = self.counters.snapshot();
        let ping_min_rtt_ms = match self.counters.ping_min_rtt_us.load(Ordering::Acquire) {
            u64::MAX => None,
            us => Some(us as f64 / 1000.0),
        };
        let decoder = self
            .meta
            .decoder
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "unknown".to_string());
        OsdSourceSnapshot {
            session_id: self.session_id,
            width: self.meta.width,
            height: self.meta.height,
            chroma: chroma_tag(self.meta.chroma),
            encoder: self.meta.encoder.clone(),
            decoder,
            video_bytes: cur.video_bytes,
            presented_frames: self.tot_presented,
            seq_gap_dropped: cur.seq_gap_dropped,
            present_overwritten: cur.present_overwritten,
            pli_requests: cur.pli_requests,
            decode_errors: cur.decode_errors,
            ping_min_rtt_ms,
            quic: self.conn_handle.stats(),
        }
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
        let decode_queue_ms = rep.map(|r| r.decode_queue);
        let decode_exec_ms = rep.map(|r| r.decode_exec);
        let present_ms = rep.map(|r| r.present);
        let total_ms = rep.map(|r| r.total);
        let fps = rep.map(|r| r.fps).unwrap_or(0.0);
        let inter_frame_jitter_ms = rep.map(|r| r.jitter).unwrap_or_default();
        let active_jitter_ms = rep.and_then(|r| r.active_jitter);
        let active_jitter_samples = rep.map(|r| r.active_jitter_samples as u64).unwrap_or(0);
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
            decode_queue_ms,
            decode_exec_ms,
            present_ms,
            total_ms,
            clock_offset_us: self.clock_offset_us.load(Ordering::Acquire),
            ping_min_rtt_ms,
            frames,
            stats_samples,
            stats_truncated,
            fps,
            inter_frame_jitter_ms,
            active_jitter_ms,
            active_jitter_samples,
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
    pub alias: Option<String>,
    pub tofu: bool,
    pub persist_known_host: bool,
}

fn resolve_entry_alias(
    kh: &KnownHosts,
    addr: SocketAddr,
    alias_override: Option<&str>,
    existing_alias: Option<String>,
    welcome: &ControlMsg,
) -> Result<Option<String>> {
    if let Some(explicit) = alias_override {
        let trimmed = explicit.trim().to_string();
        validate_host_alias(&trimmed)?;
        return Ok(Some(trimmed));
    }
    if existing_alias.is_some() {
        return Ok(existing_alias);
    }
    if let ControlMsg::Welcome { host_name, .. } = welcome {
        if let Some(candidate) = sanitize_host_alias(host_name) {
            let taken_by_other = kh
                .find_by_alias(&candidate)
                .is_some_and(|(other_addr, _)| other_addr != addr);
            if !taken_by_other {
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

async fn connect_client_session(
    addr: SocketAddr,
    fingerprint: Option<&str>,
    token_opt: Option<&str>,
    alias_override: Option<&str>,
    tofu: bool,
    persist_known_host: bool,
    client_name: &str,
) -> Result<(ClientSession, ControlMsg)> {
    if let Some(explicit) = alias_override {
        validate_host_alias(explicit.trim())?;
    }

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
            let alias = resolve_entry_alias(
                kh,
                addr,
                alias_override,
                saved_entry.and_then(|e| e.alias),
                &res.1,
            )?;
            kh.upsert(
                addr,
                KnownHostEntry {
                    fingerprint: normalized_fp,
                    token,
                    alias,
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
        let token_changed = token_opt.is_some() && token != saved.token;
        if let Some(ref mut kh) = known_hosts {
            let alias = resolve_entry_alias(
                kh,
                addr,
                alias_override,
                saved.alias.clone(),
                &res.1,
            )?;
            if token_changed || alias != saved.alias {
                kh.upsert(
                    addr,
                    KnownHostEntry {
                        fingerprint: saved.fingerprint,
                        token,
                        alias,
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
            let alias = resolve_entry_alias(kh, addr, alias_override, None, &welcome)?;
            kh.upsert(
                addr,
                KnownHostEntry {
                    fingerprint: pinned_fp,
                    token,
                    alias: alias.clone(),
                },
            );
            kh.save()?;
            info!(path = %kh.path().display(), ?alias, "saved host to known_hosts");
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
        opts.alias.as_deref(),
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

#[derive(Clone, Copy, Debug)]
struct ViewerWakeEvent;

struct ViewerLatest {
    slot: Mutex<Option<(DecodedFrame, FrameTimestamps, u64)>>,
    cvar: Condvar,
    dirty: AtomicBool,
    sdl_wake_pending: AtomicBool,
    sdl_sender: Mutex<Option<sdl2::event::EventSender>>,
}

struct SdlWakeGuard<'a> {
    latest: &'a ViewerLatest,
}

impl Drop for SdlWakeGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.latest.sdl_sender.lock() {
            *guard = None;
        }
        self.latest.sdl_wake_pending.store(false, Ordering::Release);
    }
}

impl ViewerLatest {
    fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            cvar: Condvar::new(),
            dirty: AtomicBool::new(false),
            sdl_wake_pending: AtomicBool::new(false),
            sdl_sender: Mutex::new(None),
        }
    }

    fn notify_sdl_only(&self) {
        self.dirty.store(true, Ordering::SeqCst);
        if !self.sdl_wake_pending.swap(true, Ordering::SeqCst) {
            let pushed = self
                .sdl_sender
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.push_custom_event(ViewerWakeEvent).is_ok()))
                .unwrap_or(false);
            if !pushed {
                self.sdl_wake_pending.store(false, Ordering::Release);
            }
        }
    }

    fn notify(&self, all: bool) {
        {
            let _guard = self.slot.lock();
            if all {
                self.cvar.notify_all();
            } else {
                self.cvar.notify_one();
            }
        }
        self.notify_sdl_only();
    }

    fn push(
        &self,
        item: (DecodedFrame, FrameTimestamps, u64),
    ) -> Option<(DecodedFrame, FrameTimestamps, u64)> {
        let prev = if let Ok(mut guard) = self.slot.lock() {
            let prev = guard.replace(item);
            self.cvar.notify_one();
            prev
        } else {
            None
        };
        self.notify_sdl_only();
        prev
    }

    fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::SeqCst);
    }

    fn has_frame(&self) -> bool {
        self.slot.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    fn take_frame(&self) -> Result<Option<(DecodedFrame, FrameTimestamps, u64)>> {
        let mut guard = self
            .slot
            .lock()
            .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
        Ok(guard.take())
    }

    fn wait_and_take_frame(
        &self,
        closed: &AtomicBool,
        wait: Duration,
    ) -> Result<Option<(DecodedFrame, FrameTimestamps, u64)>> {
        let mut guard = self
            .slot
            .lock()
            .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
        if guard.is_none() && !closed.load(Ordering::Acquire) && !wait.is_zero() {
            let (next_guard, _) = self
                .cvar
                .wait_timeout(guard, wait)
                .map_err(|_| anyhow!("viewer frame mutex poisoned"))?;
            guard = next_guard;
        }
        Ok(guard.take())
    }

    fn prepare_sdl_wait(&self, closed: &AtomicBool, redraw_needed: bool) -> bool {
        if closed.load(Ordering::Acquire)
            || redraw_needed
            || self.has_frame()
            || self.dirty.load(Ordering::SeqCst)
        {
            return false;
        }
        self.sdl_wake_pending.store(false, Ordering::SeqCst);
        !(closed.load(Ordering::Acquire)
            || self.has_frame()
            || self.dirty.load(Ordering::SeqCst))
    }

    fn install_sdl_wake(&self, sender: sdl2::event::EventSender) -> SdlWakeGuard<'_> {
        if let Ok(mut guard) = self.sdl_sender.lock() {
            *guard = Some(sender);
        }
        SdlWakeGuard { latest: self }
    }
}

type LatestFrameSlot = Arc<ViewerLatest>;

struct ViewerUiShared {
    latest: LatestFrameSlot,
    recycle_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    prefer_cuda_zero_copy: Arc<AtomicBool>,
    ui_closed: Arc<AtomicBool>,
    host_locked: Arc<AtomicBool>,
    input_block_reason: Arc<Mutex<Option<String>>>,
    stream_paused: Arc<AtomicBool>,
    clock_offset_us: Arc<AtomicI64>,
    incoming_clip: Arc<Mutex<Option<String>>>,
    incoming_clip_png: Arc<Mutex<Option<Vec<u8>>>>,
    outgoing_clip_png_slot: Arc<(Mutex<Option<Vec<u8>>>, tokio::sync::Notify)>,
    remote_cursor: Arc<Mutex<RemoteCursorState>>,
    ctrl_slot: ControlTxSlot,
    dgram_slot: DatagramTxSlot,
    conn_state: Arc<AtomicU8>,
    reconnect_banner: Arc<Mutex<Option<String>>>,
    display_meta: Arc<Mutex<ViewerDisplayMeta>>,
    monitor_meta_dirty: Arc<AtomicBool>,
    recorder_slot: Arc<Mutex<Option<ViewerTelemetryRecorder>>>,
}

impl ViewerUiShared {
    fn new(host_name: String, encoder_label: String) -> Self {
        Self {
            latest: Arc::new(ViewerLatest::new()),
            recycle_pool: Arc::new(Mutex::new(Vec::with_capacity(2))),
            prefer_cuda_zero_copy: Arc::new(AtomicBool::new(false)),
            ui_closed: Arc::new(AtomicBool::new(false)),
            host_locked: Arc::new(AtomicBool::new(false)),
            input_block_reason: Arc::new(Mutex::new(None)),
            stream_paused: Arc::new(AtomicBool::new(false)),
            clock_offset_us: Arc::new(AtomicI64::new(0)),
            incoming_clip: Arc::new(Mutex::new(None)),
            incoming_clip_png: Arc::new(Mutex::new(None)),
            outgoing_clip_png_slot: Arc::new((Mutex::new(None), tokio::sync::Notify::new())),
            remote_cursor: Arc::new(Mutex::new(RemoteCursorState::default())),
            ctrl_slot: Arc::new(Mutex::new(None)),
            dgram_slot: Arc::new(Mutex::new(None)),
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
    dgram_out_tx: Option<mpsc::UnboundedSender<DatagramMouseCmd>>,
    datagrams_enabled: bool,
    telemetry_meta: ViewerTelemetryMeta,
    telemetry_counters: Arc<ViewerTelemetryCounters>,
    session_stop: Arc<AtomicBool>,
    ctrl_send_task: tokio::task::JoinHandle<()>,
    ctrl_recv_task: tokio::task::JoinHandle<()>,
    dgram_send_task: Option<tokio::task::JoinHandle<()>>,
    dgram_recv_task: Option<tokio::task::JoinHandle<()>>,
    bulk_send_task: tokio::task::JoinHandle<()>,
    bulk_recv_task: tokio::task::JoinHandle<()>,
    ping_task: tokio::task::JoinHandle<()>,
    video_recv_task: tokio::task::JoinHandle<()>,
    decode_task: tokio::task::JoinHandle<()>,
}

impl SessionWorkers {
    fn abort_and_close(self, close_reason: &[u8]) {
        self.session_stop.store(true, Ordering::Release);
        self.conn_handle.close(CLOSE_CODE_NORMAL, close_reason);
        self.video_recv_task.abort();
        self.decode_task.abort();
        self.ping_task.abort();
        if let Some(ref t) = self.dgram_send_task {
            t.abort();
        }
        if let Some(ref t) = self.dgram_recv_task {
            t.abort();
        }
        self.bulk_send_task.abort();
        self.bulk_recv_task.abort();
        self.ctrl_send_task.abort();
        self.ctrl_recv_task.abort();
    }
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

async fn run_viewer_mouse_datagram_loop(
    tx: localdesk_transport::DatagramSender,
    mut rx: mpsc::UnboundedReceiver<DatagramMouseCmd>,
    ctrl_fallback: mpsc::UnboundedSender<ControlMsg>,
    stop: Arc<AtomicBool>,
) {
    const MOUSE_SETTLE_ECHO_DELAY: Duration = Duration::from_millis(18);
    let mut pending_settle: Option<(u32, f32, f32, tokio::time::Instant)> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let settle_sleep = tokio::time::sleep_until(
            pending_settle
                .map(|(_, _, _, deadline)| deadline)
                .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600)),
        );
        tokio::pin!(settle_sleep);

        tokio::select! {
            maybe_cmd = rx.recv() => {
                let Some(cmd) = maybe_cmd else { break; };
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match cmd {
                    DatagramMouseCmd::Move(x, y) => {
                        match tx.send_mouse_move(x, y) {
                            Ok(seq) => {
                                pending_settle = Some((
                                    seq,
                                    x,
                                    y,
                                    tokio::time::Instant::now() + MOUSE_SETTLE_ECHO_DELAY,
                                ));
                            }
                            Err(_) => {
                                pending_settle = None;
                                let _ = ctrl_fallback
                                    .send(ControlMsg::Input(InputEvent::MouseMoveAbs { x, y }));
                            }
                        }
                    }
                    DatagramMouseCmd::CancelSettle => {
                        // Cancel any pending 18ms datagram settle retransmit when the reliable
                        // control stream sends a newer pointer position or release_all so a lost
                        // datagram cannot warp the Host cursor backwards after a click/drag/wheel.
                        pending_settle = None;
                    }
                }
            }
            _ = &mut settle_sleep, if pending_settle.is_some() => {
                if let Some((seq, x, y, _)) = pending_settle.take() {
                    let _ = tx.resend_mouse_move(seq, x, y);
                }
            }
        }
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
    let dgram_tx = session.datagram_sender();
    let dgram_rx = session.datagram_receiver();
    let datagrams_enabled = dgram_tx.is_some();
    let bulk_tx = session.bulk_sender();
    let bulk_rx = session.bulk_receiver();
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

    let (dgram_out_tx, dgram_send_task) = if let Some(tx) = dgram_tx {
        let (dtx, drx) = mpsc::unbounded_channel::<DatagramMouseCmd>();
        let stop_dgram_tx = Arc::clone(&session_stop);
        let ctrl_fallback = ctrl_out_tx.clone();
        let task = tokio::spawn(run_viewer_mouse_datagram_loop(
            tx,
            drx,
            ctrl_fallback,
            stop_dgram_tx,
        ));
        (Some(dtx), Some(task))
    } else {
        (None, None)
    };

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
                    Ok(DatagramMsg::MouseMoveAbs { .. }) => {}
                    Err(_) => break,
                }
            }
        })
    });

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

    let stop_bulk_tx = Arc::clone(&session_stop);
    let out_png_slot = Arc::clone(&shared.outgoing_clip_png_slot);
    let bulk_send_task = tokio::spawn(async move {
        loop {
            if stop_bulk_tx.load(Ordering::Acquire) {
                break;
            }
            let maybe_png = out_png_slot.0.lock().ok().and_then(|mut g| g.take());
            if let Some(png) = maybe_png {
                let png_len = png.len();
                if let Err(err) = bulk_tx.send_bulk(&BulkMessage::ClipboardImagePng(png)).await {
                    warn!(bytes = png_len, error = %err, "viewer bulk clipboard image send failed");
                } else {
                    info!(bytes = png_len, direction = "viewer->host", "sent clipboard image sync");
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
    let in_png_slot = Arc::clone(&shared.incoming_clip_png);
    let latest_bulk_rx = Arc::clone(&shared.latest);
    let bulk_recv_task = tokio::spawn(async move {
        loop {
            if stop_bulk_rx.load(Ordering::Acquire) {
                break;
            }
            match bulk_rx.recv_bulk().await {
                Ok(BulkMessage::ClipboardImagePng(png)) => {
                    if let Ok(mut guard) = in_png_slot.lock() {
                        *guard = Some(png);
                    }
                    wake_viewer_latest(&latest_bulk_rx, false);
                }
                Err(err) => {
                    if stop_bulk_rx.load(Ordering::Acquire) {
                        break;
                    }
                    let msg = err.to_string();
                    if msg.contains("closed") || msg.contains("connection") || msg.contains("EOF") {
                        break;
                    }
                    warn!(error = %err, "ignored invalid viewer bulk stream");
                }
            }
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
                    apply_remote_cursor_pos(&cursor_ctrl_rx, &latest_ctrl_rx, x, y, visible);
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
                            warn!(
                                addr = %peer_addr,
                                reason = %why,
                                "remote host input injection blocked ({why}); run host as administrator (-RunLevel Highest) or switch away from elevated window"
                            );
                        } else {
                            info!("remote host input injection unblocked");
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

    let (video_pkt_tx, mut video_pkt_rx) = mpsc::channel::<EncodedPacket>(4);
    let stop_recv = Arc::clone(&session_stop);
    let counters_recv = Arc::clone(&telemetry_counters);
    let ctrl_pli_recv = ctrl_out_tx.clone();
    let video_recv_task = tokio::spawn(async move {
        let mut reorder = VideoReorderBuffer::new(VIDEO_STALL_TIMEOUT);
        let mut in_flight = tokio::task::JoinSet::<(u64, u64, Result<EncodedPacket>)>::new();
        let mut in_flight_cancels: Vec<(u64, tokio::sync::oneshot::Sender<()>)> =
            Vec::with_capacity(MAX_CONCURRENT_VIDEO_RECV);
        let mut min_idr_stream_id: Option<u64> = None;
        let mut accept_closed = false;

        loop {
            if stop_recv.load(Ordering::Acquire) || (accept_closed && in_flight.is_empty()) {
                break;
            }
            let stall_deadline = reorder.stall_deadline();
            let stall_sleep = tokio::time::sleep_until(
                stall_deadline
                    .map(tokio::time::Instant::from_std)
                    .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600)),
            );
            tokio::pin!(stall_sleep);
            let allow_accept = !accept_closed
                && in_flight.len() < MAX_CONCURRENT_VIDEO_RECV
                && (in_flight.len() + reorder.pending_len() < MAX_CONCURRENT_VIDEO_RECV
                    || reorder.pli_sent());

            tokio::select! {
                accepted = video_rx.accept_video_stream(),
                    if allow_accept => {
                    match accepted {
                        Ok(mut incoming) => {
                            let sid = incoming.stream_id();
                            let sidx = incoming.stream_index();
                            if min_idr_stream_id.is_some_and(|idr_sid| sid < idr_sid) {
                                incoming.stop(0);
                                counters_recv.seq_gap_dropped.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
                            in_flight_cancels.push((sid, cancel_tx));
                            in_flight.spawn(async move {
                                tokio::select! {
                                    res = incoming.read_frame() => (sid, sidx, res),
                                    _ = &mut cancel_rx => {
                                        incoming.stop(0);
                                        (sid, sidx, Err(anyhow!("video stream superseded by newer IDR")))
                                    }
                                }
                            });
                        }
                        Err(err) => {
                            debug!(error = %err, "video receive accept ended");
                            accept_closed = true;
                        }
                    }
                }
                Some(joined) = in_flight.join_next(), if !in_flight.is_empty() => {
                    let (sid, sidx, res) = match joined {
                        Ok(triple) => triple,
                        Err(err) => {
                            warn!(error = %err, "video receive stream task panicked");
                            continue;
                        }
                    };
                    in_flight_cancels.retain(|(id, _)| *id != sid);
                    match res {
                        Ok(pkt) => {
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
                                let mut kept = Vec::with_capacity(in_flight_cancels.len());
                                for (id, tx) in in_flight_cancels.drain(..) {
                                    if id < idr_sid {
                                        let _ = tx.send(());
                                    } else {
                                        kept.push((id, tx));
                                    }
                                }
                                in_flight_cancels = kept;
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
                        Err(err) => {
                            debug!(stream_id = sid, error = %err, "video stream read ended");
                        }
                    }
                }
                _ = &mut stall_sleep, if stall_deadline.is_some() => {
                    if reorder.poll_stall_pli(Instant::now()) {
                        warn!("video stream reorder stall >=500ms; requesting keyframe");
                        let _ = ctrl_pli_recv.send(ControlMsg::RequestKeyframe {
                            reason: "video reorder stall".to_string(),
                        });
                    }
                }
            }
        }
    });

    let latest_rx = Arc::clone(&shared.latest);
    let stop_rx = Arc::clone(&session_stop);
    let ui_closed_rx = Arc::clone(&shared.ui_closed);
    let ctrl_pli = ctrl_out_tx.clone();
    let counters_rx = Arc::clone(&telemetry_counters);
    let recycle_rx = Arc::clone(&shared.recycle_pool);
    let prefer_cuda_rx = Arc::clone(&shared.prefer_cuda_zero_copy);
    // Run synchronous FFmpeg/CUDA decode off Tokio worker threads so async QUIC
    // stream accepts keep draining without holding MAX_STREAMS credits or inflating recv_us.
    let decode_task = tokio::task::spawn_blocking(move || {
        let mut decoder = decoder;

        while let Some(pkt) = video_pkt_rx.blocking_recv() {
            if stop_rx.load(Ordering::Acquire) {
                break;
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

            let decode_start_us = unix_now_us();
            match decoder.decode_frame_with_timestamps(&pkt, prefer_cuda_rx.load(Ordering::Acquire)) {
                Ok((frame, ts)) => {
                    let cur_name = decoder.name();
                    if cur_name != decoder_name {
                        decoder_name = cur_name.to_string();
                        if let Ok(mut slot) = decoder_slot.lock() {
                            *slot = decoder_name.clone();
                        }
                    }
                    let overwritten = latest_rx.push((frame, ts, decode_start_us));
                    if let Some((old_frame, _, _)) = overwritten {
                        counters_rx.present_overwritten.fetch_add(1, Ordering::Relaxed);
                        if let Some(buf) = old_frame.into_recyclable_buffer() {
                            push_recycled_frame_buf(&recycle_rx, buf);
                        }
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
        dgram_out_tx,
        datagrams_enabled,
        telemetry_meta,
        telemetry_counters,
        session_stop,
        ctrl_send_task,
        ctrl_recv_task,
        dgram_send_task,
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
        if let Ok(mut slot) = shared.dgram_slot.lock() {
            *slot = workers.dgram_out_tx.clone();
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
        if let Ok(mut slot) = shared.dgram_slot.lock() {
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
        opts.alias.as_deref(),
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
    let initial_fullscreen = opts.fullscreen;
    let initial_osd = opts.osd;
    let init_w = info.stream_w;
    let init_h = info.stream_h;
    let shared_sdl = Arc::clone(&shared);
    let mut sdl_handle = tokio::task::spawn_blocking(move || {
        let res = run_sdl_loop(
            init_w,
            init_h,
            enable_input,
            initial_fullscreen,
            initial_osd,
            &shared_sdl,
        );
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

fn wake_viewer_latest(latest: &ViewerLatest, all: bool) {
    latest.notify(all);
}

#[derive(Debug)]
pub(crate) struct ReorderOutput {
    pub(crate) ready: Vec<EncodedPacket>,
    pub(crate) dropped: u64,
    pub(crate) supersede_below_stream_id: Option<u64>,
}

/// Short-window sequence reorder buffer for concurrent QUIC unidirectional frame streams.
///
/// Recovers brief out-of-order P-frame completions without requesting an IDR, triggers
/// a single PLI when a head-of-line gap persists past `stall_timeout`, and lets any newer
/// IDR supersede stalled older streams immediately.
#[derive(Debug)]
pub(crate) struct VideoReorderBuffer {
    awaiting_first_keyframe: bool,
    next_expected: Option<u64>,
    pending: BTreeMap<u64, (EncodedPacket, u64)>,
    stall_timeout: Duration,
    stall_since: Option<Instant>,
    pli_sent_for_stall: bool,
}

impl VideoReorderBuffer {
    pub(crate) fn new(stall_timeout: Duration) -> Self {
        Self {
            awaiting_first_keyframe: true,
            next_expected: None,
            pending: BTreeMap::new(),
            stall_timeout,
            stall_since: None,
            pli_sent_for_stall: false,
        }
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn pli_sent(&self) -> bool {
        self.pli_sent_for_stall
    }

    pub(crate) fn stall_deadline(&self) -> Option<Instant> {
        if self.pli_sent_for_stall || self.pending.is_empty() {
            return None;
        }
        self.stall_since.map(|since| since + self.stall_timeout)
    }

    pub(crate) fn poll_stall_pli(&mut self, now: Instant) -> bool {
        if !self.pli_sent_for_stall
            && !self.pending.is_empty()
            && self
                .stall_since
                .is_some_and(|since| now.duration_since(since) >= self.stall_timeout)
        {
            self.pli_sent_for_stall = true;
            true
        } else {
            false
        }
    }

    fn drain_contiguous_from(&mut self, mut start_idx: u64, out: &mut Vec<EncodedPacket>) -> u64 {
        while let Some((pkt, _)) = self.pending.remove(&start_idx) {
            out.push(pkt);
            start_idx = start_idx.saturating_add(1);
        }
        start_idx
    }

    fn refresh_stall_state(&mut self, now: Instant) {
        if self.pending.is_empty() {
            self.stall_since = None;
            self.pli_sent_for_stall = false;
        } else {
            self.stall_since = Some(now);
            self.pli_sent_for_stall = false;
        }
    }

    pub(crate) fn push(
        &mut self,
        pkt: EncodedPacket,
        stream_idx: u64,
        stream_id: u64,
        now: Instant,
    ) -> ReorderOutput {
        let is_keyframe = pkt.header.is_keyframe;

        if self.awaiting_first_keyframe {
            if is_keyframe {
                let mut dropped = 0u64;
                self.pending.retain(|&k, _| {
                    if k > stream_idx {
                        true
                    } else {
                        dropped = dropped.saturating_add(1);
                        false
                    }
                });
                let mut ready = vec![pkt];
                let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
                self.awaiting_first_keyframe = false;
                self.next_expected = Some(next);
                self.refresh_stall_state(now);
                return ReorderOutput {
                    ready,
                    dropped,
                    supersede_below_stream_id: (stream_idx > 0).then_some(stream_id),
                };
            }

            if self.pending.contains_key(&stream_idx) {
                return ReorderOutput {
                    ready: Vec::new(),
                    dropped: 1,
                    supersede_below_stream_id: None,
                };
            }

            self.pending.insert(stream_idx, (pkt, stream_id));
            if self.stall_since.is_none() {
                self.stall_since = Some(now);
                self.pli_sent_for_stall = false;
            }
            let mut dropped = 0u64;
            while self.pending.len() > MAX_REORDER_QUEUE {
                if self.pending.pop_first().is_some() {
                    dropped = dropped.saturating_add(1);
                }
            }
            return ReorderOutput {
                ready: Vec::new(),
                dropped,
                supersede_below_stream_id: None,
            };
        }

        let Some(expected) = self.next_expected else {
            self.next_expected = Some(stream_idx.saturating_add(1));
            return ReorderOutput {
                ready: vec![pkt],
                dropped: 0,
                supersede_below_stream_id: None,
            };
        };

        if stream_idx < expected {
            return ReorderOutput {
                ready: Vec::new(),
                dropped: 1,
                supersede_below_stream_id: None,
            };
        }

        if is_keyframe {
            let skipped = stream_idx.saturating_sub(expected);
            self.pending.retain(|&k, _| k > stream_idx);
            let mut ready = vec![pkt];
            let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
            self.next_expected = Some(next);
            self.refresh_stall_state(now);
            return ReorderOutput {
                ready,
                dropped: skipped,
                supersede_below_stream_id: Some(stream_id),
            };
        }

        if stream_idx == expected {
            let mut ready = vec![pkt];
            let next = self.drain_contiguous_from(stream_idx.saturating_add(1), &mut ready);
            self.next_expected = Some(next);
            self.refresh_stall_state(now);
            return ReorderOutput {
                ready,
                dropped: 0,
                supersede_below_stream_id: None,
            };
        }

        if self.pending.contains_key(&stream_idx) {
            return ReorderOutput {
                ready: Vec::new(),
                dropped: 1,
                supersede_below_stream_id: None,
            };
        }

        self.pending.insert(stream_idx, (pkt, stream_id));
        if self.stall_since.is_none() {
            self.stall_since = Some(now);
            self.pli_sent_for_stall = false;
        }

        if self.pli_sent_for_stall {
            let mut dropped = 0u64;
            while self.pending.len() > MAX_REORDER_QUEUE {
                if self.pending.pop_first().is_some() {
                    dropped = dropped.saturating_add(1);
                }
            }
            return ReorderOutput {
                ready: Vec::new(),
                dropped,
                supersede_below_stream_id: None,
            };
        }

        if self.pending.len() >= MAX_REORDER_QUEUE {
            if let Some(&min_idx) = self.pending.keys().next() {
                let skipped = min_idx.saturating_sub(expected);
                let mut ready = Vec::new();
                let next = self.drain_contiguous_from(min_idx, &mut ready);
                self.next_expected = Some(next);
                self.refresh_stall_state(now);
                return ReorderOutput {
                    ready,
                    dropped: skipped,
                    supersede_below_stream_id: None,
                };
            }
        }

        ReorderOutput {
            ready: Vec::new(),
            dropped: 0,
            supersede_below_stream_id: None,
        }
    }
}

fn normalize_cursor_pos(x: f32, y: f32) -> Option<(f32, f32)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeqObserve {
    Accept { gap_dropped: u64 },
    StaleOutOfOrder,
}

#[cfg(test)]
#[derive(Default, Debug)]
pub(crate) struct VideoSeqTracker {
    max_seq: Option<u64>,
}

#[cfg(test)]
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
    latest: LatestFrameSlot,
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
                let popped = latest.wait_and_take_frame(&closed, Duration::from_millis(50))?;
                if let Some((frame, mut ts, decode_start_us)) = popped {
                    let fw = frame.width();
                    let fh = frame.height();
                    if fw != stream_w || fh != stream_h {
                        info!(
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

#[derive(Clone, Debug)]
pub struct BenchRemoteOptions {
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub token: Option<String>,
    pub duration_secs: u64,
    pub cursor_probes: usize,
    pub mtp_probes: usize,
    pub headless: bool,
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatchColor {
    Green,
    Magenta,
    Other,
}

pub(crate) fn classify_rgb_patch(r: u64, g: u64, b: u64) -> PatchColor {
    if g > 180 && r < 80 && b < 80 {
        PatchColor::Green
    } else if r > 180 && b > 180 && g < 80 {
        PatchColor::Magenta
    } else {
        PatchColor::Other
    }
}

pub(crate) fn classify_yuv_patch(y: u64, u: u64, v: u64) -> PatchColor {
    if u < 100 && v < 100 && y > 90 {
        PatchColor::Green
    } else if u > 155 && v > 155 {
        PatchColor::Magenta
    } else {
        PatchColor::Other
    }
}

/// Samples a centered 64x64 patch to detect Green/Magenta stimulus flips.
pub(crate) fn classify_center_patch(frame: &RawFrame) -> PatchColor {
    let w = frame.width as usize;
    let h = frame.height as usize;
    if w < 16 || h < 16 {
        return PatchColor::Other;
    }
    let rx = (w / 2).saturating_sub(32)..((w / 2) + 32).min(w);
    let ry = (h / 2).saturating_sub(32)..((h / 2) + 32).min(h);
    let step = 4usize;

    match frame.format {
        PixelFormat::Bgra => {
            let stride = frame.stride as usize;
            let (mut sum_r, mut sum_g, mut sum_b, mut n) = (0u64, 0u64, 0u64, 0u64);
            for y in ry.step_by(step) {
                let row = y.saturating_mul(stride);
                for x in rx.clone().step_by(step) {
                    let off = row + x * 4;
                    if off + 2 >= frame.data.len() {
                        continue;
                    }
                    sum_b += u64::from(frame.data[off]);
                    sum_g += u64::from(frame.data[off + 1]);
                    sum_r += u64::from(frame.data[off + 2]);
                    n += 1;
                }
            }
            if n == 0 {
                return PatchColor::Other;
            }
            classify_rgb_patch(sum_r / n, sum_g / n, sum_b / n)
        }
        PixelFormat::I420 => {
            let y_plane_len = w.saturating_mul(h);
            let uv_w = w / 2;
            let uv_h = h / 2;
            let uv_plane_len = uv_w.saturating_mul(uv_h);
            if frame.data.len() < y_plane_len + uv_plane_len * 2 || uv_w == 0 || uv_h == 0 {
                return PatchColor::Other;
            }
            let (mut sum_y, mut sum_u, mut sum_v, mut n) = (0u64, 0u64, 0u64, 0u64);
            for y in ry.step_by(step) {
                for x in rx.clone().step_by(step) {
                    let yi = y * w + x;
                    let uvi = (y / 2) * uv_w + (x / 2);
                    sum_y += u64::from(frame.data[yi]);
                    sum_u += u64::from(frame.data[y_plane_len + uvi]);
                    sum_v += u64::from(frame.data[y_plane_len + uv_plane_len + uvi]);
                    n += 1;
                }
            }
            if n == 0 {
                return PatchColor::Other;
            }
            classify_yuv_patch(sum_y / n, sum_u / n, sum_v / n)
        }
        PixelFormat::Nv12 => {
            let y_plane_len = w.saturating_mul(h);
            let uv_h = h / 2;
            if frame.data.len() < y_plane_len + w.saturating_mul(uv_h) || w < 2 || uv_h == 0 {
                return PatchColor::Other;
            }
            let (mut sum_y, mut sum_u, mut sum_v, mut n) = (0u64, 0u64, 0u64, 0u64);
            for y in ry.step_by(step) {
                for x in rx.clone().step_by(step) {
                    let yi = y * w + x;
                    let uvi = y_plane_len + (y / 2) * w + (x & !1);
                    if uvi + 1 >= frame.data.len() {
                        continue;
                    }
                    sum_y += u64::from(frame.data[yi]);
                    sum_u += u64::from(frame.data[uvi]);
                    sum_v += u64::from(frame.data[uvi + 1]);
                    n += 1;
                }
            }
            if n == 0 {
                return PatchColor::Other;
            }
            classify_yuv_patch(sum_y / n, sum_u / n, sum_v / n)
        }
        _ => PatchColor::Other,
    }
}

pub(crate) fn percentile_ms(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct LatencyPercentiles {
    pub count: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl LatencyPercentiles {
    fn from_samples(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        Some(Self {
            count: sorted.len(),
            p50_ms: percentile_ms(&sorted, 0.50),
            p95_ms: percentile_ms(&sorted, 0.95),
            p99_ms: percentile_ms(&sorted, 0.99),
            max_ms: *sorted.last().unwrap_or(&0.0),
        })
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SmoothnessSummary {
    pub frames: usize,
    pub duration_secs: f64,
    pub avg_fps: f64,
    pub fps_5pct_low: f64,
    pub fps_1pct_low: f64,
    pub dt_p50_ms: f64,
    pub dt_p95_ms: f64,
    pub dt_p99_ms: f64,
    pub dt_max_ms: f64,
    pub jitter_p50_ms: f64,
    pub jitter_p95_ms: f64,
    pub jitter_max_ms: f64,
    pub stutter_gt25_pct: f64,
    pub stutter_gt33_pct: f64,
    pub stutter_gt50_pct: f64,
}

pub(crate) fn summarize_smoothness(dt_ms: &[f64], duration_secs: f64) -> SmoothnessSummary {
    let frames = dt_ms.len().saturating_add(1);
    let dur = duration_secs.max(0.001);
    let avg_fps = frames as f64 / dur;
    if dt_ms.is_empty() {
        return SmoothnessSummary {
            frames,
            duration_secs: dur,
            avg_fps,
            fps_5pct_low: 0.0,
            fps_1pct_low: 0.0,
            dt_p50_ms: 0.0,
            dt_p95_ms: 0.0,
            dt_p99_ms: 0.0,
            dt_max_ms: 0.0,
            jitter_p50_ms: 0.0,
            jitter_p95_ms: 0.0,
            jitter_max_ms: 0.0,
            stutter_gt25_pct: 0.0,
            stutter_gt33_pct: 0.0,
            stutter_gt50_pct: 0.0,
        };
    }

    let mut sorted_dt = dt_ms.to_vec();
    sorted_dt.sort_by(|a, b| a.total_cmp(b));
    let dt_p50 = percentile_ms(&sorted_dt, 0.50);
    let dt_p95 = percentile_ms(&sorted_dt, 0.95);
    let dt_p99 = percentile_ms(&sorted_dt, 0.99);
    let dt_max = *sorted_dt.last().unwrap_or(&0.0);

    let mut jitters: Vec<f64> = dt_ms.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
    jitters.sort_by(|a, b| a.total_cmp(b));
    let jit_p50 = percentile_ms(&jitters, 0.50);
    let jit_p95 = percentile_ms(&jitters, 0.95);
    let jit_max = *jitters.last().unwrap_or(&0.0);

    let n = dt_ms.len() as f64;
    let gt25 = dt_ms.iter().filter(|&&d| d > 25.0).count() as f64 * 100.0 / n;
    let gt33 = dt_ms.iter().filter(|&&d| d > 33.33).count() as f64 * 100.0 / n;
    let gt50 = dt_ms.iter().filter(|&&d| d > 50.0).count() as f64 * 100.0 / n;

    SmoothnessSummary {
        frames,
        duration_secs: dur,
        avg_fps,
        fps_5pct_low: if dt_p95 > 0.0 { 1000.0 / dt_p95 } else { 0.0 },
        fps_1pct_low: if dt_p99 > 0.0 { 1000.0 / dt_p99 } else { 0.0 },
        dt_p50_ms: dt_p50,
        dt_p95_ms: dt_p95,
        dt_p99_ms: dt_p99,
        dt_max_ms: dt_max,
        jitter_p50_ms: jit_p50,
        jitter_p95_ms: jit_p95,
        jitter_max_ms: jit_max,
        stutter_gt25_pct: gt25,
        stutter_gt33_pct: gt33,
        stutter_gt50_pct: gt50,
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct StagePercentilesReport {
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
}

impl From<StageSummary> for StagePercentilesReport {
    fn from(s: StageSummary) -> Self {
        Self {
            p50_ms: s.p50_ms,
            p95_ms: s.p95_ms,
            p99_ms: s.p99_ms,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct MtpStageBreakdown {
    input_to_cap: Option<LatencyPercentiles>,
    cap_to_enc: Option<LatencyPercentiles>,
    enc_to_send: Option<LatencyPercentiles>,
    net: Option<LatencyPercentiles>,
    dec: Option<LatencyPercentiles>,
    prs: Option<LatencyPercentiles>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct BenchRemoteReport {
    host_name: String,
    peer: String,
    resolution: String,
    chroma: String,
    encoder: String,
    decoder: String,
    datagrams_enabled: bool,
    mode: String,
    video_driver: String,
    renderer: String,
    cursor_rtt: Option<LatencyPercentiles>,
    cursor_timeouts: usize,
    motion_to_photon: Option<LatencyPercentiles>,
    mtp_breakdown: Option<MtpStageBreakdown>,
    mtp_timeouts: usize,
    mtp_skipped_reason: Option<String>,
    smoothness: SmoothnessSummary,
    encode_ms: Option<StagePercentilesReport>,
    net_ms: Option<StagePercentilesReport>,
    decode_ms: Option<StagePercentilesReport>,
    decode_queue_ms: Option<StagePercentilesReport>,
    decode_exec_ms: Option<StagePercentilesReport>,
    present_ms: Option<StagePercentilesReport>,
    total_ms: Option<StagePercentilesReport>,
    active_jitter_ms: Option<StagePercentilesReport>,
    frames_received: u64,
    queue_overwrites: u64,
    seq_gap_dropped: u64,
    decode_errors: u64,
    quic_rtt_ms: f64,
    quic_min_rtt_ms: f64,
    quic_loss_pct: f64,
    quic_congestion_events: u64,
    ping_min_rtt_ms: Option<f64>,
    clock_offset_us: i64,
}

fn pop_bench_frame(
    latest: &ViewerLatest,
    closed: &AtomicBool,
    wait: Duration,
) -> Result<Option<(DecodedFrame, FrameTimestamps, u64)>> {
    latest.wait_and_take_frame(closed, wait)
}

fn drain_bench_frames_until<F>(
    deadline: Instant,
    wait: Duration,
    latest: &ViewerLatest,
    closed: &AtomicBool,
    event_pump: &mut Option<sdl2::EventPump>,
    mut on_frame: F,
) -> Result<()>
where
    F: FnMut(DecodedFrame, FrameTimestamps, u64) -> Result<()>,
{
    while Instant::now() < deadline {
        if let Some(ep) = event_pump.as_mut() {
            for ev in ep.poll_iter() {
                if matches!(ev, Event::Quit { .. }) {
                    bail!("benchmark window closed by user");
                }
            }
        }
        if let Some((frame, ts, decode_start_us)) = pop_bench_frame(latest, closed, wait)? {
            on_frame(frame, ts, decode_start_us)?;
        } else if closed.load(Ordering::Acquire) {
            break;
        }
    }
    Ok(())
}

fn bench_cursor_snapshot(remote_cursor: &Mutex<RemoteCursorState>) -> (u64, Option<(f32, f32)>) {
    remote_cursor
        .lock()
        .map(|g| (g.pos_version, g.pos))
        .unwrap_or((0, None))
}

#[allow(clippy::too_many_arguments)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewerRenderPref {
    Auto,
    CudaGl,
    Sdl,
}

fn parse_viewer_render_pref(val: Option<&str>) -> ViewerRenderPref {
    match val.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("sdl" | "canvas" | "software") => ViewerRenderPref::Sdl,
        Some("cuda_gl" | "cudagl" | "gl" | "opengl") => ViewerRenderPref::CudaGl,
        _ => ViewerRenderPref::Auto,
    }
}

enum ViewerDisplay {
    Sdl(sdl2::render::Canvas<sdl2::video::Window>),
    #[cfg(target_os = "linux")]
    CudaGl(CudaGlPresenter),
}

impl ViewerDisplay {
    fn open(
        video: &sdl2::VideoSubsystem,
        title: &str,
        win_w: u32,
        win_h: u32,
        fullscreen: bool,
    ) -> Result<(Self, String, String)> {
        let vdrv = video.current_video_driver().to_string();
        let pref = parse_viewer_render_pref(
            std::env::var("LOCALDESK_VIEWER_RENDER").ok().as_deref(),
        );
        let _ = pref;
        #[cfg(target_os = "linux")]
        if pref != ViewerRenderPref::Sdl {
            match CudaGlPresenter::new(video, title, win_w, win_h, fullscreen) {
                Ok(gl) => return Ok((Self::CudaGl(gl), vdrv, "cuda-gl".to_string())),
                Err(err) => {
                    warn!(error = %err, "CUDA-GL presenter unavailable; falling back to SDL2 Canvas");
                }
            }
        }
        let mut builder = video.window(title, win_w, win_h);
        builder.position_centered().resizable().allow_highdpi();
        let window = builder.build().context("create SDL2 window")?;
        let mut canvas = window
            .into_canvas()
            .accelerated()
            .build()
            .context("create SDL2 accelerated canvas")?;
        if fullscreen {
            if let Err(err) = canvas
                .window_mut()
                .set_fullscreen(sdl2::video::FullscreenType::Desktop)
            {
                warn!(error = %err, "failed to enable initial borderless fullscreen");
            }
        }
        let rname = canvas.info().name.to_string();
        Ok((Self::Sdl(canvas), vdrv, rname))
    }

    fn window(&self) -> &sdl2::video::Window {
        match self {
            Self::Sdl(c) => c.window(),
            #[cfg(target_os = "linux")]
            Self::CudaGl(gl) => gl.window(),
        }
    }

    fn window_mut(&mut self) -> &mut sdl2::video::Window {
        match self {
            Self::Sdl(c) => c.window_mut(),
            #[cfg(target_os = "linux")]
            Self::CudaGl(gl) => gl.window_mut(),
        }
    }

    fn is_cuda_gl(&self) -> bool {
        match self {
            Self::Sdl(_) => false,
            #[cfg(target_os = "linux")]
            Self::CudaGl(_) => true,
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn classify_decoded_patch(display: Option<&ViewerDisplay>, frame: &DecodedFrame) -> PatchColor {
    match frame {
        DecodedFrame::Cpu(raw) => classify_center_patch(raw),
        #[cfg(target_os = "linux")]
        DecodedFrame::Cuda(cuda) => {
            let Some(ViewerDisplay::CudaGl(gl)) = display else {
                return PatchColor::Other;
            };
            gl.sample_cuda_center_rgb(cuda)
                .map(|(r, g, b)| classify_rgb_patch(u64::from(r), u64::from(g), u64::from(b)))
                .unwrap_or(PatchColor::Other)
        }
    }
}

pub async fn run_bench_remote(opts: BenchRemoteOptions) -> Result<()> {
    let _ = tokio::task::spawn_blocking(localdesk_media::prewarm_hw_decoder).await;

    let (session, welcome) = connect_client_session(
        opts.addr,
        opts.fingerprint.as_deref(),
        opts.token.as_deref(),
        None,
        false,
        true,
        "localdesk-bench",
    )
    .await?;

    let info = parse_welcome_info(welcome, "video")?;
    let decoder = FfmpegH264Decoder::new_for_codec(info.host_codec)
        .with_context(|| format!("create {:?} decoder", info.host_codec))?;
    let shared = Arc::new(ViewerUiShared::new(
        info.host_name.clone(),
        info.encoder_label.clone(),
    ));
    let workers = spawn_session_workers(session, &info, decoder, opts.addr, &shared, true);
    let ctrl_tx = workers.ctrl_out_tx.clone();
    let dgram_tx = workers.dgram_out_tx.clone();
    let datagrams_enabled = workers.datagrams_enabled;
    let conn_handle = workers.conn_handle.clone();
    let counters = Arc::clone(&workers.telemetry_counters);
    let meta = workers.telemetry_meta.clone();
    let shared_run = Arc::clone(&shared);
    let opts_run = opts.clone();

    let report = tokio::task::spawn_blocking(move || -> Result<BenchRemoteReport> {
        let mut recorder = ViewerTelemetryRecorder::new(
            1,
            if opts_run.headless { "bench-headless" } else { "bench-sdl" },
            meta.clone(),
            conn_handle.clone(),
            Arc::clone(&counters),
            Arc::clone(&shared_run.clock_offset_us),
        );

        let res = (|| -> Result<BenchRemoteReport> {
            let sdl_state = if !opts_run.headless {
                let sdl = sdl2::init().map_err(|e| anyhow!("sdl2::init: {e}"))?;
                for &(key, val) in viewer_sdl_hints() {
                    let _ = sdl2::hint::set(key, val);
                }
                let video = sdl.video().map_err(|e| anyhow!("sdl2 video: {e}"))?;
                let (win_w, win_h) = fit_window_size(info.stream_w, info.stream_h, 1280, 720);
                let bench_title = format!(
                    "LocalDesk Bench | {} ({}x{})",
                    info.host_name, info.stream_w, info.stream_h
                );
                let (display, vdrv, rname) =
                    ViewerDisplay::open(&video, &bench_title, win_w, win_h, false)?;
                shared_run
                    .prefer_cuda_zero_copy
                    .store(display.is_cuda_gl(), Ordering::Release);
                let event_pump = sdl.event_pump().map_err(|e| anyhow!("sdl2 event_pump: {e}"))?;
                Some((sdl, video, display, event_pump, vdrv, rname))
            } else {
                None
            };

            let (video_driver, renderer_name) = sdl_state
                .as_ref()
                .map(|(_, _, _, _, vd, rn)| (vd.clone(), rn.clone()))
                .unwrap_or_else(|| ("headless".to_string(), "none".to_string()));

            let (mut display_opt, mut event_pump_opt) = match sdl_state {
                Some((_sdl, _video, d, ep, _, _)) => (Some(d), Some(ep)),
                None => (None, None),
            };
            let texture_creator = match display_opt.as_ref() {
                Some(ViewerDisplay::Sdl(c)) => Some(c.texture_creator()),
                _ => None,
            };
            let mut tex_w = info.stream_w.max(16);
            let mut tex_h = info.stream_h.max(16);
            let mut tex_format = PixelFormat::I420;
            let mut texture_opt = match texture_creator.as_ref() {
                Some(tc) => Some(
                    tc.create_texture_streaming(PixelFormatEnum::IYUV, tex_w, tex_h)
                        .context("create bench SDL2 streaming texture")?,
                ),
                None => None,
            };
            let mut stream_w = info.stream_w;
            let mut stream_h = info.stream_h;
            let last_patch_color = std::cell::Cell::new(None::<PatchColor>);

            let mut handle_frame = |frame: DecodedFrame, mut ts: FrameTimestamps| -> Result<FrameTimestamps> {
                stream_w = frame.width();
                stream_h = frame.height();
                let color = classify_decoded_patch(display_opt.as_ref(), &frame);
                last_patch_color.set(Some(color));
                match (display_opt.as_mut(), &frame) {
                    (Some(ViewerDisplay::Sdl(c)), DecodedFrame::Cpu(raw)) => {
                        if let (Some(tc), Some(tex)) =
                            (texture_creator.as_ref(), texture_opt.as_mut())
                        {
                            let _ = present_frame(
                                c,
                                tc,
                                tex,
                                &mut tex_w,
                                &mut tex_h,
                                &mut tex_format,
                                raw,
                                None,
                                None,
                            )?;
                        }
                    }
                    #[cfg(target_os = "linux")]
                    (Some(ViewerDisplay::CudaGl(gl)), DecodedFrame::Cuda(cuda)) => {
                        gl.present_cuda(cuda, None, None)?;
                    }
                    #[cfg(target_os = "linux")]
                    (Some(ViewerDisplay::CudaGl(gl)), DecodedFrame::Cpu(raw)) => {
                        gl.present_cpu(raw, None, None)?;
                    }
                    (None, _) => {}
                    #[cfg(target_os = "linux")]
                    (Some(ViewerDisplay::Sdl(_)), DecodedFrame::Cuda(_)) => {}
                }
                ts.present_us = unix_now_us();
                if let Some(buf) = frame.into_recyclable_buffer() {
                    push_recycled_frame_buf(&shared_run.recycle_pool, buf);
                }
                Ok(ts)
            };

            // Warmup: wait for first frame and initial clock sync.
            let warmup_deadline = Instant::now() + Duration::from_secs(3);
            let mut got_first = false;
            while Instant::now() < warmup_deadline && !got_first {
                if shared_run.ui_closed.load(Ordering::Acquire) {
                    bail!("session closed during warmup");
                }
                drain_bench_frames_until(
                    Instant::now() + Duration::from_millis(20),
                    Duration::from_millis(20),
                    &shared_run.latest,
                    &shared_run.ui_closed,
                    &mut event_pump_opt,
                    |frame, ts, _| {
                        let _ = handle_frame(frame, ts)?;
                        got_first = true;
                        Ok(())
                    },
                )?;
            }
            if !got_first {
                bail!("timed out waiting for initial frame from host");
            }
            drain_bench_frames_until(
                Instant::now() + Duration::from_millis(500),
                Duration::from_millis(10),
                &shared_run.latest,
                &shared_run.ui_closed,
                &mut event_pump_opt,
                |frame, ts, _| {
                    let _ = handle_frame(frame, ts)?;
                    Ok(())
                },
            )?;

            let send_probe_move = |x: f32, y: f32| {
                if let Some(ref tx) = dgram_tx {
                    if tx.send(DatagramMouseCmd::Move(x, y)).is_ok() {
                        return;
                    }
                }
                let _ = ctrl_tx.send(ControlMsg::Input(InputEvent::MouseMoveAbs { x, y }));
            };

            // Phase A: Cursor-RTT (single-machine monotonic clock).
            send_probe_move(0.25, 0.70);
            drain_bench_frames_until(
                Instant::now() + Duration::from_millis(120),
                Duration::from_millis(5),
                &shared_run.latest,
                &shared_run.ui_closed,
                &mut event_pump_opt,
                |frame, ts, _| {
                    let _ = handle_frame(frame, ts)?;
                    Ok(())
                },
            )?;

            let mut cursor_rtts = Vec::with_capacity(opts_run.cursor_probes);
            let mut cursor_timeouts = 0usize;
            for i in 0..opts_run.cursor_probes {
                let target_x = if i % 2 == 0 { 0.35 } else { 0.45 };
                let (before_ver, _) = bench_cursor_snapshot(&shared_run.remote_cursor);
                let t_send = Instant::now();
                send_probe_move(target_x, 0.70);
                let probe_deadline = t_send + Duration::from_millis(500);
                let mut matched = false;
                while Instant::now() < probe_deadline {
                    if let Some(ep) = event_pump_opt.as_mut() {
                        for ev in ep.poll_iter() {
                            if matches!(ev, Event::Quit { .. }) {
                                bail!("benchmark window closed by user");
                            }
                        }
                    }
                    if let Some((frame, ts, _)) = pop_bench_frame(
                        &shared_run.latest,
                        &shared_run.ui_closed,
                        Duration::from_millis(1),
                    )? {
                        let _ = handle_frame(frame, ts)?;
                    }
                    let (ver, pos) = bench_cursor_snapshot(&shared_run.remote_cursor);
                    if ver > before_ver
                        && pos.is_some_and(|(px, _)| (px - target_x).abs() < 0.05)
                    {
                        cursor_rtts.push(t_send.elapsed().as_secs_f64() * 1000.0);
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    cursor_timeouts += 1;
                }
                drain_bench_frames_until(
                    t_send + Duration::from_millis(50),
                    Duration::from_millis(2),
                    &shared_run.latest,
                    &shared_run.ui_closed,
                    &mut event_pump_opt,
                    |frame, ts, _| {
                        let _ = handle_frame(frame, ts)?;
                        Ok(())
                    },
                )?;
            }

            // Phase B: Motion-to-Photon via center Green/Magenta patch detection.
            let mut stimulus_detected = last_patch_color.get() == Some(PatchColor::Green);
            if !stimulus_detected {
                send_probe_move(0.35, 0.50);
                let detect_deadline = Instant::now() + Duration::from_millis(1500);
                while Instant::now() < detect_deadline && !stimulus_detected {
                    drain_bench_frames_until(
                        Instant::now() + Duration::from_millis(15),
                        Duration::from_millis(10),
                        &shared_run.latest,
                        &shared_run.ui_closed,
                        &mut event_pump_opt,
                        |frame, ts, _| {
                            let _ = handle_frame(frame, ts)?;
                            if last_patch_color.get() == Some(PatchColor::Green) {
                                stimulus_detected = true;
                            }
                            Ok(())
                        },
                    )?;
                }
            }

            let mut mtp_samples = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_in_to_cap = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_cap_to_enc = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_enc_to_send = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_net = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_dec = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_prs = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_timeouts = 0usize;
            let mtp_skipped_reason = if !stimulus_detected && opts_run.mtp_probes > 0 {
                Some("Windows stimulus patch (Green) not detected at screen center".to_string())
            } else {
                None
            };

            if stimulus_detected && opts_run.mtp_probes > 0 {
                for i in 0..opts_run.mtp_probes {
                    let (target_x, expected) = if i % 2 == 0 {
                        (0.65f32, PatchColor::Magenta)
                    } else {
                        (0.35f32, PatchColor::Green)
                    };
                    while let Some((frame, ts, _)) =
                        pop_bench_frame(&shared_run.latest, &shared_run.ui_closed, Duration::ZERO)?
                    {
                        let _ = handle_frame(frame, ts)?;
                    }
                    let t_send = Instant::now();
                    let t_send_us = unix_now_us();
                    send_probe_move(target_x, 0.50);
                    let mtp_deadline = t_send + Duration::from_millis(600);
                    let mut flipped = false;
                    while Instant::now() < mtp_deadline {
                        if let Some(ep) = event_pump_opt.as_mut() {
                            for ev in ep.poll_iter() {
                                if matches!(ev, Event::Quit { .. }) {
                                    bail!("benchmark window closed by user");
                                }
                            }
                        }
                        if let Some((frame, ts, _)) = pop_bench_frame(
                            &shared_run.latest,
                            &shared_run.ui_closed,
                            Duration::from_millis(1),
                        )? {
                            let ts_done = handle_frame(frame, ts)?;
                            if last_patch_color.get() == Some(expected) {
                                mtp_samples.push(t_send.elapsed().as_secs_f64() * 1000.0);
                                let off_us = shared_run.clock_offset_us.load(Ordering::Acquire);
                                let cap_in_client = (ts_done.capture_us as i128) - (off_us as i128);
                                let send_in_client = (ts_done.send_us as i128) - (off_us as i128);
                                mtp_in_to_cap.push(
                                    ((cap_in_client - (t_send_us as i128)) as f64 / 1000.0)
                                        .clamp(-50.0, 500.0),
                                );
                                mtp_cap_to_enc.push(
                                    ts_done.encode_done_us.saturating_sub(ts_done.capture_us)
                                        as f64
                                        / 1000.0,
                                );
                                mtp_enc_to_send.push(
                                    ts_done.send_us.saturating_sub(ts_done.encode_done_us) as f64
                                        / 1000.0,
                                );
                                mtp_net.push(
                                    (((ts_done.recv_us as i128) - send_in_client) as f64 / 1000.0)
                                        .clamp(-50.0, 500.0),
                                );
                                mtp_dec.push(
                                    ts_done.decode_done_us.saturating_sub(ts_done.recv_us) as f64
                                        / 1000.0,
                                );
                                mtp_prs.push(
                                    ts_done.present_us.saturating_sub(ts_done.decode_done_us) as f64
                                        / 1000.0,
                                );
                                flipped = true;
                                break;
                            }
                        }
                    }
                    if !flipped {
                        mtp_timeouts += 1;
                    }
                    drain_bench_frames_until(
                        t_send + Duration::from_millis(120),
                        Duration::from_millis(2),
                        &shared_run.latest,
                        &shared_run.ui_closed,
                        &mut event_pump_opt,
                        |frame, ts, _| {
                            let _ = handle_frame(frame, ts)?;
                            Ok(())
                        },
                    )?;
                }
            }

            // Phase C: Sustained 60 Hz animation smoothness.
            send_probe_move(0.50, 0.20);
            drain_bench_frames_until(
                Instant::now() + Duration::from_millis(600),
                Duration::from_millis(4),
                &shared_run.latest,
                &shared_run.ui_closed,
                &mut event_pump_opt,
                |frame, ts, _| {
                    let _ = handle_frame(frame, ts)?;
                    Ok(())
                },
            )?;

            let c0 = counters.snapshot();
            let q0 = conn_handle.stats();
            let phase_c_start = Instant::now();
            let phase_c_end = phase_c_start + Duration::from_secs(opts_run.duration_secs.max(1));
            let mut stats = LatencyStats::new(4096);
            let mut dt_ms = Vec::with_capacity((opts_run.duration_secs as usize) * 65);
            let mut last_present_at: Option<Instant> = None;

            drain_bench_frames_until(
                phase_c_end,
                Duration::from_millis(2),
                &shared_run.latest,
                &shared_run.ui_closed,
                &mut event_pump_opt,
                |frame, ts, decode_start_us| {
                    let ts_done = handle_frame(frame, ts)?;
                    let now_inst = Instant::now();
                    if let Some(prev) = last_present_at.replace(now_inst) {
                        dt_ms.push(now_inst.duration_since(prev).as_secs_f64() * 1000.0);
                    }
                    let offset = shared_run.clock_offset_us.load(Ordering::Acquire);
                    stats.push_timestamps_with_decode_start(ts_done, offset, decode_start_us);
                    recorder.record_presented(ts_done, offset, decode_start_us);
                    recorder.maybe_emit_interval();
                    if shared_run.ui_closed.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    Ok(())
                },
            )?;

            let phase_c_elapsed = phase_c_start.elapsed().as_secs_f64();
            let c1 = counters.snapshot();
            let q1 = conn_handle.stats();
            let stage_report = stats.report();

            let sent_delta = q1.sent_packets.saturating_sub(q0.sent_packets);
            let lost_delta = q1.lost_packets.saturating_sub(q0.lost_packets);
            let quic_loss_pct = if sent_delta > 0 {
                lost_delta as f64 * 100.0 / sent_delta as f64
            } else {
                0.0
            };
            let ping_raw = counters.ping_min_rtt_us.load(Ordering::Acquire);

            let mtp_breakdown = if !mtp_samples.is_empty() {
                Some(MtpStageBreakdown {
                    input_to_cap: LatencyPercentiles::from_samples(&mtp_in_to_cap),
                    cap_to_enc: LatencyPercentiles::from_samples(&mtp_cap_to_enc),
                    enc_to_send: LatencyPercentiles::from_samples(&mtp_enc_to_send),
                    net: LatencyPercentiles::from_samples(&mtp_net),
                    dec: LatencyPercentiles::from_samples(&mtp_dec),
                    prs: LatencyPercentiles::from_samples(&mtp_prs),
                })
            } else {
                None
            };

            Ok(BenchRemoteReport {
                host_name: info.host_name.clone(),
                peer: opts_run.addr.to_string(),
                resolution: format!("{stream_w}x{stream_h}"),
                chroma: chroma_tag(meta.chroma).to_string(),
                encoder: meta.encoder.clone(),
                decoder: meta.decoder.lock().map(|g| g.clone()).unwrap_or_default(),
                datagrams_enabled,
                mode: if opts_run.headless {
                    "headless".to_string()
                } else {
                    "sdl".to_string()
                },
                video_driver,
                renderer: renderer_name,
                cursor_rtt: LatencyPercentiles::from_samples(&cursor_rtts),
                cursor_timeouts,
                motion_to_photon: LatencyPercentiles::from_samples(&mtp_samples),
                mtp_breakdown,
                mtp_timeouts,
                mtp_skipped_reason,
                smoothness: summarize_smoothness(&dt_ms, phase_c_elapsed),
                encode_ms: stage_report.as_ref().map(|r| r.encode.into()),
                net_ms: stage_report.as_ref().map(|r| r.net.into()),
                decode_ms: stage_report.as_ref().map(|r| r.decode.into()),
                decode_queue_ms: stage_report.as_ref().map(|r| r.decode_queue.into()),
                decode_exec_ms: stage_report.as_ref().map(|r| r.decode_exec.into()),
                present_ms: stage_report.as_ref().map(|r| r.present.into()),
                total_ms: stage_report.as_ref().map(|r| r.total.into()),
                active_jitter_ms: stage_report
                    .as_ref()
                    .and_then(|r| r.active_jitter)
                    .map(Into::into),
                frames_received: c1.frames_received.saturating_sub(c0.frames_received),
                queue_overwrites: c1.present_overwritten.saturating_sub(c0.present_overwritten),
                seq_gap_dropped: c1.seq_gap_dropped.saturating_sub(c0.seq_gap_dropped),
                decode_errors: c1.decode_errors.saturating_sub(c0.decode_errors),
                quic_rtt_ms: q1.rtt_us as f64 / 1000.0,
                quic_min_rtt_ms: q1.min_rtt_us as f64 / 1000.0,
                quic_loss_pct,
                quic_congestion_events: q1.congestion_events.saturating_sub(q0.congestion_events),
                ping_min_rtt_ms: (ping_raw != u64::MAX).then(|| ping_raw as f64 / 1000.0),
                clock_offset_us: shared_run.clock_offset_us.load(Ordering::Acquire),
            })
        })();

        recorder.emit_session_end();
        res
    })
    .await
    .context("join bench-remote task")?;

    workers.abort_and_close(b"bench-remote complete");
    let report = report?;
    print_bench_remote_report(&report, opts.json);
    Ok(())
}

fn print_bench_remote_report(r: &BenchRemoteReport, json_out: bool) {
    if json_out {
        if let Ok(s) = serde_json::to_string_pretty(r) {
            println!("{s}");
        }
        return;
    }

    println!("\n=== LocalDesk Remote Quantitative Benchmark ===");
    println!(
        "Target: {} ({}) | {} {} [{} -> {}] | mode={} (driver={}, renderer={}, datagrams={})",
        r.host_name,
        r.peer,
        r.resolution,
        r.chroma,
        r.encoder,
        r.decoder,
        r.mode,
        r.video_driver,
        r.renderer,
        r.datagrams_enabled
    );
    println!("--------------------------------------------------------------------------------------");
    if let Some(ref c) = r.cursor_rtt {
        println!(
            "Phase A | Cursor-RTT (n={}, timeouts={})       : P50={:.2}ms  P95={:.2}ms  P99={:.2}ms  max={:.2}ms",
            c.count, r.cursor_timeouts, c.p50_ms, c.p95_ms, c.p99_ms, c.max_ms
        );
    } else {
        println!("Phase A | Cursor-RTT (timeouts={})            : NO_SAMPLES", r.cursor_timeouts);
    }
    if let Some(ref m) = r.motion_to_photon {
        println!(
            "Phase B | Motion-to-Photon (n={}, timeouts={}) : P50={:.2}ms  P95={:.2}ms  P99={:.2}ms  max={:.2}ms",
            m.count, r.mtp_timeouts, m.p50_ms, m.p95_ms, m.p99_ms, m.max_ms
        );
        if let Some(ref b) = r.mtp_breakdown {
            let fmt = |opt: &Option<LatencyPercentiles>| -> String {
                opt.as_ref()
                    .map(|p| format!("{:.2}/{:.2}", p.p50_ms, p.p95_ms))
                    .unwrap_or_else(|| "n/a".to_string())
            };
            println!(
                "        | MTP Stage Breakdown (P50/P95)       : in->cap={}  cap->enc={}  enc->tx={}  net={}  dec={}  prs={}ms",
                fmt(&b.input_to_cap),
                fmt(&b.cap_to_enc),
                fmt(&b.enc_to_send),
                fmt(&b.net),
                fmt(&b.dec),
                fmt(&b.prs),
            );
        }
    } else if let Some(ref reason) = r.mtp_skipped_reason {
        println!("Phase B | Motion-to-Photon                    : SKIPPED ({reason})");
    } else {
        println!("Phase B | Motion-to-Photon (timeouts={})      : NO_SAMPLES", r.mtp_timeouts);
    }
    let s = &r.smoothness;
    println!(
        "Phase C | Smoothness ({:.2}s, {} frames)     : avg={:.2}fps  5%_low={:.2}fps  1%_low={:.2}fps",
        s.duration_secs, s.frames, s.avg_fps, s.fps_5pct_low, s.fps_1pct_low
    );
    println!(
        "        | Frame Interval dt                   : P50={:.2}ms  P95={:.2}ms  P99={:.2}ms  max={:.2}ms",
        s.dt_p50_ms, s.dt_p95_ms, s.dt_p99_ms, s.dt_max_ms
    );
    println!(
        "        | Inter-Frame Jitter |dt[i]-dt[i-1]|  : P50={:.2}ms  P95={:.2}ms  max={:.2}ms",
        s.jitter_p50_ms, s.jitter_p95_ms, s.jitter_max_ms
    );
    println!(
        "        | Stutter Shares                      : >25ms={:.2}%  >33.3ms={:.2}%  >50ms={:.2}%",
        s.stutter_gt25_pct, s.stutter_gt33_pct, s.stutter_gt50_pct
    );
    println!(
        "        | Drops & Network                     : rx={}  ow={}  seq_gap={}  dec_err={}  loss={:.2}%  cong={}  rtt={:.2}ms (min={:.2}ms, ping_min={})",
        r.frames_received,
        r.queue_overwrites,
        r.seq_gap_dropped,
        r.decode_errors,
        r.quic_loss_pct,
        r.quic_congestion_events,
        r.quic_rtt_ms,
        r.quic_min_rtt_ms,
        r.ping_min_rtt_ms
            .map(|v| format!("{v:.2}ms"))
            .unwrap_or_else(|| "n/a".to_string())
    );
    if let (Some(enc), Some(net), Some(dec), Some(prs), Some(tot)) =
        (&r.encode_ms, &r.net_ms, &r.decode_ms, &r.present_ms, &r.total_ms)
    {
        println!(
            "        | Pipeline Breakdown (offset={}us)  : enc={:.2}/{:.2}  net={:.2}/{:.2}  dec={:.2}/{:.2}  prs={:.2}/{:.2}  tot={:.2}/{:.2}/{:.2}ms (P50/P95/P99)",
            r.clock_offset_us,
            enc.p50_ms, enc.p95_ms,
            net.p50_ms, net.p95_ms,
            dec.p50_ms, dec.p95_ms,
            prs.p50_ms, prs.p95_ms,
            tot.p50_ms, tot.p95_ms, tot.p99_ms
        );
        if let (Some(dq), Some(dx)) = (&r.decode_queue_ms, &r.decode_exec_ms) {
            let aj = r
                .active_jitter_ms
                .as_ref()
                .map(|j| format!("{:.2}/{:.2}/{:.2}ms", j.p50_ms, j.p95_ms, j.p99_ms))
                .unwrap_or_else(|| "n/a".to_string());
            println!(
                "        | Decode Split & Active Jitter        : dec_q={:.2}/{:.2}/{:.2}  dec_exec={:.2}/{:.2}/{:.2}ms  active_jit={aj}",
                dq.p50_ms, dq.p95_ms, dq.p99_ms,
                dx.p50_ms, dx.p95_ms, dx.p99_ms,
            );
        }
    }
    println!("--------------------------------------------------------------------------------------\n");
}

#[allow(clippy::too_many_arguments)]
fn run_sdl_loop(
    initial_w: u32,
    initial_h: u32,
    enable_input: bool,
    initial_fullscreen: bool,
    initial_osd: bool,
    shared: &ViewerUiShared,
) -> Result<()> {
    run_sdl_inner(
        initial_w,
        initial_h,
        enable_input,
        initial_fullscreen,
        initial_osd,
        shared,
    )
}

#[derive(Default)]
struct RemoteCursorState {
    active: bool,
    visible: bool,
    pos: Option<(f32, f32)>,
    pos_version: u64,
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

    #[cfg(test)]
    pub(crate) fn should_wait_for_frame(&self, has_pending_frame: bool) -> bool {
        !has_pending_frame && !self.needs_redraw
    }

    pub(crate) fn needs_redraw(&self) -> bool {
        self.needs_redraw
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

fn refresh_viewer_title(
    window: &mut sdl2::video::Window,
    display_meta: &Mutex<ViewerDisplayMeta>,
    stream_w: u32,
    stream_h: u32,
    one_to_one: bool,
    fullscreen: bool,
    enable_input: bool,
    grabbed: bool,
    host_locked: bool,
    input_blocked: bool,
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
    let title = format_viewer_title(&ViewerTitleParams {
        host_name: &host_name,
        stream_w,
        stream_h,
        encoder_label: &encoder_label,
        one_to_one,
        fullscreen,
        enable_input,
        grabbed,
        host_locked,
        input_blocked,
        reconnect_banner,
        monitor_badge: monitor_badge.as_deref(),
        report: report.as_ref(),
    });
    let _ = window.set_title(&title);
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

pub(crate) fn resolve_overlay_cursor_pos(
    use_local_prediction: bool,
    local_pos: Option<(f32, f32)>,
    remote_pos: Option<(f32, f32)>,
) -> Option<(f32, f32)> {
    if use_local_prediction {
        local_pos.or(remote_pos)
    } else {
        remote_pos
    }
}

pub(crate) fn viewer_event_wait_ms(
    mouse_due_in: Option<Duration>,
    clip_poll_due_in: Option<Duration>,
    osd_due_in: Option<Duration>,
) -> u32 {
    let mut min_dur = Duration::from_millis(100);
    for d in [mouse_due_in, clip_poll_due_in, osd_due_in]
        .into_iter()
        .flatten()
    {
        if d < min_dur {
            min_dur = d;
        }
    }
    if min_dur.is_zero() {
        return 0;
    }
    let millis = (min_dur.as_micros() + 999) / 1000;
    (millis as u32).clamp(1, 100)
}

struct CachedNativeCursor {
    shape_version: u64,
    cursor: SdlCursor,
}

/// Manages the Viewer's OS hardware cursor so active control renders the remote
/// pointer shape natively at 0 ms network latency and restores safely on Drop.
struct ViewerCursorController<'a> {
    mouse: &'a MouseUtil,
    default_cursor: Option<SdlCursor>,
    native_cursor: Option<CachedNativeCursor>,
    local_cursor_hidden: bool,
    using_native_remote: bool,
}

impl<'a> ViewerCursorController<'a> {
    fn new(mouse: &'a MouseUtil) -> Self {
        Self {
            mouse,
            default_cursor: SdlCursor::from_system(SystemCursor::Arrow).ok(),
            native_cursor: None,
            local_cursor_hidden: false,
            using_native_remote: false,
        }
    }

    fn build_native_cursor(bmp: &CursorBitmap) -> Option<SdlCursor> {
        let pitch = bmp.width.checked_mul(4)?;
        let mut rgba = bmp.rgba.clone();
        let surface = Surface::from_data(
            &mut rgba,
            bmp.width,
            bmp.height,
            pitch,
            PixelFormatEnum::RGBA32,
        )
        .ok()?;
        SdlCursor::from_surface(surface, bmp.hotspot_x, bmp.hotspot_y).ok()
    }

    fn set_visible(&mut self, visible: bool) {
        let hide = !visible;
        if hide != self.local_cursor_hidden {
            self.mouse.show_cursor(visible);
            self.local_cursor_hidden = hide;
        }
    }

    fn restore_default_cursor(&mut self) {
        if self.using_native_remote {
            if let Some(ref c) = self.default_cursor {
                c.set();
            }
            self.using_native_remote = false;
        }
    }

    fn is_using_native_remote(&self) -> bool {
        self.using_native_remote
    }

    fn is_local_cursor_hidden(&self) -> bool {
        self.local_cursor_hidden
    }

    /// Synchronizes OS cursor shape/visibility and returns `true` when the OS
    /// hardware cursor is actively displaying the remote cursor shape.
    fn sync(
        &mut self,
        control_remote_cursor: bool,
        remote_visible: bool,
        shape: Option<&Arc<CursorBitmap>>,
        shape_version: u64,
        has_overlay_fallback: bool,
    ) -> bool {
        if control_remote_cursor && remote_visible {
            if let Some(bmp) = shape {
                let needs_build = self
                    .native_cursor
                    .as_ref()
                    .is_none_or(|c| c.shape_version != shape_version);
                if needs_build {
                    if let Some(new_cur) = Self::build_native_cursor(bmp) {
                        new_cur.set();
                        self.native_cursor = Some(CachedNativeCursor {
                            shape_version,
                            cursor: new_cur,
                        });
                        self.using_native_remote = true;
                    } else {
                        self.restore_default_cursor();
                    }
                } else if !self.using_native_remote {
                    if let Some(ref cached) = self.native_cursor {
                        cached.cursor.set();
                        self.using_native_remote = true;
                    }
                }
            } else {
                self.restore_default_cursor();
            }

            if self.using_native_remote {
                self.set_visible(true);
                return true;
            }
            self.set_visible(!has_overlay_fallback);
            return false;
        }

        self.restore_default_cursor();
        self.set_visible(!(control_remote_cursor && !remote_visible));
        false
    }
}

impl Drop for ViewerCursorController<'_> {
    fn drop(&mut self) {
        if let Some(ref c) = self.default_cursor {
            c.set();
        }
        self.native_cursor = None;
        self.mouse.show_cursor(true);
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

struct ViewOsdOverlay<'tex, 'r> {
    tex: &'r sdl2::render::Texture<'tex>,
    width: u32,
    height: u32,
}

struct CachedOverlayOsd<'a> {
    version: u64,
    width: u32,
    height: u32,
    texture: sdl2::render::Texture<'a>,
}

pub(crate) fn is_osd_toggle_shortcut(
    enable_input: bool,
    grabbed: bool,
    repeat: bool,
    keycode: Option<Keycode>,
    keymod: Mod,
) -> bool {
    if repeat || !matches!(keycode, Some(Keycode::I)) {
        return false;
    }
    if !enable_input {
        return true;
    }
    !grabbed
        && keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
        && keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD)
}

#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn format_renderer_label(display: &ViewerDisplay, rname: &str, zero_copy: bool) -> String {
    match display {
        ViewerDisplay::Sdl(_) => format!("SDL ({rname})"),
        #[cfg(target_os = "linux")]
        ViewerDisplay::CudaGl(_) => {
            if zero_copy {
                "CUDA-GL (0-copy)".to_string()
            } else {
                "CUDA-GL (CPU)".to_string()
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_osd_snapshot(
    now: Instant,
    shared: &ViewerUiShared,
    osd_sampler: &mut OsdSampler,
    renderer: String,
    stream_w: u32,
    stream_h: u32,
    fullscreen: bool,
    grabbed: bool,
    one_to_one: bool,
    host_locked: bool,
    reconnect_banner: Option<String>,
    input_block_reason: Option<String>,
) -> OsdSnapshot {
    let (host_name, encoder_label, monitor_badge) = shared
        .display_meta
        .lock()
        .map(|g| {
            (
                g.host_name.clone(),
                g.encoder_label.clone(),
                format_monitor_badge(&g.monitors, g.active_monitor),
            )
        })
        .unwrap_or_else(|_| ("host".to_string(), "video".to_string(), None));

    let src_opt = shared
        .recorder_slot
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(ViewerTelemetryRecorder::osd_source_snapshot));

    if let Some(src) = src_opt {
        let total_dropped = src.seq_gap_dropped.saturating_add(src.present_overwritten);
        let rates = osd_sampler.sample_rates(
            now,
            src.session_id,
            src.video_bytes,
            src.quic.udp_rx_bytes,
            src.quic.udp_tx_bytes,
            src.presented_frames,
            total_dropped,
            src.pli_requests,
            src.decode_errors,
        );
        let report = osd_sampler.latency_report(now);
        OsdSnapshot {
            width: if stream_w > 0 { stream_w } else { src.width },
            height: if stream_h > 0 { stream_h } else { src.height },
            chroma: src.chroma,
            display_fps: rates.display_fps,
            video_bitrate_kbps: rates.video_bitrate_kbps,
            udp_rx_kbps: rates.udp_rx_kbps,
            udp_tx_kbps: rates.udp_tx_kbps,
            report,
            quic_rtt_ms: Some(src.quic.rtt_us as f64 / 1000.0),
            ping_min_rtt_ms: src.ping_min_rtt_ms,
            frames_dropped: total_dropped,
            seq_gap_dropped: src.seq_gap_dropped,
            pli_requests: src.pli_requests,
            codec_errors: src.decode_errors,
            recent_frames_dropped: rates.recent_frames_dropped,
            recent_pli_requests: rates.recent_pli_requests,
            recent_codec_errors: rates.recent_codec_errors,
            encoder: src.encoder,
            decoder: src.decoder,
            renderer,
            host_name,
            fullscreen,
            grabbed,
            one_to_one,
            host_locked,
            reconnect_banner,
            monitor_badge,
            input_block_reason,
        }
    } else {
        OsdSnapshot {
            width: stream_w,
            height: stream_h,
            chroma: "-",
            display_fps: None,
            video_bitrate_kbps: None,
            udp_rx_kbps: None,
            udp_tx_kbps: None,
            report: None,
            quic_rtt_ms: None,
            ping_min_rtt_ms: None,
            frames_dropped: 0,
            seq_gap_dropped: 0,
            pli_requests: 0,
            codec_errors: 0,
            recent_frames_dropped: 0,
            recent_pli_requests: 0,
            recent_codec_errors: 0,
            encoder: encoder_label,
            decoder: "none".to_string(),
            renderer,
            host_name,
            fullscreen,
            grabbed,
            one_to_one,
            host_locked,
            reconnect_banner,
            monitor_badge,
            input_block_reason,
        }
    }
}

struct CachedOverlayCursor<'a> {
    shape_version: u64,
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    texture: sdl2::render::Texture<'a>,
}

fn set_viewer_stream_paused(
    stream_paused: &mut bool,
    paused: bool,
    shared: &ViewerUiShared,
    is_connected: bool,
    ctrl_tx: &ControlTxSlot,
) -> bool {
    if *stream_paused != paused {
        *stream_paused = paused;
        shared.stream_paused.store(paused, Ordering::Release);
        if is_connected {
            send_control_msg(ctrl_tx, ControlMsg::SetStreaming { paused });
        }
        return true;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn run_sdl_inner(
    initial_w: u32,
    initial_h: u32,
    enable_input: bool,
    initial_fullscreen: bool,
    initial_osd: bool,
    shared: &ViewerUiShared,
) -> Result<()> {
    let latest = &shared.latest;
    let recycle_pool = &shared.recycle_pool;
    let closed = &shared.ui_closed;
    let host_locked = &shared.host_locked;
    let ctrl_tx = &shared.ctrl_slot;
    let dgram_tx = &shared.dgram_slot;
    let clock_offset_us = &shared.clock_offset_us;
    let incoming_clip = &shared.incoming_clip;
    let incoming_clip_png = &shared.incoming_clip_png;
    let outgoing_clip_png_slot = &shared.outgoing_clip_png_slot;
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
    let mut last_input_block: Option<String> = shared
        .input_block_reason
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let (win_w, win_h) = fit_window_size(initial_w, initial_h, 1280, 720);
    let (init_host_name, init_encoder_label) = shared
        .display_meta
        .lock()
        .map(|g| (g.host_name.clone(), g.encoder_label.clone()))
        .unwrap_or_else(|_| ("host".to_string(), "video".to_string()));
    let initial_title = format_viewer_title(&ViewerTitleParams {
        host_name: &init_host_name,
        stream_w,
        stream_h,
        encoder_label: &init_encoder_label,
        one_to_one: false,
        fullscreen: initial_fullscreen,
        enable_input,
        grabbed: false,
        host_locked: last_host_locked,
        input_blocked: last_input_block.is_some(),
        reconnect_banner: None,
        monitor_badge: None,
        report: None,
    });
    let (mut display, _vdrv, rname) = ViewerDisplay::open(
        &video,
        &initial_title,
        win_w,
        win_h,
        initial_fullscreen,
    )?;
    shared
        .prefer_cuda_zero_copy
        .store(display.is_cuda_gl(), Ordering::Release);
    let mut fullscreen =
        display.window().fullscreen_state() != sdl2::video::FullscreenType::Off;

    let mut key_grab = ViewerKeyGrab::new(display.window(), Arc::clone(latest));
    let mut hook_events: Vec<(u32, bool)> = Vec::with_capacity(32);

    let texture_creator = match &display {
        ViewerDisplay::Sdl(c) => Some(c.texture_creator()),
        #[cfg(target_os = "linux")]
        ViewerDisplay::CudaGl(_) => None,
    };

    let mut tex_w = stream_w;
    let mut tex_h = stream_h;
    let mut tex_format = PixelFormat::I420;
    let mut texture = match texture_creator.as_ref() {
        Some(tc) => Some(
            tc.create_texture_streaming(PixelFormatEnum::IYUV, tex_w, tex_h)
                .context("create SDL2 IYUV streaming texture")?,
        ),
        None => None,
    };
    let mut last_frame: Option<RawFrame> = None;
    let mut redraw_state = ViewerRedrawState::default();

    let mut event_pump = sdl.event_pump().map_err(|e| anyhow!("sdl2 event_pump: {e}"))?;
    let ev_sub = sdl.event().map_err(|e| anyhow!("sdl2 event: {e}"))?;
    ev_sub
        .register_custom_event::<ViewerWakeEvent>()
        .map_err(|e| anyhow!("register SDL wake event: {e}"))?;
    let _wake_guard = latest.install_sdl_wake(ev_sub.event_sender());
    let mut pending_first_event: Option<Event> = None;
    let mut stats = LatencyStats::new(120);
    let mut last_hud = Instant::now();
    let mut one_to_one = false;
    let mut grabbed = false;
    let mut stream_paused = false;
    let mut last_rctrl_tap: Option<Instant> = None;
    let mut tracker = InputStateTracker::new();
    let mut coalescer = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
    let mut clip_sync = ViewerClipboardSync::new(&video);
    let mut last_clip_poll = Instant::now();
    let mut window_focused = true;
    let mut mouse_in_viewport = true;
    let mut local_mouse_pos: Option<(f32, f32)> = None;
    let mouse_util = sdl.mouse();
    let mut cursor_ctrl = ViewerCursorController::new(&mouse_util);
    let mut overlay_cursor: Option<CachedOverlayCursor<'_>> = None;
    let mut osd_enabled = initial_osd;
    let mut osd_force_refresh = initial_osd;
    let mut osd_sampler = OsdSampler::new();
    let mut osd_cache = OsdRasterCache::new();
    let mut overlay_osd: Option<CachedOverlayOsd<'_>> = None;
    let mut last_osd_refresh = Instant::now() - OSD_REFRESH_INTERVAL;
    let mut last_frame_zero_copy = false;
    let mut last_conn_state = shared.conn_state.load(Ordering::Acquire);
    let mut last_banner: Option<String> = None;

    macro_rules! sync_title {
        ($banner:expr) => {
            refresh_viewer_title(
                display.window_mut(),
                &shared.display_meta,
                stream_w,
                stream_h,
                one_to_one,
                fullscreen,
                enable_input,
                grabbed,
                last_host_locked,
                last_input_block.is_some(),
                $banner,
                &stats,
                &mut last_hud,
            )
        };
    }

    'main: loop {
        if closed.load(Ordering::Acquire) {
            break;
        }
        latest.clear_dirty();

        let cur_conn_state = shared.conn_state.load(Ordering::Acquire);
        let cur_banner = shared
            .reconnect_banner
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let cur_input_block = shared
            .input_block_reason
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let input_block_changed = cur_input_block != last_input_block;
        if input_block_changed {
            last_input_block = cur_input_block.clone();
            osd_force_refresh = true;
        }
        let banner_changed = cur_banner != last_banner || cur_conn_state != last_conn_state;
        if cur_conn_state == CONN_RECONNECTING && last_conn_state != CONN_RECONNECTING {
            last_rctrl_tap = None;
            if grabbed {
                grabbed = false;
                key_grab.set_grabbed(display.window_mut(), false);
            }
            cursor_ctrl.sync(false, true, None, 0, false);
            local_mouse_pos = None;
            let _ = tracker.release_all();
            let _ = coalescer.flush_pending(Instant::now());
            stats.clear();
            osd_sampler.reset();
            if osd_enabled || last_input_block.is_some() {
                osd_force_refresh = true;
            }
        } else if cur_conn_state == CONN_CONNECTED && last_conn_state == CONN_RECONNECTING {
            let _ = tracker.release_all();
            stats.clear();
            osd_sampler.reset();
            if osd_enabled || last_input_block.is_some() {
                osd_force_refresh = true;
            }
        }
        last_conn_state = cur_conn_state;
        last_banner = cur_banner.clone();

        if banner_changed || input_block_changed {
            sync_title!(cur_banner.as_deref());
        }

        let is_connected = cur_conn_state == CONN_CONNECTED;

        for event in pending_first_event.take().into_iter().chain(event_pump.poll_iter()) {
            let now = Instant::now();
            let (cur_win_w, cur_win_h) = display.window().size();
            let vp_win = compute_viewport_rect(cur_win_w, cur_win_h, stream_w, stream_h);

            match event {
                Event::Quit { .. } => break 'main,
                Event::Window { win_event, .. } => match win_event {
                    WindowEvent::FocusGained => {
                        window_focused = true;
                        if stream_paused {
                            if set_viewer_stream_paused(
                                &mut stream_paused,
                                false,
                                shared,
                                is_connected,
                                ctrl_tx,
                            ) {
                                osd_sampler.reset();
                                if osd_enabled {
                                    osd_force_refresh = true;
                                }
                            }
                            redraw_state.request_redraw();
                        }
                        if should_stop_text_input(enable_input) {
                            video.text_input().stop();
                        }
                        if enable_input && is_connected {
                            clip_sync.on_focus_gained();
                            clip_sync.poll_local(&video, ctrl_tx, outgoing_clip_png_slot);
                        }
                    }
                    WindowEvent::Restored | WindowEvent::Shown => {
                        if set_viewer_stream_paused(
                            &mut stream_paused,
                            false,
                            shared,
                            is_connected,
                            ctrl_tx,
                        ) {
                            osd_sampler.reset();
                            if osd_enabled {
                                osd_force_refresh = true;
                            }
                        }
                        redraw_state.request_redraw();
                    }
                    WindowEvent::Resized(..)
                    | WindowEvent::SizeChanged(..)
                    | WindowEvent::Exposed => {
                        redraw_state.request_redraw();
                        if osd_enabled {
                            osd_force_refresh = true;
                        }
                    }
                    WindowEvent::Leave => {
                        mouse_in_viewport = false;
                        local_mouse_pos = None;
                    }
                    WindowEvent::FocusLost => {
                        window_focused = false;
                        mouse_in_viewport = false;
                        local_mouse_pos = None;
                        last_rctrl_tap = None;
                        if grabbed {
                            grabbed = false;
                            osd_force_refresh = true;
                            key_grab.set_grabbed(display.window_mut(), false);
                            info!("viewer keyboard grab released on focus loss");
                            sync_title!(cur_banner.as_deref());
                        }
                        if enable_input {
                            emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
                        }
                    }
                    WindowEvent::Minimized | WindowEvent::Hidden => {
                        window_focused = false;
                        mouse_in_viewport = false;
                        local_mouse_pos = None;
                        last_rctrl_tap = None;
                        set_viewer_stream_paused(
                            &mut stream_paused,
                            true,
                            shared,
                            is_connected,
                            ctrl_tx,
                        );
                        if grabbed {
                            grabbed = false;
                            osd_force_refresh = true;
                            key_grab.set_grabbed(display.window_mut(), false);
                            info!("viewer keyboard grab released on minimize/hide");
                            sync_title!(cur_banner.as_deref());
                        }
                        if enable_input {
                            emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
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
                    if is_osd_toggle_shortcut(enable_input, grabbed, repeat, keycode, keymod) {
                        if enable_input && is_connected {
                            emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
                        }
                        osd_enabled = !osd_enabled;
                        if osd_enabled {
                            osd_force_refresh = true;
                            last_osd_refresh = Instant::now() - OSD_REFRESH_INTERVAL;
                        } else if cur_input_block.is_some() && is_connected && !last_host_locked {
                            osd_sampler.reset();
                            osd_force_refresh = true;
                        } else {
                            osd_sampler.reset();
                            osd_cache.clear();
                            overlay_osd = None;
                            osd_force_refresh = false;
                            redraw_state.request_redraw();
                        }
                        continue;
                    }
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
                                toggle_one_to_one(
                                    display.window_mut(),
                                    &mut one_to_one,
                                    &mut fullscreen,
                                    stream_w,
                                    stream_h,
                                );
                                redraw_state.request_redraw();
                                osd_force_refresh = true;
                                sync_title!(cur_banner.as_deref());
                            }
                            Some(Keycode::F) if !repeat => {
                                toggle_fullscreen(
                                    display.window_mut(),
                                    &mut fullscreen,
                                    &mut one_to_one,
                                    &mut redraw_state,
                                );
                                osd_force_refresh = true;
                                sync_title!(cur_banner.as_deref());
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
                                emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
                                send_control_msg(
                                    ctrl_tx,
                                    ControlMsg::RequestKeyframe {
                                        reason: "user Ctrl+Shift+K".to_string(),
                                    },
                                );
                                continue;
                            }
                            Some(Keycode::Num1) => {
                                emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
                                toggle_one_to_one(
                                    display.window_mut(),
                                    &mut one_to_one,
                                    &mut fullscreen,
                                    stream_w,
                                    stream_h,
                                );
                                redraw_state.request_redraw();
                                osd_force_refresh = true;
                                sync_title!(cur_banner.as_deref());
                                continue;
                            }
                            Some(Keycode::F) => {
                                emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
                                toggle_fullscreen(
                                    display.window_mut(),
                                    &mut fullscreen,
                                    &mut one_to_one,
                                    &mut redraw_state,
                                );
                                osd_force_refresh = true;
                                sync_title!(cur_banner.as_deref());
                                continue;
                            }
                            Some(Keycode::M) => {
                                emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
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
                                osd_force_refresh = true;
                                key_grab.set_grabbed(display.window_mut(), grabbed);
                                emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
                                info!(grabbed, "viewer keyboard grab state changed");
                                sync_title!(cur_banner.as_deref());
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
                        local_mouse_pos = Some((nx, ny));
                        if !cursor_ctrl.is_using_native_remote()
                            && cursor_ctrl.is_local_cursor_hidden()
                        {
                            redraw_state.request_redraw();
                        }
                        if let Some(InputEvent::MouseMoveAbs { x: mx, y: my }) =
                            coalescer.push_move(nx, ny, now)
                        {
                            emit_ephemeral_mouse_move(ctrl_tx, dgram_tx, &mut tracker, mx, my);
                        }
                    } else {
                        mouse_in_viewport = false;
                        local_mouse_pos = None;
                    }
                }
                Event::MouseButtonDown {
                    mouse_btn, x, y, ..
                } if enable_input && is_connected => {
                    if let Some(btn) = sdl_mouse_button(mouse_btn) {
                        if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                            mouse_in_viewport = true;
                            local_mouse_pos = Some((nx, ny));
                            let _ = coalescer.flush_pending(now);
                            cancel_dgram_mouse_settle(dgram_tx);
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
                        cancel_dgram_mouse_settle(dgram_tx);
                        if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                            local_mouse_pos = Some((nx, ny));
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
                        cancel_dgram_mouse_settle(dgram_tx);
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
                    clip_sync.on_clipboard_update();
                    clip_sync.poll_local(&video, ctrl_tx, outgoing_clip_png_slot);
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
                    osd_force_refresh = true;
                    key_grab.set_grabbed(display.window_mut(), false);
                    info!("viewer keyboard grab released on foreground change");
                    sync_title!(cur_banner.as_deref());
                }
                emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
            }

            if let Some(InputEvent::MouseMoveAbs { x: mx, y: my }) =
                coalescer.poll_due(Instant::now())
            {
                emit_ephemeral_mouse_move(ctrl_tx, dgram_tx, &mut tracker, mx, my);
            }
            clip_sync.apply_remote(&video, incoming_clip, incoming_clip_png);
            if (window_focused || clip_sync.should_poll_unfocused())
                && last_clip_poll.elapsed() >= Duration::from_millis(250)
            {
                clip_sync.poll_local(&video, ctrl_tx, outgoing_clip_png_slot);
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
        let control_remote_cursor = should_hide_local_cursor(
            enable_input && is_connected,
            mouse_in_viewport,
            window_focused,
            cur_host_locked_for_cursor,
            cursor_snap.active,
        );
        let has_overlay_fallback = if display.is_cuda_gl() {
            cursor_snap.shape.is_some()
        } else {
            overlay_cursor.is_some()
        };
        let using_native_cursor = cursor_ctrl.sync(
            control_remote_cursor,
            cursor_snap.visible,
            cursor_snap.shape.as_ref(),
            cursor_snap.shape_version,
            has_overlay_fallback,
        );
        if cursor_snap.active && cursor_dirty && !using_native_cursor {
            redraw_state.request_redraw();
        }
        let show_overlay_cursor = !using_native_cursor
            && is_connected
            && cursor_snap.active
            && cursor_snap.visible
            && !cur_host_locked_for_cursor;
        if show_overlay_cursor {
            if let (Some(tc), Some(ref bmp)) =
                (texture_creator.as_ref(), cursor_snap.shape.as_ref())
            {
                let needs_tex = overlay_cursor
                    .as_ref()
                    .is_none_or(|c| c.shape_version != cursor_snap.shape_version);
                if needs_tex {
                    if let Ok(mut tex) = tc.create_texture_streaming(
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

        let show_input_block_alert = is_connected && !last_host_locked && cur_input_block.is_some();
        let show_osd = osd_enabled || show_input_block_alert;
        if show_osd
            && !stream_paused
            && (osd_force_refresh
                || banner_changed
                || input_block_changed
                || (osd_enabled && last_osd_refresh.elapsed() >= OSD_REFRESH_INTERVAL))
        {
            osd_force_refresh = false;
            last_osd_refresh = Instant::now();
            let (lw, lh) = display.window().size();
            let (dw, dh) = match &display {
                ViewerDisplay::Sdl(c) => c.output_size().unwrap_or((lw, lh)),
                #[cfg(target_os = "linux")]
                ViewerDisplay::CudaGl(gl) => gl.window().drawable_size(),
            };
            let scale = choose_osd_scale(dw, dh, lw, lh);
            let rows = if osd_enabled {
                let renderer = format_renderer_label(&display, &rname, last_frame_zero_copy);
                let snap = collect_osd_snapshot(
                    last_osd_refresh,
                    shared,
                    &mut osd_sampler,
                    renderer,
                    stream_w,
                    stream_h,
                    fullscreen,
                    grabbed,
                    one_to_one,
                    last_host_locked,
                    cur_banner.clone(),
                    cur_input_block.clone(),
                );
                format_osd_lines(&snap)
            } else {
                format_input_block_banner_rows(cur_input_block.as_deref().unwrap_or(""))
            };
            if osd_cache.update(rows, scale) {
                if let Some(tc) = texture_creator.as_ref() {
                    let (ow, oh) = osd_cache.dimensions();
                    if ow > 0 && oh > 0 {
                        let reuse = overlay_osd
                            .as_ref()
                            .is_some_and(|c| c.width == ow && c.height == oh);
                        if reuse {
                            if let Some(c) = overlay_osd.as_mut() {
                                if c.texture
                                    .update(None, osd_cache.rgba(), (ow as usize) * 4)
                                    .is_ok()
                                {
                                    c.version = osd_cache.version();
                                }
                            }
                        } else if let Ok(mut tex) =
                            tc.create_texture_streaming(PixelFormatEnum::RGBA32, ow, oh)
                        {
                            if tex.update(None, osd_cache.rgba(), (ow as usize) * 4).is_ok() {
                                tex.set_blend_mode(sdl2::render::BlendMode::Blend);
                                overlay_osd = Some(CachedOverlayOsd {
                                    version: osd_cache.version(),
                                    width: ow,
                                    height: oh,
                                    texture: tex,
                                });
                            }
                        }
                    }
                }
                redraw_state.request_redraw();
            }
        } else if !show_osd && (osd_cache.version() > 0 || overlay_osd.is_some()) {
            osd_cache.clear();
            overlay_osd = None;
            osd_force_refresh = false;
            redraw_state.request_redraw();
        }

        let maybe_frame = latest.take_frame()?;

        let overlay_pos = if show_overlay_cursor {
            resolve_overlay_cursor_pos(control_remote_cursor, local_mouse_pos, cursor_snap.pos)
        } else {
            None
        };
        let overlay_ref = match (show_overlay_cursor, overlay_cursor.as_ref(), overlay_pos) {
            (true, Some(c), Some((nx, ny))) => Some(ViewCursorOverlay {
                tex: &c.texture,
                shape_w: c.width,
                shape_h: c.height,
                hotspot_x: c.hotspot_x,
                hotspot_y: c.hotspot_y,
                norm_x: nx,
                norm_y: ny,
            }),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        let gl_overlay = match (
            show_overlay_cursor,
            cursor_snap.shape.as_deref(),
            overlay_pos,
        ) {
            (true, Some(bmp), Some((nx, ny))) => Some(GlCursorOverlay {
                shape_version: cursor_snap.shape_version,
                width: bmp.width,
                height: bmp.height,
                rgba: &bmp.rgba,
                hotspot_x: bmp.hotspot_x,
                hotspot_y: bmp.hotspot_y,
                norm_x: nx,
                norm_y: ny,
            }),
            _ => None,
        };

        let osd_overlay_ref = match (show_osd, overlay_osd.as_ref()) {
            (true, Some(c)) if c.width > 0 && c.height > 0 => Some(ViewOsdOverlay {
                tex: &c.texture,
                width: c.width,
                height: c.height,
            }),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        let gl_hud_overlay = if show_osd {
            let (ow, oh) = osd_cache.dimensions();
            if ow > 0 && oh > 0 && !osd_cache.rgba().is_empty() {
                Some(GlHudOverlay {
                    version: osd_cache.version(),
                    width: ow,
                    height: oh,
                    rgba: osd_cache.rgba(),
                })
            } else {
                None
            }
        } else {
            None
        };

        let mut resolution_changed = false;
        if let Some((frame, mut ts, decode_start_us)) = maybe_frame {
            let fw = frame.width();
            let fh = frame.height();
            let old_w = stream_w;
            let old_h = stream_h;
            let changed_started = if fw != stream_w || fh != stream_h {
                Some(Instant::now())
            } else {
                None
            };
            stream_w = fw;
            stream_h = fh;
            if changed_started.is_some() {
                resolution_changed = true;
                if let Ok(mut rec) = shared.recorder_slot.lock() {
                    if let Some(r) = rec.as_mut() {
                        r.update_resolution(stream_w, stream_h);
                    }
                }
                if enable_input {
                    emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
                }
                if one_to_one {
                    let _ = display.window_mut().set_size(stream_w, stream_h);
                }
            }
            let uploaded = match (&mut display, frame) {
                (ViewerDisplay::Sdl(canvas), DecodedFrame::Cpu(raw)) => {
                    last_frame_zero_copy = false;
                    let ok = if let (Some(tc), Some(tex)) =
                        (texture_creator.as_ref(), texture.as_mut())
                    {
                        present_frame(
                            canvas,
                            tc,
                            tex,
                            &mut tex_w,
                            &mut tex_h,
                            &mut tex_format,
                            &raw,
                            osd_overlay_ref.as_ref(),
                            overlay_ref.as_ref(),
                        )?
                    } else {
                        false
                    };
                    if let Some(old) = last_frame.replace(raw) {
                        push_recycled_frame_buf(recycle_pool, old.data);
                    }
                    ok
                }
                #[cfg(target_os = "linux")]
                (ViewerDisplay::CudaGl(gl), DecodedFrame::Cuda(cuda)) => {
                    last_frame_zero_copy = true;
                    gl.present_cuda(&cuda, gl_hud_overlay.as_ref(), gl_overlay.as_ref())?;
                    if let Some(old) = last_frame.take() {
                        push_recycled_frame_buf(recycle_pool, old.data);
                    }
                    true
                }
                #[cfg(target_os = "linux")]
                (ViewerDisplay::CudaGl(gl), DecodedFrame::Cpu(raw)) => {
                    last_frame_zero_copy = false;
                    gl.present_cpu(&raw, gl_hud_overlay.as_ref(), gl_overlay.as_ref())?;
                    if let Some(old) = last_frame.replace(raw) {
                        push_recycled_frame_buf(recycle_pool, old.data);
                    }
                    true
                }
                #[cfg(target_os = "linux")]
                (ViewerDisplay::Sdl(_), DecodedFrame::Cuda(_)) => false,
            };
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
            redraw_state.on_frame_presented();
            if uploaded {
                ts.present_us = unix_now_us();
                let offset = clock_offset_us.load(Ordering::Acquire);
                stats.push_timestamps_with_decode_start(ts, offset, decode_start_us);
                if osd_enabled {
                    osd_sampler.record_presented(Instant::now(), ts, offset, decode_start_us);
                }
                if let Ok(mut rec) = shared.recorder_slot.lock() {
                    if let Some(r) = rec.as_mut() {
                        r.record_presented(ts, offset, decode_start_us);
                    }
                }
            }
        } else if redraw_state.take_redraw() {
            match &mut display {
                #[cfg(target_os = "linux")]
                ViewerDisplay::CudaGl(gl) => {
                    gl.redraw_current_surface(gl_hud_overlay.as_ref(), gl_overlay.as_ref());
                }
                ViewerDisplay::Sdl(canvas) => {
                    if let (Some(ref frame), Some(tc), Some(tex)) =
                        (last_frame.as_ref(), texture_creator.as_ref(), texture.as_mut())
                    {
                        if frame.width == tex_w
                            && frame.height == tex_h
                            && frame.format == tex_format
                        {
                            render_viewport_with_cursor(
                                canvas,
                                tex,
                                frame.width,
                                frame.height,
                                osd_overlay_ref.as_ref(),
                                overlay_ref.as_ref(),
                            )?;
                        } else {
                            let _ = present_frame(
                                canvas,
                                tc,
                                tex,
                                &mut tex_w,
                                &mut tex_h,
                                &mut tex_format,
                                frame,
                                osd_overlay_ref.as_ref(),
                                overlay_ref.as_ref(),
                            )?;
                        }
                    } else if let Some(osd) = osd_overlay_ref.as_ref() {
                        render_osd_only(canvas, osd)?;
                    }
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
        if (osd_enabled || last_input_block.is_some())
            && (locked_changed || resolution_changed || monitor_meta_changed)
        {
            osd_force_refresh = true;
        }
        if locked_changed
            || resolution_changed
            || monitor_meta_changed
            || last_hud.elapsed() >= Duration::from_millis(500)
        {
            sync_title!(cur_banner.as_deref());
        }

        if latest.prepare_sdl_wait(closed, redraw_state.needs_redraw() || osd_force_refresh) {
            let now = Instant::now();
            let mouse_due = if enable_input && is_connected {
                coalescer.next_due_in(now)
            } else {
                None
            };
            let clip_due = if enable_input
                && is_connected
                && (window_focused || clip_sync.should_poll_unfocused())
            {
                Some(Duration::from_millis(250).saturating_sub(now.duration_since(last_clip_poll)))
            } else {
                None
            };
            let osd_due = if osd_enabled && !stream_paused {
                Some(OSD_REFRESH_INTERVAL.saturating_sub(now.duration_since(last_osd_refresh)))
            } else {
                None
            };
            let wait_ms = viewer_event_wait_ms(mouse_due, clip_due, osd_due);
            if wait_ms > 0 {
                pending_first_event = event_pump.wait_event_timeout(wait_ms);
            }
        }
    }

    if enable_input {
        if grabbed {
            key_grab.set_grabbed(display.window_mut(), false);
        }
        emit_release_all(ctrl_tx, dgram_tx, &mut tracker);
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

pub(crate) struct ViewerTitleParams<'a> {
    pub host_name: &'a str,
    pub stream_w: u32,
    pub stream_h: u32,
    pub encoder_label: &'a str,
    pub one_to_one: bool,
    pub fullscreen: bool,
    pub enable_input: bool,
    pub grabbed: bool,
    pub host_locked: bool,
    pub input_blocked: bool,
    pub reconnect_banner: Option<&'a str>,
    pub monitor_badge: Option<&'a str>,
    pub report: Option<&'a LatencyReport>,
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

/// Formats the Viewer window title, placing `RECONNECTING`, `HOST LOCKED`, or `GRABBED` and
/// escape hints at the front so narrow windows never truncate active status.
pub(crate) fn format_viewer_title(p: &ViewerTitleParams<'_>) -> String {
    let scale_mode = if p.one_to_one { "1:1" } else { "Fit" };
    let metrics = match p.report {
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
    let fs_prefix = if p.fullscreen { "[FS] " } else { "" };
    let mon_prefix = match p.monitor_badge {
        Some(b) => format!("[{b}] "),
        None => String::new(),
    };
    if let Some(banner) = p.reconnect_banner {
        return format!(
            "[{banner} | Esc=Quit] {fs_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]",
            p.host_name, p.stream_w, p.stream_h, p.encoder_label
        );
    }
    if p.host_locked {
        return format!(
            "[HOST LOCKED | run: localdesk unlock] {fs_prefix}{mon_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]{metrics}",
            p.host_name, p.stream_w, p.stream_h, p.encoder_label
        );
    }
    let block_prefix = if p.input_blocked {
        "[INPUT BLOCKED] "
    } else {
        ""
    };
    match (p.enable_input, p.grabbed) {
        (false, _) => {
            let hint = if p.monitor_badge.is_some() {
                "1=1:1 F=FS K=Keyframe M=Mon I=OSD"
            } else {
                "1=1:1 F=FS K=Keyframe I=OSD"
            };
            format!(
                "{block_prefix}{fs_prefix}{mon_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]{metrics} [{hint}]",
                p.host_name, p.stream_w, p.stream_h, p.encoder_label
            )
        }
        (true, false) => {
            let hint = if p.monitor_badge.is_some() {
                "2xRCtrl=Grab | Win=Local | C+S+1=1:1 | C+S+F=FS | C+S+M=Mon | C+S+I=OSD"
            } else {
                "2xRCtrl=Grab | Win=Local | C+S+1=1:1 | C+S+F=FS | C+S+I=OSD"
            };
            format!(
                "{block_prefix}{fs_prefix}{mon_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]{metrics} [{hint}]",
                p.host_name, p.stream_w, p.stream_h, p.encoder_label
            )
        }
        (true, true) => format!(
            "{block_prefix}[GRABBED | 2xRCtrl=Release] {fs_prefix}{mon_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]{metrics}",
            p.host_name, p.stream_w, p.stream_h, p.encoder_label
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
    fn new(window: &sdl2::video::Window, latest: LatestFrameSlot) -> Self {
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
    fn new(_window: &sdl2::video::Window, _latest: LatestFrameSlot) -> Self {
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
    osd_overlay: Option<&ViewOsdOverlay<'a, 'ov>>,
    cursor_overlay: Option<&ViewCursorOverlay<'a, 'ov>>,
) -> Result<bool> {
    if frame.width != *tex_w || frame.height != *tex_h || frame.format != *tex_format {
        *tex_w = frame.width.max(1);
        *tex_h = frame.height.max(1);
        *tex_format = frame.format;
        let sdl_fmt = match *tex_format {
            PixelFormat::Bgra => PixelFormatEnum::BGRA32,
            PixelFormat::I420 => PixelFormatEnum::IYUV,
            PixelFormat::Nv12 => PixelFormatEnum::NV12,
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
        PixelFormat::Nv12 => {
            let y_len = (frame.width as usize).checked_mul(frame.height as usize);
            let uv_len = (frame.width as usize).checked_mul((frame.height / 2) as usize);
            let total_needed = y_len.and_then(|y| uv_len.and_then(|uv| y.checked_add(uv)));
            if let Some(total) = total_needed {
                if frame.width.is_multiple_of(2)
                    && frame.height.is_multiple_of(2)
                    && frame.width > 0
                    && frame.height > 0
                    && frame.data.len() >= total
                {
                    texture
                        .update(None, &frame.data[..total], frame.width as usize)
                        .map_err(|e| anyhow!("SDL2 update NV12 failed: {e}"))?;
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
        render_viewport_with_cursor(
            canvas,
            texture,
            frame.width,
            frame.height,
            osd_overlay,
            cursor_overlay,
        )?;
    }
    Ok(uploaded)
}

fn render_osd_only<'a, 'ov>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    osd: &ViewOsdOverlay<'a, 'ov>,
) -> Result<()> {
    let (out_w, out_h) = canvas
        .output_size()
        .unwrap_or_else(|_| canvas.window().size());
    let (ox, oy, ow, oh) = compute_osd_rect(out_w, out_h, osd.width, osd.height);
    canvas.clear();
    canvas
        .copy(osd.tex, None, Some(Rect::new(ox, oy, ow, oh)))
        .map_err(|e| anyhow!("SDL2 OSD overlay copy failed: {e}"))?;
    canvas.present();
    Ok(())
}

fn render_viewport_with_cursor<'a, 'ov>(
    canvas: &mut sdl2::render::Canvas<sdl2::video::Window>,
    texture: &sdl2::render::Texture<'a>,
    frame_w: u32,
    frame_h: u32,
    osd_overlay: Option<&ViewOsdOverlay<'a, 'ov>>,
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
    if let Some(osd) = osd_overlay {
        let (ox, oy, ow, oh) = compute_osd_rect(out_w, out_h, osd.width, osd.height);
        canvas
            .copy(osd.tex, None, Some(Rect::new(ox, oy, ow, oh)))
            .map_err(|e| anyhow!("SDL2 OSD overlay copy failed: {e}"))?;
    }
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

fn toggle_fullscreen(
    window: &mut sdl2::video::Window,
    fullscreen: &mut bool,
    one_to_one: &mut bool,
    redraw_state: &mut ViewerRedrawState,
) {
    let next = !*fullscreen;
    let mode = if next {
        sdl2::video::FullscreenType::Desktop
    } else {
        sdl2::video::FullscreenType::Off
    };
    match window.set_fullscreen(mode) {
        Ok(()) => {
            *fullscreen = next;
            if next {
                *one_to_one = false;
            }
            redraw_state.request_redraw();
            info!(fullscreen = *fullscreen, "toggled viewer borderless fullscreen");
        }
        Err(err) => {
            warn!(error = %err, "failed to toggle viewer borderless fullscreen");
        }
    }
}

fn toggle_one_to_one(
    window: &mut sdl2::video::Window,
    one_to_one: &mut bool,
    fullscreen: &mut bool,
    tex_w: u32,
    tex_h: u32,
) {
    if *fullscreen {
        if let Err(err) = window.set_fullscreen(sdl2::video::FullscreenType::Off) {
            warn!(error = %err, "failed to exit fullscreen before 1:1 resize");
        } else {
            *fullscreen = false;
        }
    }
    *one_to_one = !*one_to_one;
    let (target_w, target_h) = if *one_to_one {
        (tex_w, tex_h)
    } else {
        fit_window_size(tex_w, tex_h, 1280, 720)
    };
    let _ = window.set_size(target_w, target_h);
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

fn emit_ephemeral_mouse_move(
    ctrl_slot: &ControlTxSlot,
    dgram_slot: &DatagramTxSlot,
    tracker: &mut InputStateTracker,
    x: f32,
    y: f32,
) {
    let ev = InputEvent::MouseMoveAbs { x, y };
    tracker.apply(&ev);
    if let Ok(guard) = dgram_slot.lock() {
        if let Some(ref tx) = *guard {
            if tx.send(DatagramMouseCmd::Move(x, y)).is_ok() {
                return;
            }
        }
    }
    send_control_msg(ctrl_slot, ControlMsg::Input(ev));
}

fn cancel_dgram_mouse_settle(dgram_slot: &DatagramTxSlot) {
    if let Ok(guard) = dgram_slot.lock() {
        if let Some(ref tx) = *guard {
            let _ = tx.send(DatagramMouseCmd::CancelSettle);
        }
    }
}

fn emit_release_all(
    ctrl_slot: &ControlTxSlot,
    dgram_slot: &DatagramTxSlot,
    tracker: &mut InputStateTracker,
) {
    cancel_dgram_mouse_settle(dgram_slot);
    let _ = tracker.release_all();
    send_control_msg(ctrl_slot, ControlMsg::Input(InputEvent::ReleaseAll));
}

fn enqueue_outgoing_png(slot: &(Mutex<Option<Vec<u8>>>, tokio::sync::Notify), png: Vec<u8>) {
    if let Ok(mut guard) = slot.0.lock() {
        *guard = Some(png);
    }
    slot.1.notify_one();
}

struct ViewerClipboardSync {
    clip_guard: ClipboardGuard,
    img_guard: ClipboardImageGuard,
    last_local_clip: Option<String>,
    #[cfg(target_os = "windows")]
    win_clip: localdesk_capture_windows::WindowsClipboard,
    #[cfg(target_os = "linux")]
    linux_clip: LinuxClipboard,
}

impl ViewerClipboardSync {
    fn new(video: &sdl2::VideoSubsystem) -> Self {
        #[cfg(target_os = "linux")]
        let linux_clip = LinuxClipboard::new(video.current_video_driver());
        #[cfg(target_os = "linux")]
        let last_local_clip = if linux_clip.handles_text_natively() {
            None
        } else {
            video.clipboard().clipboard_text().ok()
        };
        #[cfg(not(target_os = "linux"))]
        let last_local_clip = video.clipboard().clipboard_text().ok();
        Self {
            clip_guard: ClipboardGuard::new(),
            img_guard: ClipboardImageGuard::new(),
            last_local_clip,
            #[cfg(target_os = "windows")]
            win_clip: localdesk_capture_windows::WindowsClipboard::new(),
            #[cfg(target_os = "linux")]
            linux_clip,
        }
    }

    fn on_focus_gained(&self) {
        #[cfg(target_os = "linux")]
        self.linux_clip.notify_focus_gained();
    }

    fn on_clipboard_update(&self) {
        #[cfg(target_os = "linux")]
        self.linux_clip.notify_clipboard_update();
    }

    fn should_poll_unfocused(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.linux_clip.handles_text_natively()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn poll_local(
        &mut self,
        video: &sdl2::VideoSubsystem,
        ctrl_slot: &ControlTxSlot,
        outgoing_png: &(Mutex<Option<Vec<u8>>>, tokio::sync::Notify),
    ) {
        #[cfg(target_os = "windows")]
        {
            let _ = video;
            if let Some(change) = self.win_clip.poll_local_change_item() {
                match change {
                    localdesk_capture_windows::WinClipboardChange::Text(text) => {
                        if self.last_local_clip.as_deref() != Some(text.as_str()) {
                            self.last_local_clip = Some(text.clone());
                            if let Some(to_send) = self.clip_guard.should_send_local(&text) {
                                send_control_msg(ctrl_slot, ControlMsg::ClipboardText(to_send));
                            }
                        }
                    }
                    localdesk_capture_windows::WinClipboardChange::ImagePng(png) => {
                        if self.img_guard.should_send_local(&png) {
                            info!(
                                bytes = png.len(),
                                direction = "viewer->host",
                                "queued clipboard image sync"
                            );
                            enqueue_outgoing_png(outgoing_png, png);
                        }
                    }
                    localdesk_capture_windows::WinClipboardChange::ImageBgra {
                        width,
                        height,
                        bgra,
                    } => match localdesk_media::encode_bgra_to_png(width, height, &bgra) {
                        Ok(png) => {
                            if self.img_guard.should_send_local(&png) {
                                info!(
                                    bytes = png.len(),
                                    direction = "viewer->host",
                                    "queued clipboard image sync"
                                );
                                enqueue_outgoing_png(outgoing_png, png);
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "viewer failed to encode CF_DIB clipboard image to PNG");
                        }
                    },
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            for ev in self.linux_clip.poll_local() {
                match ev {
                    LinuxClipboardEvent::Text(text) => {
                        if self.last_local_clip.as_deref() != Some(text.as_str()) {
                            self.last_local_clip = Some(text.clone());
                            if let Some(to_send) = self.clip_guard.should_send_local(&text) {
                                send_control_msg(ctrl_slot, ControlMsg::ClipboardText(to_send));
                            }
                        }
                    }
                    LinuxClipboardEvent::ImagePng(png) => {
                        if self.img_guard.should_send_local(&png) {
                            info!(
                                bytes = png.len(),
                                direction = "viewer->host",
                                backend = self.linux_clip.backend_name(),
                                "queued clipboard image sync"
                            );
                            enqueue_outgoing_png(outgoing_png, png);
                        }
                    }
                }
            }
            if !self.linux_clip.handles_text_natively() {
                if let Ok(text) = video.clipboard().clipboard_text() {
                    if self.last_local_clip.as_deref() != Some(text.as_str()) {
                        self.last_local_clip = Some(text.clone());
                        if let Some(to_send) = self.clip_guard.should_send_local(&text) {
                            send_control_msg(ctrl_slot, ControlMsg::ClipboardText(to_send));
                        }
                    }
                }
            }
        }
        #[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
        {
            let _ = outgoing_png;
            if let Ok(text) = video.clipboard().clipboard_text() {
                if self.last_local_clip.as_deref() != Some(text.as_str()) {
                    self.last_local_clip = Some(text.clone());
                    if let Some(to_send) = self.clip_guard.should_send_local(&text) {
                        send_control_msg(ctrl_slot, ControlMsg::ClipboardText(to_send));
                    }
                }
            }
        }
    }

    fn apply_remote(
        &mut self,
        video: &sdl2::VideoSubsystem,
        incoming_text: &Mutex<Option<String>>,
        incoming_png: &Mutex<Option<Vec<u8>>>,
    ) {
        if let Some(remote_text) = incoming_text.lock().ok().and_then(|mut g| g.take()) {
            if let Some(clean_text) = self.clip_guard.accept_remote(&remote_text) {
                #[cfg(target_os = "windows")]
                {
                    let _ = video;
                    if self.win_clip.set_text(&clean_text).is_ok() {
                        self.last_local_clip = Some(clean_text);
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    if self.linux_clip.handles_text_natively() {
                        match self.linux_clip.set_text(&clean_text) {
                            Ok(()) => self.last_local_clip = Some(clean_text),
                            Err(err) => {
                                warn!(error = %err, "viewer linux clipboard set_text failed");
                            }
                        }
                    } else if video.clipboard().set_clipboard_text(&clean_text).is_ok() {
                        self.last_local_clip = Some(clean_text);
                    }
                }
                #[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
                {
                    if video.clipboard().set_clipboard_text(&clean_text).is_ok() {
                        self.last_local_clip = Some(clean_text);
                    }
                }
            }
        }
        if let Some(remote_png) = incoming_png.lock().ok().and_then(|mut g| g.take()) {
            if self.img_guard.accept_remote(&remote_png) {
                #[cfg(target_os = "windows")]
                {
                    let dib = localdesk_media::decode_png_to_bgra(&remote_png)
                        .and_then(|(w, h, bgra)| localdesk_capture_windows::bgra_to_cf_dib(w, h, &bgra))
                        .ok();
                    if let Err(err) = self
                        .win_clip
                        .set_image_png_and_dib(&remote_png, dib.as_deref())
                    {
                        warn!(error = %err, "viewer windows clipboard image apply failed");
                    } else {
                        info!(
                            bytes = remote_png.len(),
                            direction = "host->viewer",
                            "applied remote clipboard image"
                        );
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    let bytes = remote_png.len();
                    match self.linux_clip.set_image_png(&remote_png) {
                        Ok(()) => info!(
                            bytes,
                            direction = "host->viewer",
                            backend = self.linux_clip.backend_name(),
                            "applied remote clipboard image"
                        ),
                        Err(err) => warn!(
                            error = %err,
                            backend = self.linux_clip.backend_name(),
                            "viewer linux clipboard set_image_png failed"
                        ),
                    }
                }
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

    pub(crate) fn next_due_in(&self, now: Instant) -> Option<Duration> {
        if self.pending.is_none() {
            return None;
        }
        match self.last_sent {
            Some(last) => Some(self.min_interval.saturating_sub(now.duration_since(last))),
            None => Some(Duration::ZERO),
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
        let base = ViewerTitleParams {
            host_name: "msi",
            stream_w: 1920,
            stream_h: 1080,
            encoder_label: "h264_nvenc",
            one_to_one: false,
            fullscreen: false,
            enable_input: true,
            grabbed: false,
            host_locked: false,
            input_blocked: false,
            reconnect_banner: None,
            monitor_badge: None,
            report: None,
        };
        let non_grab = format_viewer_title(&base);
        assert!(non_grab.contains("2xRCtrl=Grab"));
        assert!(non_grab.contains("Win=Local"));
        assert!(!non_grab.starts_with("[GRABBED"));

        let grabbed = format_viewer_title(&ViewerTitleParams {
            grabbed: true,
            ..base
        });
        assert!(grabbed.starts_with("[GRABBED | 2xRCtrl=Release]"));
        assert!(grabbed.contains("msi (1920x1080)"));

        let locked = format_viewer_title(&ViewerTitleParams {
            host_locked: true,
            ..base
        });
        assert!(locked.starts_with("[HOST LOCKED | run: localdesk unlock]"));
        assert!(locked.contains("msi (1920x1080)"));

        let stats = LatencyReport {
            sample_count: 30,
            fps: 60.0,
            encode: StageSummary { p50_ms: 4.1, p95_ms: 6.2, p99_ms: 7.0 },
            net: StageSummary { p50_ms: 0.4, p95_ms: 0.8, p99_ms: 1.0 },
            decode: StageSummary { p50_ms: 2.0, p95_ms: 3.1, p99_ms: 3.5 },
            decode_queue: StageSummary::default(),
            decode_exec: StageSummary { p50_ms: 2.0, p95_ms: 3.1, p99_ms: 3.5 },
            present: StageSummary { p50_ms: 0.2, p95_ms: 0.4, p99_ms: 0.5 },
            total: StageSummary { p50_ms: 7.0, p95_ms: 10.5, p99_ms: 11.2 },
            jitter: StageSummary { p50_ms: 0.5, p95_ms: 1.2, p99_ms: 1.5 },
            active_jitter: Some(StageSummary { p50_ms: 0.5, p95_ms: 1.2, p99_ms: 1.5 }),
            active_jitter_samples: 28,
        };
        let grabbed_with_stats = format_viewer_title(&ViewerTitleParams {
            one_to_one: true,
            grabbed: true,
            report: Some(&stats),
            ..base
        });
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
    fn video_reorder_buffer_recovers_out_of_order_p_frames_and_supersedes_on_idr() {
        let mk_pkt = |seq: u64, is_keyframe: bool| EncodedPacket {
            header: localdesk_proto::VideoFrameHeader {
                seq,
                width: 640,
                height: 360,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv444,
                is_keyframe,
                timestamps: FrameTimestamps::default(),
                payload_len: 1,
            },
            payload: vec![0xAAu8].into(),
        };

        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(120));

        // In-order start.
        let o0 = buf.push(mk_pkt(10, true), 10, 40, t0);
        assert_eq!(o0.ready.len(), 1);
        assert_eq!(o0.ready[0].header.seq, 10);
        assert_eq!(buf.stall_deadline(), None);

        // Out-of-order P-frame on stream_idx 12 arrives while waiting for 11 -> buffered, no gap drop yet.
        let o12 = buf.push(mk_pkt(12, false), 12, 48, t0 + Duration::from_millis(5));
        assert!(o12.ready.is_empty());
        assert_eq!(o12.dropped, 0);
        assert_eq!(o12.supersede_below_stream_id, None);
        assert_eq!(
            buf.stall_deadline(),
            Some(t0 + Duration::from_millis(5) + Duration::from_millis(120))
        );
        assert!(!buf.poll_stall_pli(t0 + Duration::from_millis(50)));

        // Missing P-frame on stream_idx 11 arrives -> flushes 11 then 12 in order and clears stall.
        let o11 = buf.push(mk_pkt(11, false), 11, 44, t0 + Duration::from_millis(12));
        let ready_seqs: Vec<u64> = o11.ready.iter().map(|p| p.header.seq).collect();
        assert_eq!(ready_seqs, vec![11, 12]);
        assert_eq!(o11.dropped, 0);
        assert_eq!(buf.stall_deadline(), None);
        assert!(!buf.poll_stall_pli(t0 + Duration::from_millis(300)));

        // Simulate persistent loss on stream_idx 13 while 14 arrives -> triggers PLI at 120ms once.
        let t_gap = t0 + Duration::from_millis(20);
        let o14 = buf.push(mk_pkt(14, false), 14, 56, t_gap);
        assert!(o14.ready.is_empty());
        assert!(!buf.poll_stall_pli(t_gap + Duration::from_millis(119)));
        assert!(buf.poll_stall_pli(t_gap + Duration::from_millis(120)));
        assert!(!buf.poll_stall_pli(t_gap + Duration::from_millis(200)));

        // IDR stream_idx 16 arrives on stream_id 64 -> supersedes 13, 14, 15 and cancels < 64.
        let o16 = buf.push(mk_pkt(16, true), 16, 64, t_gap + Duration::from_millis(130));
        assert_eq!(o16.ready.len(), 1);
        assert_eq!(o16.ready[0].header.seq, 16);
        assert_eq!(o16.dropped, 3);
        assert_eq!(o16.supersede_below_stream_id, Some(64));
        assert_eq!(buf.stall_deadline(), None);
    }

    #[test]
    fn video_reorder_buffer_holds_cold_start_p_frame_until_idr_and_ignores_capture_seq_skips() {
        let mk_pkt = |seq: u64, is_keyframe: bool| EncodedPacket {
            header: localdesk_proto::VideoFrameHeader {
                seq,
                width: 640,
                height: 360,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv444,
                is_keyframe,
                timestamps: FrameTimestamps::default(),
                payload_len: 1,
            },
            payload: vec![0xBBu8].into(),
        };

        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(300));

        // Cold-start race: smaller P-frame on stream_idx 1 finishes before large IDR on stream_idx 0.
        let early_p = buf.push(mk_pkt(1, false), 1, 7, t0);
        assert!(early_p.ready.is_empty());
        assert_eq!(early_p.dropped, 0);
        assert!(buf.stall_deadline().is_some());

        // Cold-start IDR arrives on stream_idx 0 -> flushes IDR(0) then P(1) without decoder error.
        let cold_idr = buf.push(mk_pkt(0, true), 0, 3, t0 + Duration::from_millis(3));
        let ready_seqs: Vec<u64> = cold_idr.ready.iter().map(|p| p.header.seq).collect();
        assert_eq!(ready_seqs, vec![0, 1]);
        assert_eq!(cold_idr.dropped, 0);
        assert_eq!(cold_idr.supersede_below_stream_id, None);
        assert_eq!(buf.stall_deadline(), None);

        // Host capture skips frames (pkt.header.seq jumps 1 -> 6) over contiguous QUIC stream_idx 2.
        let after_skip = buf.push(mk_pkt(6, false), 2, 11, t0 + Duration::from_millis(20));
        assert_eq!(after_skip.ready.len(), 1);
        assert_eq!(after_skip.ready[0].header.seq, 6);
        assert_eq!(after_skip.dropped, 0);
        assert_eq!(buf.stall_deadline(), None);
    }

    #[test]
    fn video_reorder_buffer_caps_pending_while_awaiting_pli_idr() {
        let mk_pkt = |seq: u64, is_keyframe: bool| EncodedPacket {
            header: localdesk_proto::VideoFrameHeader {
                seq,
                width: 640,
                height: 360,
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv444,
                is_keyframe,
                timestamps: FrameTimestamps::default(),
                payload_len: 1,
            },
            payload: vec![0xCCu8].into(),
        };

        let t0 = Instant::now();
        let mut buf = VideoReorderBuffer::new(Duration::from_millis(500));
        let start = buf.push(mk_pkt(0, true), 0, 3, t0);
        assert_eq!(start.ready.len(), 1);
        assert_eq!(buf.pending_len(), 0);
        assert!(!buf.pli_sent());

        // Stream 1 stalls; stream 2 arrives and arms stall timer.
        let o2 = buf.push(mk_pkt(2, false), 2, 11, t0 + Duration::from_millis(10));
        assert!(o2.ready.is_empty());
        assert_eq!(buf.pending_len(), 1);
        assert!(!buf.pli_sent());
        assert!(buf.poll_stall_pli(t0 + Duration::from_millis(510)));
        assert!(buf.pli_sent());

        // Once PLI has fired, pushing > MAX_REORDER_QUEUE P-frames must NOT emit orphaned P-frames;
        // it must keep pending_len() bounded at MAX_REORDER_QUEUE until recovery IDR arrives.
        let mut total_dropped = 0u64;
        for idx in 3..=(MAX_REORDER_QUEUE as u64 + 4) {
            let out = buf.push(
                mk_pkt(idx, false),
                idx,
                3 + idx * 4,
                t0 + Duration::from_millis(520 + idx),
            );
            assert!(out.ready.is_empty());
            assert!(buf.pending_len() <= MAX_REORDER_QUEUE);
            total_dropped += out.dropped;
        }
        assert_eq!(buf.pending_len(), MAX_REORDER_QUEUE);
        assert!(total_dropped > 0);

        // Recovery IDR arrives -> supersedes all older streams cleanly and resets pli_sent.
        let idr_idx = MAX_REORDER_QUEUE as u64 + 5;
        let idr_sid = 3 + idr_idx * 4;
        let rec = buf.push(
            mk_pkt(idr_idx, true),
            idr_idx,
            idr_sid,
            t0 + Duration::from_millis(540),
        );
        assert_eq!(rec.ready.len(), 1);
        assert_eq!(rec.ready[0].header.seq, idr_idx);
        assert_eq!(rec.supersede_below_stream_id, Some(idr_sid));
        assert_eq!(buf.pending_len(), 0);
        assert!(!buf.pli_sent());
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
            pos_version: 0,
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
        let title = format_viewer_title(&ViewerTitleParams {
            host_name: "msi",
            stream_w: 1920,
            stream_h: 1080,
            encoder_label: "hevc_nvenc 4:4:4",
            one_to_one: false,
            fullscreen: false,
            enable_input: true,
            grabbed: true,
            host_locked: true,
            input_blocked: true,
            reconnect_banner: Some("RECONNECTING #2 (1.0s)"),
            monitor_badge: None,
            report: None,
        });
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
            None,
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
            alias: None,
            tofu: false,
            persist_known_host: false,
            headless_frames: None,
            encoder_label: "libx264".to_string(),
            enable_input: true,
            auto_reconnect: true,
            fullscreen: false,
            osd: false,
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
                if let Ok(Some((f, _, _))) = shared_a.latest.take_frame() {
                    if f.width() == 320 && f.height() == 240 {
                        return true;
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
        let (sess_b, wel_b) = connect_client_session(
            addr_b,
            Some(&fp_b),
            Some(&tok_b),
            None,
            false,
            false,
            "evict-v",
        )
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
                alias: None,
                tofu: false,
                persist_known_host: false,
                headless_frames: None,
                encoder_label: "libx264".to_string(),
                enable_input: true,
                auto_reconnect: true,
                fullscreen: false,
                osd: false,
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
        let (sess_c, wel_c) = connect_client_session(
            addr_c,
            Some(&fp_c1),
            Some(&tok_c),
            None,
            false,
            false,
            "auth-v",
        )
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
                alias: None,
                tofu: false,
                persist_known_host: false,
                headless_frames: None,
                encoder_label: "libx264".to_string(),
                enable_input: true,
                auto_reconnect: true,
                fullscreen: false,
                osd: false,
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
        let base = ViewerTitleParams {
            host_name: "msi",
            stream_w: 1920,
            stream_h: 1080,
            encoder_label: "hevc_nvenc",
            one_to_one: false,
            fullscreen: false,
            enable_input: true,
            grabbed: false,
            host_locked: false,
            input_blocked: false,
            reconnect_banner: None,
            monitor_badge: badge,
            report: None,
        };
        let t_ctrl = format_viewer_title(&base);
        assert!(t_ctrl.starts_with("[Mon 1/2: HDMI-1] LocalDesk | msi (1920x1080)"));
        assert!(t_ctrl.contains("C+S+M=Mon"));

        let t_view = format_viewer_title(&ViewerTitleParams {
            enable_input: false,
            ..base
        });
        assert!(t_view.contains("M=Mon"));

        let t_grab = format_viewer_title(&ViewerTitleParams {
            grabbed: true,
            ..base
        });
        assert!(t_grab.starts_with("[GRABBED | 2xRCtrl=Release] [Mon 1/2: HDMI-1]"));
    }

    #[test]
    fn viewer_title_displays_fullscreen_badge_and_hint() {
        let base = ViewerTitleParams {
            host_name: "msi",
            stream_w: 1920,
            stream_h: 1080,
            encoder_label: "hevc_nvenc",
            one_to_one: false,
            fullscreen: true,
            enable_input: true,
            grabbed: false,
            host_locked: false,
            input_blocked: false,
            reconnect_banner: None,
            monitor_badge: None,
            report: None,
        };
        let fs_ctrl = format_viewer_title(&base);
        assert!(fs_ctrl.starts_with("[FS] LocalDesk | msi (1920x1080)"));
        assert!(fs_ctrl.contains("C+S+F=FS"));

        let fs_view = format_viewer_title(&ViewerTitleParams {
            enable_input: false,
            reconnect_banner: Some("RECONNECTING"),
            ..base
        });
        assert!(fs_view.contains("[FS] LocalDesk"));

        let blocked = format_viewer_title(&ViewerTitleParams {
            input_blocked: true,
            ..base
        });
        assert!(blocked.starts_with("[INPUT BLOCKED] [FS] LocalDesk"));
    }

    #[test]
    fn osd_toggle_shortcut_respects_mode_and_grab_isolation() {
        let ctrl_shift = Mod::LCTRLMOD | Mod::LSHIFTMOD;
        assert!(is_osd_toggle_shortcut(
            true,
            false,
            false,
            Some(Keycode::I),
            ctrl_shift
        ));
        assert!(!is_osd_toggle_shortcut(
            true,
            true,
            false,
            Some(Keycode::I),
            ctrl_shift
        ));
        assert!(!is_osd_toggle_shortcut(
            true,
            false,
            true,
            Some(Keycode::I),
            ctrl_shift
        ));
        assert!(!is_osd_toggle_shortcut(
            true,
            false,
            false,
            Some(Keycode::I),
            Mod::NOMOD
        ));
        assert!(is_osd_toggle_shortcut(
            false,
            false,
            false,
            Some(Keycode::I),
            Mod::NOMOD
        ));
        assert!(!is_osd_toggle_shortcut(
            false,
            false,
            true,
            Some(Keycode::I),
            Mod::NOMOD
        ));
    }

    #[test]
    fn overlay_cursor_pos_uses_local_prediction_only_when_controlling() {
        let local = Some((0.25, 0.75));
        let remote = Some((0.80, 0.20));
        assert_eq!(resolve_overlay_cursor_pos(true, local, remote), local);
        assert_eq!(resolve_overlay_cursor_pos(true, None, remote), remote);
        assert_eq!(resolve_overlay_cursor_pos(false, local, remote), remote);
        assert_eq!(resolve_overlay_cursor_pos(false, local, None), None);
    }

    #[test]
    fn viewer_event_wait_ms_bounds_coalescer_clip_and_osd() {
        assert_eq!(viewer_event_wait_ms(None, None, None), 100);
        assert_eq!(
            viewer_event_wait_ms(Some(Duration::ZERO), Some(Duration::from_millis(50)), None),
            0
        );
        assert_eq!(
            viewer_event_wait_ms(Some(Duration::from_micros(400)), None, None),
            1
        );
        assert_eq!(
            viewer_event_wait_ms(
                Some(Duration::from_millis(4)),
                Some(Duration::from_millis(250)),
                Some(Duration::from_millis(40))
            ),
            4
        );
        assert_eq!(
            viewer_event_wait_ms(
                None,
                Some(Duration::from_millis(250)),
                Some(Duration::from_millis(40))
            ),
            40
        );

        let t0 = Instant::now();
        let mut c = MouseCoalescer::new(Duration::from_millis(4));
        assert_eq!(c.next_due_in(t0), None);
        assert!(c.push_move(0.1, 0.1, t0).is_some());
        assert!(c.push_move(0.2, 0.2, t0 + Duration::from_millis(1)).is_none());
        assert_eq!(
            c.next_due_in(t0 + Duration::from_millis(1)),
            Some(Duration::from_millis(3))
        );
        assert_eq!(
            c.next_due_in(t0 + Duration::from_millis(5)),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn classify_center_patch_detects_bgra_and_i420_colors() {
        let mk_bgra = |b: u8, g: u8, r: u8| -> RawFrame {
            let mut data = vec![0u8; 128 * 128 * 4];
            for px in data.chunks_exact_mut(4) {
                px[0] = b;
                px[1] = g;
                px[2] = r;
                px[3] = 255;
            }
            RawFrame {
                seq: 1,
                width: 128,
                height: 128,
                stride: 128 * 4,
                format: PixelFormat::Bgra,
                data,
                dirty_rects: Vec::new(),
                capture_us: 0,
            }
        };
        assert_eq!(classify_center_patch(&mk_bgra(0, 255, 0)), PatchColor::Green);
        assert_eq!(
            classify_center_patch(&mk_bgra(255, 0, 255)),
            PatchColor::Magenta
        );
        assert_eq!(
            classify_center_patch(&mk_bgra(64, 64, 64)),
            PatchColor::Other
        );

        let mk_i420 = |y: u8, u: u8, v: u8| -> RawFrame {
            let y_len = 128 * 128;
            let uv_len = 64 * 64;
            let mut data = Vec::with_capacity(y_len + uv_len * 2);
            data.resize(y_len, y);
            data.resize(y_len + uv_len, u);
            data.resize(y_len + uv_len * 2, v);
            RawFrame {
                seq: 2,
                width: 128,
                height: 128,
                stride: 128,
                format: PixelFormat::I420,
                data,
                dirty_rects: Vec::new(),
                capture_us: 0,
            }
        };
        assert_eq!(
            classify_center_patch(&mk_i420(180, 40, 40)),
            PatchColor::Green
        );
        assert_eq!(
            classify_center_patch(&mk_i420(110, 200, 200)),
            PatchColor::Magenta
        );
        assert_eq!(
            classify_center_patch(&mk_i420(128, 128, 128)),
            PatchColor::Other
        );
    }

    #[test]
    fn summarize_smoothness_computes_lows_jitter_and_stutters() {
        // 101 intervals (len-1 = 100): 95 at 16.0ms, 4 at 30.0ms (>25ms), 1 at 40.0ms (>33.3ms), 1 at 60.0ms (>50ms)
        let mut dts = vec![16.0; 95];
        dts.extend([30.0, 30.0, 30.0, 30.0, 40.0, 60.0]);
        let total_secs = dts.iter().sum::<f64>() / 1000.0;
        let s = summarize_smoothness(&dts, total_secs);
        assert_eq!(s.frames, 102);
        assert!((s.dt_p50_ms - 16.0).abs() < 1e-6);
        assert!((s.dt_p95_ms - 30.0).abs() < 1e-6);
        assert!((s.dt_p99_ms - 40.0).abs() < 1e-6);
        assert!((s.dt_max_ms - 60.0).abs() < 1e-6);
        assert!((s.fps_5pct_low - (1000.0 / 30.0)).abs() < 1e-3);
        assert!((s.fps_1pct_low - 25.0).abs() < 1e-3);
        assert!((s.stutter_gt25_pct - (600.0 / 101.0)).abs() < 1e-6);
        assert!((s.stutter_gt33_pct - (200.0 / 101.0)).abs() < 1e-6);
        assert!((s.stutter_gt50_pct - (100.0 / 101.0)).abs() < 1e-6);
        assert!((s.jitter_max_ms - 20.0).abs() < 1e-6);
    }

    #[test]
    fn prop_bench_patch_classifier_and_smoothness_500_seeds() {
        let mut rng: u64 = 0x517C_C1B7_2722_0A95;
        let mut next_u64 = || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        for _ in 0..500 {
            let w = (((next_u64() % 120) + 8) * 2) as usize;
            let h = (((next_u64() % 120) + 8) * 2) as usize;
            let y_len = w * h;
            let uv_w = w / 2;
            let uv_h = h / 2;
            let uv_len = uv_w * uv_h;

            for &(y_val, u_val, v_val, expected) in &[
                (180u8, 40u8, 40u8, PatchColor::Green),
                (110u8, 200u8, 200u8, PatchColor::Magenta),
                (128u8, 128u8, 128u8, PatchColor::Other),
            ] {
                let mut i420 = Vec::with_capacity(y_len + uv_len * 2);
                i420.resize(y_len, y_val);
                i420.resize(y_len + uv_len, u_val);
                i420.resize(y_len + uv_len * 2, v_val);
                let f_i420 = RawFrame {
                    seq: 1,
                    width: w as u32,
                    height: h as u32,
                    stride: w as u32,
                    format: PixelFormat::I420,
                    data: i420,
                    dirty_rects: Vec::new(),
                    capture_us: 0,
                };
                assert_eq!(classify_center_patch(&f_i420), expected);

                let mut nv12 = Vec::with_capacity(y_len + uv_len * 2);
                nv12.resize(y_len, y_val);
                for _ in 0..uv_len {
                    nv12.push(u_val);
                    nv12.push(v_val);
                }
                let f_nv12 = RawFrame {
                    seq: 2,
                    width: w as u32,
                    height: h as u32,
                    stride: w as u32,
                    format: PixelFormat::Nv12,
                    data: nv12,
                    dirty_rects: Vec::new(),
                    capture_us: 0,
                };
                assert_eq!(classify_center_patch(&f_nv12), expected);

                #[cfg(target_os = "linux")]
                {
                    let (r, g, b) = crate::cuda_gl::yuv_pixel_to_rgb(y_val, u_val, v_val, false);
                    assert_eq!(classify_rgb_patch(r as u64, g as u64, b as u64), expected);
                }
            }

            // Truncated or under-sized buffers must never panic.
            let bad_nv12 = RawFrame {
                seq: 3,
                width: w as u32,
                height: h as u32,
                stride: w as u32,
                format: PixelFormat::Nv12,
                data: vec![128; (next_u64() as usize) % (y_len + uv_len * 2).max(1)],
                dirty_rects: Vec::new(),
                capture_us: 0,
            };
            let _ = classify_center_patch(&bad_nv12);

            let n = (next_u64() % 200) as usize;
            let mut dts = Vec::with_capacity(n);
            for _ in 0..n {
                dts.push(((next_u64() % 8000) as f64) / 100.0 + 0.1);
            }
            let total_secs = dts.iter().sum::<f64>() / 1000.0;
            let sum = summarize_smoothness(&dts, total_secs);
            assert_eq!(sum.frames, n + 1);
            assert!(sum.avg_fps.is_finite() && sum.avg_fps > 0.0);
            assert!(sum.dt_p50_ms <= sum.dt_p95_ms);
            assert!(sum.dt_p95_ms <= sum.dt_p99_ms);
            assert!(sum.dt_p99_ms <= sum.dt_max_ms);
            assert!(sum.fps_5pct_low >= sum.fps_1pct_low);
            assert!(sum.stutter_gt25_pct >= sum.stutter_gt33_pct);
            assert!(sum.stutter_gt33_pct >= sum.stutter_gt50_pct);
            assert!(sum.stutter_gt25_pct <= 100.0 && sum.stutter_gt50_pct >= 0.0);
            assert!(sum.jitter_p50_ms <= sum.jitter_p95_ms);
            assert!(sum.jitter_p95_ms <= sum.jitter_max_ms);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "benchmark"]
    fn bench_decode_render_variants_1440p() {
        use localdesk_core::{ScreenCapturer, SyntheticCapturer, VideoDecoder, VideoEncoder};
        use localdesk_media::{DecodedFrame, EncoderConfig, EncoderPreference, FfmpegH264Decoder, FfmpegH264Encoder};
        use sdl2::pixels::PixelFormatEnum;

        fn pct(sorted: &[f64], q: f64) -> f64 {
            if sorted.is_empty() {
                return 0.0;
            }
            let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
            sorted[idx.min(sorted.len() - 1)]
        }

        let _ = sdl2::hint::set("SDL_HINT_RENDER_VSYNC", "0");
        let _ = sdl2::hint::set("SDL_HINT_RENDER_DRIVER", "opengl");
        let sdl = sdl2::init().expect("SDL init (ensure DISPLAY/XAUTHORITY are set)");
        let video = sdl.video().expect("SDL video");
        let _ = video.gl_set_swap_interval(sdl2::video::SwapInterval::Immediate);

        let w = 2560u32;
        let h = 1440u32;
        let warmup = 15usize;
        let n_frames = 180usize;

        for (chroma_name, chroma) in [("4:4:4", ChromaFormat::Yuv444), ("4:2:0", ChromaFormat::Yuv420)] {
            let mut cap = SyntheticCapturer::new(w, h);
            let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 20_000,
                chroma,
                preference: EncoderPreference::HevcNvenc,
            })
            .expect("NVENC HEVC encoder");

            let mut packets = Vec::with_capacity(warmup + n_frames);
            for i in 0..(warmup + n_frames) {
                let raw = cap.next_frame().unwrap().unwrap();
                let pkt = enc.encode(&raw, i == 0).unwrap();
                packets.push(pkt);
            }
            eprintln!(
                "\n=== 1440p Variant A/B/C Benchmark ({chroma_name}, {}) ===",
                enc.name()
            );

            // Variant A (NV12_DIRECT=0 + SDL) and Variant B (NV12_DIRECT=1 + SDL, 4:2:0 only)
            let cpu_modes: Vec<(&str, &str)> = if matches!(chroma, ChromaFormat::Yuv420) {
                vec![
                    ("Variant A (CPU Sws I420 + SDL)", "0"),
                    ("Variant B (Direct NV12 + SDL)", "1"),
                ]
            } else {
                vec![("Variant A (CPU AVX2 YUV444->BGRA + SDL)", "0")]
            };

            let mut cached_cpu_frames = Vec::new();
            for (label, nv12_env) in cpu_modes {
                std::env::set_var("LOCALDESK_DECODE_NV12_DIRECT", nv12_env);
                let mut dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc).unwrap();
                let win = video
                    .window(label, 1280, 720)
                    .position_centered()
                    .build()
                    .unwrap();
                let mut canvas = win.into_canvas().accelerated().build().unwrap();
                let tc = canvas.texture_creator();
                let mut tex = tc
                    .create_texture_streaming(PixelFormatEnum::IYUV, w, h)
                    .unwrap();
                let mut tw = w;
                let mut th = h;
                let mut tfmt = PixelFormat::I420;

                let mut dec_ms = Vec::with_capacity(n_frames);
                let mut prs_ms = Vec::with_capacity(n_frames);
                let mut tot_ms = Vec::with_capacity(n_frames);
                let mut patch_ns = Vec::with_capacity(n_frames);

                for (idx, pkt) in packets.iter().enumerate() {
                    let t0 = Instant::now();
                    let raw = dec.decode(pkt).unwrap();
                    let t1 = Instant::now();
                    let tp0 = Instant::now();
                    let _ = classify_center_patch(&raw);
                    let tp1 = Instant::now();
                    let _ = present_frame(&mut canvas, &tc, &mut tex, &mut tw, &mut th, &mut tfmt, &raw, None, None).unwrap();
                    canvas.present();
                    let t2 = Instant::now();
                    if idx == warmup {
                        cached_cpu_frames.push(raw);
                    }
                    if idx >= warmup {
                        dec_ms.push((t1 - t0).as_secs_f64() * 1000.0);
                        prs_ms.push((t2 - t1).as_secs_f64() * 1000.0);
                        tot_ms.push((t2 - t0).as_secs_f64() * 1000.0);
                        patch_ns.push((tp1 - tp0).as_nanos() as f64);
                    }
                }
                dec_ms.sort_by(|a, b| a.total_cmp(b));
                prs_ms.sort_by(|a, b| a.total_cmp(b));
                tot_ms.sort_by(|a, b| a.total_cmp(b));
                patch_ns.sort_by(|a, b| a.total_cmp(b));
                eprintln!(
                    "  {label} [dec={}] : dec P50/P95={:.2}/{:.2}ms  prs P50/P95={:.2}/{:.2}ms  tot P50/P95/P99={:.2}/{:.2}/{:.2}ms  patch_probe P50={:.1}us",
                    dec.name(),
                    pct(&dec_ms, 0.50), pct(&dec_ms, 0.95),
                    pct(&prs_ms, 0.50), pct(&prs_ms, 0.95),
                    pct(&tot_ms, 0.50), pct(&tot_ms, 0.95), pct(&tot_ms, 0.99),
                    pct(&patch_ns, 0.50) / 1000.0
                );
            }
            std::env::remove_var("LOCALDESK_DECODE_NV12_DIRECT");

            // Variant C: Zero-Copy NVDEC AV_PIX_FMT_CUDA -> OpenGL CudaGlPresenter
            {
                let mut dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc).unwrap();
                let mut gl = crate::cuda_gl::CudaGlPresenter::new(
                    &video,
                    "Variant C (CUDA->GL Zero-Copy)",
                    1280,
                    720,
                    false,
                )
                .expect("CudaGlPresenter init");

                let mut dec_ms = Vec::with_capacity(n_frames);
                let mut prs_ms = Vec::with_capacity(n_frames);
                let mut tot_ms = Vec::with_capacity(n_frames);
                let mut patch_ns = Vec::with_capacity(n_frames);
                let mut cpu_via_gl_ms = Vec::with_capacity(30);

                for (idx, pkt) in packets.iter().enumerate() {
                    let t0 = Instant::now();
                    let (frame, _ts) = dec.decode_frame_with_timestamps(pkt, true).unwrap();
                    let t1 = Instant::now();
                    match frame {
                        DecodedFrame::Cuda(cu) => {
                            let tp0 = Instant::now();
                            let _ = gl.sample_cuda_center_rgb(&cu).unwrap();
                            let tp1 = Instant::now();
                            gl.present_cuda(&cu, None, None).unwrap();
                            let t2 = Instant::now();
                            if idx >= warmup {
                                dec_ms.push((t1 - t0).as_secs_f64() * 1000.0);
                                prs_ms.push((t2 - t1).as_secs_f64() * 1000.0);
                                tot_ms.push((t2 - t0).as_secs_f64() * 1000.0);
                                patch_ns.push((tp1 - tp0).as_nanos() as f64);
                            }
                        }
                        DecodedFrame::Cpu(_) => {
                            panic!("expected DecodedFrame::Cuda from NVDEC for Variant C");
                        }
                    }
                }
                if let Some(sample_cpu) = cached_cpu_frames.first() {
                    for _ in 0..30 {
                        let t0 = Instant::now();
                        gl.present_cpu(sample_cpu, None, None).unwrap();
                        cpu_via_gl_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                dec_ms.sort_by(|a, b| a.total_cmp(b));
                prs_ms.sort_by(|a, b| a.total_cmp(b));
                tot_ms.sort_by(|a, b| a.total_cmp(b));
                patch_ns.sort_by(|a, b| a.total_cmp(b));
                cpu_via_gl_ms.sort_by(|a, b| a.total_cmp(b));
                eprintln!(
                    "  Variant C (CUDA->GL Zero-Copy) [dec={}] : dec P50/P95={:.2}/{:.2}ms  prs P50/P95={:.2}/{:.2}ms  tot P50/P95/P99={:.2}/{:.2}/{:.2}ms  patch_probe P50={:.1}us",
                    dec.name(),
                    pct(&dec_ms, 0.50), pct(&dec_ms, 0.95),
                    pct(&prs_ms, 0.50), pct(&prs_ms, 0.95),
                    pct(&tot_ms, 0.50), pct(&tot_ms, 0.95), pct(&tot_ms, 0.99),
                    pct(&patch_ns, 0.50) / 1000.0
                );
                if !cpu_via_gl_ms.is_empty() {
                    eprintln!(
                        "  Variant B' (CPU Frame -> CudaGlPresenter::present_cpu) : prs P50/P95={:.2}/{:.2}ms",
                        pct(&cpu_via_gl_ms, 0.50), pct(&cpu_via_gl_ms, 0.95)
                    );
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "benchmark"]
    fn bench_honest_ab_1440p_444_interleaved_5x() {
        use localdesk_core::{FineTextCapturer, VideoDecoder, VideoEncoder};
        use localdesk_media::{
            DecodedFrame, EncoderConfig, EncoderPreference, FfmpegH264Decoder, FfmpegH264Encoder,
        };
        use sdl2::pixels::PixelFormatEnum;

        fn pct(sorted: &[f64], q: f64) -> f64 {
            if sorted.is_empty() {
                return 0.0;
            }
            let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
            sorted[idx.min(sorted.len() - 1)]
        }

        #[derive(Clone)]
        struct RoundStats {
            cold_f0_submit_ms: f64,
            cold_f0_sync_ms: f64,
            dec_p50: f64,
            dec_p95: f64,
            prs_sub_p50: f64,
            prs_sub_p95: f64,
            gl_fin_p50: f64,
            gl_fin_p95: f64,
            tot_sub_p50: f64,
            tot_sub_p95: f64,
            tot_sub_max: f64,
            tot_sync_p50: f64,
            tot_sync_p95: f64,
            tot_sync_max: f64,
            steady_sub_p50: f64,
            steady_sync_p50: f64,
        }

        let summarize_round = |dec: &[f64],
                               prs_sub: &[f64],
                               gl_fin: &[f64],
                               tot_sub: &[f64],
                               tot_sync: &[f64]|
         -> RoundStats {
            let s = |v: &[f64]| {
                let mut c = v.to_vec();
                c.sort_by(|a, b| a.total_cmp(b));
                c
            };
            let sd = s(dec);
            let sp = s(prs_sub);
            let sg = s(gl_fin);
            let sts = s(tot_sub);
            let stf = s(tot_sync);
            let st_sub_steady = s(&tot_sub[10..]);
            let st_sync_steady = s(&tot_sync[10..]);
            RoundStats {
                cold_f0_submit_ms: tot_sub[0],
                cold_f0_sync_ms: tot_sync[0],
                dec_p50: pct(&sd, 0.50),
                dec_p95: pct(&sd, 0.95),
                prs_sub_p50: pct(&sp, 0.50),
                prs_sub_p95: pct(&sp, 0.95),
                gl_fin_p50: pct(&sg, 0.50),
                gl_fin_p95: pct(&sg, 0.95),
                tot_sub_p50: pct(&sts, 0.50),
                tot_sub_p95: pct(&sts, 0.95),
                tot_sub_max: *sts.last().unwrap_or(&0.0),
                tot_sync_p50: pct(&stf, 0.50),
                tot_sync_p95: pct(&stf, 0.95),
                tot_sync_max: *stf.last().unwrap_or(&0.0),
                steady_sub_p50: pct(&st_sub_steady, 0.50),
                steady_sync_p50: pct(&st_sync_steady, 0.50),
            }
        };

        let _ = sdl2::hint::set("SDL_HINT_RENDER_VSYNC", "0");
        let _ = sdl2::hint::set("SDL_HINT_RENDER_DRIVER", "opengl");
        let sdl = sdl2::init().expect("SDL init (ensure DISPLAY/XAUTHORITY are set)");
        let video = sdl.video().expect("SDL video");
        let _ = video.gl_set_swap_interval(sdl2::video::SwapInterval::Immediate);

        let w = 2560u32;
        let h = 1440u32;
        let n_frames = 120usize;
        let rounds = 5usize;

        let base = FineTextCapturer::new(w, h);
        let base_bytes = base.base_bgra();
        let stride = (w * 4) as usize;

        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 20_000,
            chroma: ChromaFormat::Yuv444,
            preference: EncoderPreference::HevcNvenc,
        })
        .expect("NVENC HEVC 4:4:4 encoder");

        let mut packets = Vec::with_capacity(n_frames);
        for i in 0..n_frames {
            let shift_rows = (i * 12) % (h as usize);
            let split = shift_rows * stride;
            let mut data = Vec::with_capacity(base_bytes.len());
            data.extend_from_slice(&base_bytes[split..]);
            data.extend_from_slice(&base_bytes[..split]);
            let raw = RawFrame {
                seq: i as u64,
                width: w,
                height: h,
                stride: w * 4,
                format: PixelFormat::Bgra,
                data,
                dirty_rects: Vec::new(),
                capture_us: (i as u64) * 16_666,
            };
            packets.push(enc.encode(&raw, i == 0).unwrap());
        }

        let idr_kb = packets[0].payload.len() as f64 / 1024.0;
        let p_bytes: usize = packets[1..].iter().map(|p| p.payload.len()).sum();
        let avg_p_kb = p_bytes as f64 / ((n_frames - 1) as f64 * 1024.0);
        let max_pkt_kb = packets.iter().map(|p| p.payload.len()).max().unwrap_or(0) as f64 / 1024.0;
        let total_bytes: usize = packets.iter().map(|p| p.payload.len()).sum();
        let eff_mbps = (total_bytes as f64 * 8.0) / (n_frames as f64 / 60.0) / 1_000_000.0;

        eprintln!(
            "\n=== Honest Interleaved 5x 1440p 4:4:4 Scrolling-Text Benchmark ==="
        );
        eprintln!(
            "Workload: FineTextCapturer 2560x1440 vertical scroll (12px/f, {} frames @ 60fps, cursor overlay ON, sample_cuda_center_rgb OFF)",
            n_frames
        );
        eprintln!(
            "Stream: {} idr={:.1}KB avg_P={:.1}KB max_pkt={:.1}KB effective_bitrate={:.2}Mbps",
            enc.name(),
            idr_kb,
            avg_p_kb,
            max_pkt_kb,
            eff_mbps
        );

        let mut cursor_rgba = vec![0u8; 32 * 32 * 4];
        for px in cursor_rgba.chunks_exact_mut(4) {
            px[0] = 255;
            px[1] = 255;
            px[2] = 255;
            px[3] = 220;
        }
        let mut cursor_bgra = cursor_rgba.clone();
        for px in cursor_bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }

        let mut before_rounds = Vec::with_capacity(rounds);
        let mut after_rounds = Vec::with_capacity(rounds);

        for r in 0..rounds {
            // --- A: Before (CPU Readback + AVX2 BGRA + SDL OpenGL + ViewCursorOverlay + glFinish) ---
            {
                std::env::remove_var("LOCALDESK_DECODE_NV12_DIRECT");
                let mut dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc).unwrap();
                let win = video
                    .window("Honest A: Before SDL", 1280, 720)
                    .position_centered()
                    .opengl()
                    .build()
                    .unwrap();
                let mut canvas = win.into_canvas().accelerated().build().unwrap();
                let gl_fin_ptr = video.gl_get_proc_address("glFinish");
                let gl_finish: Option<unsafe extern "C" fn()> = if gl_fin_ptr.is_null() {
                    None
                } else {
                    Some(unsafe { std::mem::transmute::<*const (), unsafe extern "C" fn()>(gl_fin_ptr) })
                };
                let tc = canvas.texture_creator();
                let mut tex = tc
                    .create_texture_streaming(PixelFormatEnum::IYUV, w, h)
                    .unwrap();
                let mut cur_tex = tc
                    .create_texture_streaming(PixelFormatEnum::BGRA32, 32, 32)
                    .unwrap();
                cur_tex.set_blend_mode(sdl2::render::BlendMode::Blend);
                cur_tex.update(None, &cursor_bgra, 32 * 4).unwrap();
                let mut tw = w;
                let mut th = h;
                let mut tfmt = PixelFormat::I420;

                let (mut dec_v, mut prs_v, mut fin_v, mut tots_v, mut totf_v) =
                    (Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames));
                for (i, pkt) in packets.iter().enumerate() {
                    let t0 = Instant::now();
                    let raw = dec.decode(pkt).unwrap();
                    let t1 = Instant::now();
                    let ov = ViewCursorOverlay {
                        tex: &cur_tex,
                        shape_w: 32,
                        shape_h: 32,
                        hotspot_x: 2,
                        hotspot_y: 2,
                        norm_x: ((i % 100) as f32) / 100.0,
                        norm_y: (((i * 3) % 100) as f32) / 100.0,
                    };
                    let _ = present_frame(
                        &mut canvas,
                        &tc,
                        &mut tex,
                        &mut tw,
                        &mut th,
                        &mut tfmt,
                        &raw,
                        None,
                        Some(&ov),
                    )
                    .unwrap();
                    let t2 = Instant::now();
                    if let Some(gf) = gl_finish {
                        unsafe { gf() };
                    }
                    let t3 = Instant::now();
                    dec_v.push((t1 - t0).as_secs_f64() * 1000.0);
                    prs_v.push((t2 - t1).as_secs_f64() * 1000.0);
                    fin_v.push((t3 - t2).as_secs_f64() * 1000.0);
                    tots_v.push((t2 - t0).as_secs_f64() * 1000.0);
                    totf_v.push((t3 - t0).as_secs_f64() * 1000.0);
                }
                let st = summarize_round(&dec_v, &prs_v, &fin_v, &tots_v, &totf_v);
                eprintln!(
                    "  [Round {}/A Before SDL  ] cold_f0(sub/sync)={:.2}/{:.2}ms  dec(50/95)={:.2}/{:.2}  prs_sub={:.2}/{:.2}  glFinish+={:.2}/{:.2}  tot_sub(50/95/max)={:.2}/{:.2}/{:.2}  tot_sync(50/95/max)={:.2}/{:.2}/{:.2}  steady_f10+(sub/sync)={:.2}/{:.2}",
                    r + 1,
                    st.cold_f0_submit_ms, st.cold_f0_sync_ms,
                    st.dec_p50, st.dec_p95,
                    st.prs_sub_p50, st.prs_sub_p95,
                    st.gl_fin_p50, st.gl_fin_p95,
                    st.tot_sub_p50, st.tot_sub_p95, st.tot_sub_max,
                    st.tot_sync_p50, st.tot_sync_p95, st.tot_sync_max,
                    st.steady_sub_p50, st.steady_sync_p50,
                );
                before_rounds.push(st);
            }

            // --- B: After (NVDEC AV_PIX_FMT_CUDA -> CudaGlPresenter + GlCursorOverlay + glFinish) ---
            {
                let mut dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc).unwrap();
                let mut gl = crate::cuda_gl::CudaGlPresenter::new(
                    &video,
                    "Honest B: After CUDA-GL",
                    1280,
                    720,
                    false,
                )
                .expect("CudaGlPresenter init (run with PRIME env for test binary)");
                let gl_fin_ptr = video.gl_get_proc_address("glFinish");
                let gl_finish: Option<unsafe extern "C" fn()> = if gl_fin_ptr.is_null() {
                    None
                } else {
                    Some(unsafe { std::mem::transmute::<*const (), unsafe extern "C" fn()>(gl_fin_ptr) })
                };

                let (mut dec_v, mut prs_v, mut fin_v, mut tots_v, mut totf_v) =
                    (Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames), Vec::with_capacity(n_frames));
                for (i, pkt) in packets.iter().enumerate() {
                    let t0 = Instant::now();
                    let (frame, _ts) = dec.decode_frame_with_timestamps(pkt, true).unwrap();
                    let t1 = Instant::now();
                    let cu = match frame {
                        DecodedFrame::Cuda(cu) => cu,
                        DecodedFrame::Cpu(_) => panic!("expected DecodedFrame::Cuda"),
                    };
                    let ov = crate::cuda_gl::GlCursorOverlay {
                        shape_version: 1,
                        width: 32,
                        height: 32,
                        rgba: &cursor_rgba,
                        hotspot_x: 2,
                        hotspot_y: 2,
                        norm_x: ((i % 100) as f32) / 100.0,
                        norm_y: (((i * 3) % 100) as f32) / 100.0,
                    };
                    gl.present_cuda(&cu, None, Some(&ov)).unwrap();
                    let t2 = Instant::now();
                    if let Some(gf) = gl_finish {
                        unsafe { gf() };
                    }
                    let t3 = Instant::now();
                    dec_v.push((t1 - t0).as_secs_f64() * 1000.0);
                    prs_v.push((t2 - t1).as_secs_f64() * 1000.0);
                    fin_v.push((t3 - t2).as_secs_f64() * 1000.0);
                    tots_v.push((t2 - t0).as_secs_f64() * 1000.0);
                    totf_v.push((t3 - t0).as_secs_f64() * 1000.0);
                }
                let st = summarize_round(&dec_v, &prs_v, &fin_v, &tots_v, &totf_v);
                eprintln!(
                    "  [Round {}/B After CUDA ] cold_f0(sub/sync)={:.2}/{:.2}ms  dec(50/95)={:.2}/{:.2}  prs_sub={:.2}/{:.2}  glFinish+={:.2}/{:.2}  tot_sub(50/95/max)={:.2}/{:.2}/{:.2}  tot_sync(50/95/max)={:.2}/{:.2}/{:.2}  steady_f10+(sub/sync)={:.2}/{:.2}",
                    r + 1,
                    st.cold_f0_submit_ms, st.cold_f0_sync_ms,
                    st.dec_p50, st.dec_p95,
                    st.prs_sub_p50, st.prs_sub_p95,
                    st.gl_fin_p50, st.gl_fin_p95,
                    st.tot_sub_p50, st.tot_sub_p95, st.tot_sub_max,
                    st.tot_sync_p50, st.tot_sync_p95, st.tot_sync_max,
                    st.steady_sub_p50, st.steady_sync_p50,
                );
                after_rounds.push(st);
            }
        }

        let min_med_max = |v: &[RoundStats], f: fn(&RoundStats) -> f64| -> (f64, f64, f64) {
            let mut vals: Vec<f64> = v.iter().map(f).collect();
            vals.sort_by(|a, b| a.total_cmp(b));
            (vals[0], vals[vals.len() / 2], vals[vals.len() - 1])
        };

        for (name, arr) in [("Before SDL (N=5)", &before_rounds), ("After CUDA-GL (N=5)", &after_rounds)] {
            let (ts_min, ts_med, ts_max) = min_med_max(arr, |s| s.tot_sub_p50);
            let (tf_min, tf_med, tf_max) = min_med_max(arr, |s| s.tot_sync_p50);
            let (f0_min, f0_med, f0_max) = min_med_max(arr, |s| s.cold_f0_sync_ms);
            let (d_min, d_med, d_max) = min_med_max(arr, |s| s.dec_p50);
            let (p_min, p_med, p_max) = min_med_max(arr, |s| s.prs_sub_p50);
            let (gf_min, gf_med, gf_max) = min_med_max(arr, |s| s.gl_fin_p50);
            eprintln!(
                "SUMMARY {name}: cold_f0_sync(min/med/max)={:.2}/{:.2}/{:.2}ms | dec_p50={:.2}/{:.2}/{:.2} | prs_sub_p50={:.2}/{:.2}/{:.2} | glFinish+_p50={:.2}/{:.2}/{:.2} | tot_sub_p50={:.2}/{:.2}/{:.2} | tot_sync_p50={:.2}/{:.2}/{:.2}",
                f0_min, f0_med, f0_max,
                d_min, d_med, d_max,
                p_min, p_med, p_max,
                gf_min, gf_med, gf_max,
                ts_min, ts_med, ts_max,
                tf_min, tf_med, tf_max,
            );
        }
    }

    #[test]
    #[ignore = "requires GPU/display"]
    fn osd_overlay_present_overhead_ab() {
        use crate::osd::{choose_osd_scale, format_osd_lines, OsdRasterCache, OsdSnapshot};
        use localdesk_core::{FineTextCapturer, VideoEncoder};
        use localdesk_media::{EncoderConfig, EncoderPreference, FfmpegH264Encoder};

        let pct = |sorted: &[f64], q: f64| -> f64 {
            let idx = localdesk_core::percentile_index(sorted.len(), q);
            sorted[idx.min(sorted.len() - 1)]
        };

        let _ = sdl2::hint::set("SDL_HINT_RENDER_VSYNC", "0");
        let _ = sdl2::hint::set("SDL_HINT_RENDER_DRIVER", "opengl");
        let sdl = sdl2::init().expect("SDL init (ensure DISPLAY/XAUTHORITY are set)");
        let video = sdl.video().expect("SDL video");
        let _ = video.gl_set_swap_interval(sdl2::video::SwapInterval::Immediate);

        let w = 2560u32;
        let h = 1440u32;
        let warmup = 30usize;
        let total_frames = 180usize;

        let base = FineTextCapturer::new(w, h);
        let base_bytes = base.base_bgra();
        let stride = (w * 4) as usize;
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 20_000,
            chroma: ChromaFormat::Yuv444,
            preference: EncoderPreference::Auto,
        })
        .expect("video encoder");
        let codec = if enc.name().contains("hevc") {
            VideoCodec::Hevc
        } else {
            VideoCodec::H264
        };
        let mut packets = Vec::with_capacity(total_frames);
        for i in 0..total_frames {
            let split = ((i * 12) % (h as usize)) * stride;
            let mut data = Vec::with_capacity(base_bytes.len());
            data.extend_from_slice(&base_bytes[split..]);
            data.extend_from_slice(&base_bytes[..split]);
            let raw = RawFrame {
                seq: i as u64,
                width: w,
                height: h,
                stride: w * 4,
                format: PixelFormat::Bgra,
                data,
                dirty_rects: Vec::new(),
                capture_us: (i as u64) * 16_666,
            };
            packets.push(enc.encode(&raw, i == 0).unwrap());
        }

        let cursor_rgba = vec![220u8; 32 * 32 * 4];
        let mk_snap = |tick: usize| OsdSnapshot {
            width: w,
            height: h,
            chroma: "4:4:4",
            display_fps: Some(59.8 + (tick % 3) as f64 * 0.1),
            video_bitrate_kbps: Some(12_000.0 + (tick as f64) * 50.0),
            udp_rx_kbps: Some(12_300.0 + (tick as f64) * 50.0),
            udp_tx_kbps: Some(32.0),
            report: None,
            quic_rtt_ms: Some(1.4),
            ping_min_rtt_ms: Some(1.3),
            frames_dropped: 0,
            seq_gap_dropped: 0,
            pli_requests: 0,
            codec_errors: 0,
            recent_frames_dropped: 0,
            recent_pli_requests: 0,
            recent_codec_errors: 0,
            encoder: enc.name().to_string(),
            decoder: "hw".to_string(),
            renderer: "bench".to_string(),
            host_name: "bench-host".to_string(),
            fullscreen: false,
            grabbed: false,
            one_to_one: false,
            host_locked: false,
            reconnect_banner: None,
            monitor_badge: None,
            input_block_reason: None,
        };

        // --- A/B 1: SDL2 Canvas ---
        {
            let mut dec = FfmpegH264Decoder::new_for_codec(codec).unwrap();
            let win = video.window("OSD A/B: SDL", 1280, 720).resizable().build().unwrap();
            let mut canvas = win.into_canvas().accelerated().build().unwrap();
            let tc = canvas.texture_creator();
            let mut tex = tc.create_texture_streaming(PixelFormatEnum::IYUV, w, h).unwrap();
            let mut cur_tex = tc.create_texture_streaming(PixelFormatEnum::RGBA32, 32, 32).unwrap();
            cur_tex.update(None, &cursor_rgba, 32 * 4).unwrap();
            cur_tex.set_blend_mode(sdl2::render::BlendMode::Blend);
            let mut tw = w;
            let mut th = h;
            let mut tfmt = PixelFormat::I420;

            let mut off_prs = Vec::with_capacity(total_frames - warmup);
            for (i, pkt) in packets.iter().enumerate() {
                let raw = dec.decode(pkt).unwrap();
                let ov = ViewCursorOverlay {
                    tex: &cur_tex,
                    shape_w: 32,
                    shape_h: 32,
                    hotspot_x: 2,
                    hotspot_y: 2,
                    norm_x: ((i % 100) as f32) / 100.0,
                    norm_y: (((i * 3) % 100) as f32) / 100.0,
                };
                let t0 = Instant::now();
                let _ = present_frame(
                    &mut canvas,
                    &tc,
                    &mut tex,
                    &mut tw,
                    &mut th,
                    &mut tfmt,
                    &raw,
                    None,
                    Some(&ov),
                )
                .unwrap();
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                if i >= warmup {
                    off_prs.push(dt);
                }
            }

            let mut dec = FfmpegH264Decoder::new_for_codec(codec).unwrap();
            let mut osd_cache = OsdRasterCache::new();
            let mut overlay_osd: Option<CachedOverlayOsd<'_>> = None;
            let mut on_prs = Vec::with_capacity(total_frames - warmup);
            for (i, pkt) in packets.iter().enumerate() {
                let raw = dec.decode(pkt).unwrap();
                let ov = ViewCursorOverlay {
                    tex: &cur_tex,
                    shape_w: 32,
                    shape_h: 32,
                    hotspot_x: 2,
                    hotspot_y: 2,
                    norm_x: ((i % 100) as f32) / 100.0,
                    norm_y: (((i * 3) % 100) as f32) / 100.0,
                };
                let t0 = Instant::now();
                if i % 30 == 0 {
                    let (lw, lh) = canvas.window().size();
                    let (dw, dh) = canvas.output_size().unwrap_or((lw, lh));
                    let rows = format_osd_lines(&mk_snap(i / 30));
                    if osd_cache.update(rows, choose_osd_scale(dw, dh, lw, lh)) {
                        let (ow, oh) = osd_cache.dimensions();
                        if let Some(c) = overlay_osd.as_mut().filter(|c| c.width == ow && c.height == oh) {
                            c.texture.update(None, osd_cache.rgba(), (ow as usize) * 4).unwrap();
                            c.version = osd_cache.version();
                        } else {
                            let mut t = tc.create_texture_streaming(PixelFormatEnum::RGBA32, ow, oh).unwrap();
                            t.update(None, osd_cache.rgba(), (ow as usize) * 4).unwrap();
                            t.set_blend_mode(sdl2::render::BlendMode::Blend);
                            overlay_osd = Some(CachedOverlayOsd {
                                version: osd_cache.version(),
                                width: ow,
                                height: oh,
                                texture: t,
                            });
                        }
                    }
                }
                let osd_ref = overlay_osd.as_ref().map(|c| ViewOsdOverlay {
                    tex: &c.texture,
                    width: c.width,
                    height: c.height,
                });
                let _ = present_frame(
                    &mut canvas,
                    &tc,
                    &mut tex,
                    &mut tw,
                    &mut th,
                    &mut tfmt,
                    &raw,
                    osd_ref.as_ref(),
                    Some(&ov),
                )
                .unwrap();
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                if i >= warmup {
                    on_prs.push(dt);
                }
            }
            off_prs.sort_by(|a, b| a.total_cmp(b));
            on_prs.sort_by(|a, b| a.total_cmp(b));
            let off_p50 = pct(&off_prs, 0.50);
            let off_p95 = pct(&off_prs, 0.95);
            let on_p50 = pct(&on_prs, 0.50);
            let on_p95 = pct(&on_prs, 0.95);
            eprintln!(
                "OSD_AB_SDL   (1440p, 2Hz OSD): OFF P50/P95={off_p50:.3}/{off_p95:.3}ms | ON P50/P95={on_p50:.3}/{on_p95:.3}ms | delta P50={:+.3}ms P95={:+.3}ms",
                on_p50 - off_p50,
                on_p95 - off_p95,
            );
        }

        // --- A/B 2: Linux CUDA-GL zero-copy ---
        #[cfg(target_os = "linux")]
        {
            match crate::cuda_gl::CudaGlPresenter::new(
                &video,
                "OSD A/B: CUDA-GL",
                1280,
                720,
                false,
            ) {
                Ok(mut gl) => {
                    let mut dec = FfmpegH264Decoder::new_for_codec(codec).unwrap();
                    let mut off_prs = Vec::with_capacity(total_frames - warmup);
                    let mut saw_cuda = false;
                    for (i, pkt) in packets.iter().enumerate() {
                        let (frame, _) = dec.decode_frame_with_timestamps(pkt, true).unwrap();
                        let ov = crate::cuda_gl::GlCursorOverlay {
                            shape_version: 1,
                            width: 32,
                            height: 32,
                            rgba: &cursor_rgba,
                            hotspot_x: 2,
                            hotspot_y: 2,
                            norm_x: ((i % 100) as f32) / 100.0,
                            norm_y: (((i * 3) % 100) as f32) / 100.0,
                        };
                        let t0 = Instant::now();
                        match frame {
                            DecodedFrame::Cuda(cu) => {
                                saw_cuda = true;
                                gl.present_cuda(&cu, None, Some(&ov)).unwrap();
                            }
                            DecodedFrame::Cpu(raw) => {
                                gl.present_cpu(&raw, None, Some(&ov)).unwrap();
                            }
                        }
                        let dt = t0.elapsed().as_secs_f64() * 1000.0;
                        if i >= warmup {
                            off_prs.push(dt);
                        }
                    }

                    let mut dec = FfmpegH264Decoder::new_for_codec(codec).unwrap();
                    let mut osd_cache = OsdRasterCache::new();
                    let mut on_prs = Vec::with_capacity(total_frames - warmup);
                    for (i, pkt) in packets.iter().enumerate() {
                        let (frame, _) = dec.decode_frame_with_timestamps(pkt, true).unwrap();
                        let ov = crate::cuda_gl::GlCursorOverlay {
                            shape_version: 1,
                            width: 32,
                            height: 32,
                            rgba: &cursor_rgba,
                            hotspot_x: 2,
                            hotspot_y: 2,
                            norm_x: ((i % 100) as f32) / 100.0,
                            norm_y: (((i * 3) % 100) as f32) / 100.0,
                        };
                        let t0 = Instant::now();
                        if i % 30 == 0 {
                            let (lw, lh) = gl.window().size();
                            let (dw, dh) = gl.window().drawable_size();
                            let rows = format_osd_lines(&mk_snap(i / 30));
                            let _ = osd_cache.update(rows, choose_osd_scale(dw, dh, lw, lh));
                        }
                        let (ow, oh) = osd_cache.dimensions();
                        let hud = crate::cuda_gl::GlHudOverlay {
                            version: osd_cache.version(),
                            width: ow,
                            height: oh,
                            rgba: osd_cache.rgba(),
                        };
                        match frame {
                            DecodedFrame::Cuda(cu) => {
                                gl.present_cuda(&cu, Some(&hud), Some(&ov)).unwrap();
                            }
                            DecodedFrame::Cpu(raw) => {
                                gl.present_cpu(&raw, Some(&hud), Some(&ov)).unwrap();
                            }
                        }
                        let dt = t0.elapsed().as_secs_f64() * 1000.0;
                        if i >= warmup {
                            on_prs.push(dt);
                        }
                    }
                    off_prs.sort_by(|a, b| a.total_cmp(b));
                    on_prs.sort_by(|a, b| a.total_cmp(b));
                    let off_p50 = pct(&off_prs, 0.50);
                    let off_p95 = pct(&off_prs, 0.95);
                    let on_p50 = pct(&on_prs, 0.50);
                    let on_p95 = pct(&on_prs, 0.95);
                    eprintln!(
                        "OSD_AB_CUDAGL(1440p, 2Hz OSD, cuda={saw_cuda}): OFF P50/P95={off_p50:.3}/{off_p95:.3}ms | ON P50/P95={on_p50:.3}/{on_p95:.3}ms | delta P50={:+.3}ms P95={:+.3}ms",
                        on_p50 - off_p50,
                        on_p95 - off_p95,
                    );
                }
                Err(err) => {
                    eprintln!("OSD_AB_CUDAGL skipped: {err}");
                }
            }
        }
    }

    #[tokio::test]
    async fn datagram_cancel_settle_suppresses_18ms_echo_retransmit() {
        use localdesk_transport::{HostIdentity, HostInfo, QuicHost};

        let identity = HostIdentity::generate()
            .unwrap()
            .with_token("135790".to_string());
        let host_info = HostInfo {
            host_name: "dgram-cancel-host".to_string(),
            width: 1280,
            height: 720,
            codec: VideoCodec::H264,
            encoder_name: "libx264".to_string(),
            chroma: ChromaFormat::Yuv420,
        };
        let quic_host = QuicHost::bind("127.0.0.1:0".parse().unwrap(), identity.clone(), host_info)
            .expect("bind QuicHost");
        let addr = quic_host.local_addr().unwrap();

        let accept_task = tokio::spawn(async move { quic_host.accept().await.unwrap() });
        let (client, _) =
            QuicClient::connect(addr, &identity.fingerprint_sha256, "135790", "cancel-test")
                .await
                .unwrap();
        let host_sess = accept_task.await.unwrap();

        let dgram_sender = client.datagram_sender().expect("v2 datagram sender");
        let h_rx = host_sess
            .datagram_receiver()
            .expect("v2 datagram receiver");
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<DatagramMouseCmd>();
        let (ctrl_tx, _ctrl_rx) = mpsc::unbounded_channel::<ControlMsg>();
        let stop = Arc::new(AtomicBool::new(false));

        let loop_handle = tokio::spawn(run_viewer_mouse_datagram_loop(
            dgram_sender,
            cmd_rx,
            ctrl_tx,
            Arc::clone(&stop),
        ));

        // 1. Uncancelled move emits initial datagram + 18ms settle echo with matching seq.
        cmd_tx.send(DatagramMouseCmd::Move(0.20, 0.30)).unwrap();
        let first = tokio::time::timeout(Duration::from_millis(200), h_rx.recv_datagram())
            .await
            .expect("first datagram")
            .unwrap();
        let echo = tokio::time::timeout(Duration::from_millis(200), h_rx.recv_datagram())
            .await
            .expect("settle echo datagram")
            .unwrap();
        assert_eq!(first, echo);
        assert!(matches!(
            first,
            DatagramMsg::MouseMoveAbs { x, y, .. } if (x - 0.20).abs() < 1e-6 && (y - 0.30).abs() < 1e-6
        ));

        // 2. Move followed immediately by CancelSettle sends only initial datagram and skips echo.
        cmd_tx.send(DatagramMouseCmd::Move(0.80, 0.90)).unwrap();
        cmd_tx.send(DatagramMouseCmd::CancelSettle).unwrap();
        let second = tokio::time::timeout(Duration::from_millis(200), h_rx.recv_datagram())
            .await
            .expect("second datagram")
            .unwrap();
        assert!(matches!(
            second,
            DatagramMsg::MouseMoveAbs { x, y, .. } if (x - 0.80).abs() < 1e-6 && (y - 0.90).abs() < 1e-6
        ));
        let unexpected =
            tokio::time::timeout(Duration::from_millis(45), h_rx.recv_datagram()).await;
        assert!(
            unexpected.is_err(),
            "CancelSettle must suppress 18ms settle retransmit, got {unexpected:?}"
        );

        stop.store(true, Ordering::Release);
        drop(cmd_tx);
        let _ = loop_handle.await;
        client.close("done");
    }
}
