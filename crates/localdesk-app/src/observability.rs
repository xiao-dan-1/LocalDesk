use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use localdesk_core::StageSummary;
use localdesk_proto::ChromaFormat;
use localdesk_transport::{default_config_dir, ensure_private_dir, QuicStatsSnapshot};
use serde::{Deserialize, Serialize};
use tracing_subscriber::fmt::{writer::EitherWriter, MakeWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

pub const TELEMETRY_INTERVAL: Duration = Duration::from_secs(5);
pub const SESSION_STATS_CAPACITY: usize = 36_000;
const WRITER_CHANNEL_CAPACITY: usize = 2048;
const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_MAX_FILES: usize = 7;

static TELEMETRY_WRITER: OnceLock<Mutex<Option<AsyncWriterHandle>>> = OnceLock::new();
static LOG_DROPPED_COUNTER: OnceLock<Arc<AtomicU64>> = OnceLock::new();

#[derive(Debug, Clone, Copy)]
pub struct RotatingConfig {
    pub max_bytes: u64,
    pub max_files: usize,
}

impl Default for RotatingConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            max_files: DEFAULT_MAX_FILES,
        }
    }
}

enum WriterCmd {
    Line(Vec<u8>),
    Shutdown,
}

#[derive(Clone)]
struct AsyncWriterHandle {
    tx: SyncSender<WriterCmd>,
    dropped: Arc<AtomicU64>,
}

impl AsyncWriterHandle {
    fn send_line(&self, line: Vec<u8>) {
        if line.is_empty() {
            return;
        }
        match self.tx.try_send(WriterCmd::Line(line)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

struct ManagedWriterThread {
    tx: SyncSender<WriterCmd>,
    join: Option<JoinHandle<()>>,
}

impl ManagedWriterThread {
    fn shutdown(&mut self) {
        let _ = self.tx.send(WriterCmd::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Flushes and shuts down background log and telemetry writers cleanly on drop.
pub struct ObservabilityGuard {
    log_thread: Option<ManagedWriterThread>,
    telemetry_thread: Option<ManagedWriterThread>,
}

impl Drop for ObservabilityGuard {
    fn drop(&mut self) {
        if let Some(lock) = TELEMETRY_WRITER.get() {
            if let Ok(mut guard) = lock.lock() {
                *guard = None;
            }
        }
        if let Some(mut t) = self.telemetry_thread.take() {
            t.shutdown();
        }
        if let Some(mut l) = self.log_thread.take() {
            l.shutdown();
        }
    }
}

/// Non-blocking `MakeWriter` backed by a bounded channel + background rotating file writer.
#[derive(Clone)]
struct NonBlockingRotatingMakeWriter {
    handle: AsyncWriterHandle,
}

impl<'a> MakeWriter<'a> for NonBlockingRotatingMakeWriter {
    type Writer = ChannelLineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        ChannelLineWriter {
            handle: self.handle.clone(),
            buf: Vec::with_capacity(256),
        }
    }
}

struct ChannelLineWriter {
    handle: AsyncWriterHandle,
    buf: Vec<u8>,
}

impl Write for ChannelLineWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ChannelLineWriter {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            self.handle.send_line(std::mem::take(&mut self.buf));
        }
    }
}

struct RotatingFileCore {
    dir: PathBuf,
    prefix: String,
    ext: String,
    cfg: RotatingConfig,
    active_date: String,
    active_path: PathBuf,
    current_bytes: u64,
    next_rotate_at: u64,
    writer: Option<BufWriter<File>>,
}

impl RotatingFileCore {
    fn open(dir: PathBuf, prefix: &str, ext: &str, cfg: RotatingConfig, date: String) -> Result<Self> {
        ensure_private_dir(&dir)?;
        let active_path = dir.join(format!("{prefix}-{date}.{ext}"));
        let (writer, current_bytes) = open_append_private(&active_path)?;
        let max_bytes = cfg.max_bytes.max(1);
        let core = Self {
            dir,
            prefix: prefix.to_string(),
            ext: ext.to_string(),
            cfg: RotatingConfig {
                max_bytes,
                max_files: cfg.max_files.max(1),
            },
            active_date: date,
            active_path,
            current_bytes,
            next_rotate_at: max_bytes,
            writer: Some(writer),
        };
        core.prune_old_files()?;
        Ok(core)
    }

    fn write_record(&mut self, bytes: &[u8], date: &str) -> Result<()> {
        if date != self.active_date {
            self.switch_date(date)?;
        } else if self.writer.is_some()
            && self.current_bytes > 0
            && self.current_bytes.saturating_add(bytes.len() as u64) > self.next_rotate_at
        {
            self.rotate_size()?;
        }

        self.active_writer()?.write_all(bytes)?;
        self.current_bytes = self.current_bytes.saturating_add(bytes.len() as u64);
        Ok(())
    }

    fn active_writer(&mut self) -> Result<&mut BufWriter<File>> {
        match &mut self.writer {
            Some(writer) => Ok(writer),
            slot => {
                let (writer, len) = open_append_private(&self.active_path)?;
                self.current_bytes = len;
                // A failed rename can leave the full file in place. Defer the next attempt.
                self.next_rotate_at = len.saturating_add(self.cfg.max_bytes);
                Ok(slot.insert(writer))
            }
        }
    }

    fn flush(&mut self) -> Result<()> {
        if let Some(writer) = &mut self.writer {
            writer.flush()?;
        }
        Ok(())
    }

    fn switch_date(&mut self, new_date: &str) -> Result<()> {
        self.flush()?;
        let new_path = self.dir.join(format!("{}-{new_date}.{}", self.prefix, self.ext));
        let (new_writer, len) = open_append_private(&new_path)?;
        self.writer = Some(new_writer);
        self.active_date = new_date.to_string();
        self.active_path = new_path;
        self.current_bytes = len;
        self.next_rotate_at = self.cfg.max_bytes;
        self.prune_old_files()
    }

    fn rotate_size(&mut self) -> Result<()> {
        const MAX_ROTATE_SEQ: u32 = 10_000;
        self.flush()?;
        let mut seq = 1u32;
        let rotated = loop {
            if seq > MAX_ROTATE_SEQ {
                self.next_rotate_at = self.current_bytes.saturating_add(self.cfg.max_bytes);
                anyhow::bail!(
                    "exhausted rotated file sequence numbers (> {MAX_ROTATE_SEQ}) in {}",
                    self.dir.display()
                );
            }
            let candidate = self.dir.join(format!(
                "{}-{}.{seq:03}.{}",
                self.prefix, self.active_date, self.ext
            ));
            if !candidate.exists() {
                break candidate;
            }
            seq += 1;
        };

        // Close old handle before rename (required on Windows).
        drop(self.writer.take());
        let rename_res = fs::rename(&self.active_path, &rotated);
        self.active_writer()?;
        rename_res.with_context(|| {
            format!("rotate log {} -> {}", self.active_path.display(), rotated.display())
        })?;
        self.prune_old_files()
    }

    fn prune_old_files(&self) -> Result<()> {
        let mut matched: Vec<((String, u32), PathBuf)> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Some(key) = parse_rotated_name(name, &self.prefix, &self.ext) {
                matched.push((key, path));
            }
        }
        matched.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut remaining = matched.len();
        for (_, path) in matched {
            if remaining <= self.cfg.max_files {
                break;
            }
            if path == self.active_path {
                continue;
            }
            let _ = fs::remove_file(path);
            remaining -= 1;
        }
        Ok(())
    }
}

fn parse_rotated_name(name: &str, prefix: &str, ext: &str) -> Option<(String, u32)> {
    let start = format!("{prefix}-");
    let end = format!(".{ext}");
    let rest = name.strip_prefix(&start)?.strip_suffix(&end)?;
    if rest.len() == 10 && is_yyyy_mm_dd(rest) {
        return Some((rest.to_string(), u32::MAX));
    }
    if rest.len() > 11 && rest.as_bytes()[10] == b'.' {
        let (date, seq_dot) = rest.split_at(10);
        if is_yyyy_mm_dd(date) {
            if let Ok(seq) = seq_dot[1..].parse::<u32>() {
                return Some((date.to_string(), seq));
            }
        }
    }
    None
}

fn is_yyyy_mm_dd(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(|c| c.is_ascii_digit())
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[8..10].iter().all(|c| c.is_ascii_digit())
}

fn open_append_private(path: &Path) -> Result<(BufWriter<File>, u64)> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("open log file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok((BufWriter::new(file), len))
}

fn spawn_rotating_writer(
    dir: PathBuf,
    prefix: &'static str,
    ext: &'static str,
    cfg: RotatingConfig,
    thread_name: &'static str,
) -> Result<(AsyncWriterHandle, ManagedWriterThread)> {
    let today = format_utc_date(unix_now_secs());
    let mut core = RotatingFileCore::open(dir, prefix, ext, cfg, today)?;
    let (tx, rx) = mpsc::sync_channel::<WriterCmd>(WRITER_CHANNEL_CAPACITY);
    let dropped = Arc::new(AtomicU64::new(0));
    let join = thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let mut reported_err = false;
            loop {
                match rx.recv() {
                    Ok(WriterCmd::Line(first)) => {
                        let date = format_utc_date(unix_now_secs());
                        if let Err(err) = core.write_record(&first, &date) {
                            if !reported_err {
                                reported_err = true;
                                eprintln!("localdesk {prefix} writer error: {err}");
                            }
                        }
                        let mut shutdown = false;
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                WriterCmd::Line(next) => {
                                    let d = format_utc_date(unix_now_secs());
                                    if let Err(err) = core.write_record(&next, &d) {
                                        if !reported_err {
                                            reported_err = true;
                                            eprintln!("localdesk {prefix} writer error: {err}");
                                        }
                                    }
                                }
                                WriterCmd::Shutdown => {
                                    shutdown = true;
                                    break;
                                }
                            }
                        }
                        let _ = core.flush();
                        if shutdown {
                            break;
                        }
                    }
                    Ok(WriterCmd::Shutdown) | Err(_) => {
                        let _ = core.flush();
                        break;
                    }
                }
            }
        })
        .with_context(|| format!("spawn {thread_name} thread"))?;

    let handle = AsyncWriterHandle {
        tx: tx.clone(),
        dropped,
    };
    let managed = ManagedWriterThread {
        tx,
        join: Some(join),
    };
    Ok((handle, managed))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsoleLog {
    Stdout,
    Stderr,
}

/// Initializes terminal + non-blocking rotating file logging and the JSONL telemetry sink.
pub fn init_observability(
    log_level: Option<&str>,
    explicit_log_dir: Option<PathBuf>,
    console: ConsoleLog,
) -> Result<ObservabilityGuard> {
    let filter = match log_level {
        Some(lvl) => EnvFilter::try_new(lvl)
            .with_context(|| format!("invalid --log-level '{lvl}'"))?,
        None => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
    };

    let cfg = RotatingConfig::default();
    let explicit_provided = explicit_log_dir.is_some();
    let target_dir = explicit_log_dir.or_else(|| default_config_dir().map(|d| d.join("logs")));

    let mut log_handle: Option<AsyncWriterHandle> = None;
    let mut guard = ObservabilityGuard {
        log_thread: None,
        telemetry_thread: None,
    };

    if let Some(dir) = target_dir {
        match spawn_rotating_writer(
            dir.clone(),
            "localdesk",
            "log",
            cfg,
            "localdesk-log-writer",
        ) {
            Ok((lh, lt)) => {
                let _ = LOG_DROPPED_COUNTER.set(Arc::clone(&lh.dropped));
                log_handle = Some(lh);
                guard.log_thread = Some(lt);

                match spawn_rotating_writer(
                    dir,
                    "telemetry",
                    "jsonl",
                    cfg,
                    "localdesk-telemetry-writer",
                ) {
                    Ok((th, tt)) => {
                        let slot = TELEMETRY_WRITER.get_or_init(|| Mutex::new(None));
                        if let Ok(mut g) = slot.lock() {
                            *g = Some(th);
                        }
                        guard.telemetry_thread = Some(tt);
                    }
                    Err(err) if explicit_provided => return Err(err),
                    Err(err) => {
                        eprintln!("WARNING: disabled telemetry JSONL writer: {err}");
                    }
                }
            }
            Err(err) if explicit_provided => return Err(err),
            Err(err) => {
                eprintln!("WARNING: disabled file logger, falling back to terminal only: {err}");
            }
        }
    }

    let file_layer = log_handle.map(|handle| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(NonBlockingRotatingMakeWriter { handle })
    });

    let terminal = tracing_subscriber::fmt::layer()
        .with_ansi(console_ansi_enabled())
        .with_writer(move || match console {
            ConsoleLog::Stdout => EitherWriter::A(io::stdout()),
            ConsoleLog::Stderr => EitherWriter::B(io::stderr()),
        });
    tracing_subscriber::registry()
        .with(filter)
        .with(terminal)
        .with(file_layer)
        .try_init()
        .context("initialize tracing subscriber")?;

    Ok(guard)
}

#[cfg(target_os = "windows")]
fn console_ansi_enabled() -> bool {
    crate::win_console::enable_ansi_and_disable_quick_edit()
}

#[cfg(not(target_os = "windows"))]
fn console_ansi_enabled() -> bool {
    true
}

pub fn log_dropped_events() -> u64 {
    LOG_DROPPED_COUNTER
        .get()
        .map(|c| c.load(Ordering::Relaxed))
        .unwrap_or(0)
}

pub fn emit_telemetry(summary: &TelemetrySummary) {
    let Some(lock) = TELEMETRY_WRITER.get() else {
        return;
    };
    let handle = lock.lock().ok().and_then(|g| g.clone());
    if let Some(h) = handle {
        match summary.to_json_line() {
            Ok(mut line) => {
                line.push('\n');
                h.send_line(line.into_bytes());
            }
            Err(err) => {
                h.dropped.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(%err, "failed to serialize telemetry record");
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BackpressureSummary {
    pub frames_dropped: u64,
    pub queue_overwrites: u64,
    pub queue_backpressure: u64,
    pub seq_gap_dropped: u64,
    pub codec_errors: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TransportSummary {
    pub video_bytes: u64,
    #[serde(serialize_with = "ser_finite_f64")]
    pub bitrate_kbps: f64,
    pub idr_frames: u64,
    pub pli_requests: u64,
    pub pli_user: u64,
    pub pli_auto: u64,
    pub pli_deferred: u64,
    pub pli_network: u64,
    pub pli_consumer: u64,
    #[serde(serialize_with = "ser_finite_f64")]
    pub quic_rtt_ms: f64,
    #[serde(serialize_with = "ser_finite_f64")]
    pub quic_min_rtt_ms: f64,
    pub quic_lost_packets: u64,
    pub quic_lost_bytes: u64,
    pub quic_sent_packets: u64,
    #[serde(serialize_with = "ser_finite_f64")]
    pub quic_loss_rate_pct: f64,
    pub quic_congestion_events: u64,
    pub quic_udp_tx_bytes: u64,
    pub quic_udp_rx_bytes: u64,
}

impl TransportSummary {
    pub fn from_quic(
        quic: &QuicStatsSnapshot,
        video_bytes: u64,
        span_ms: u64,
        idr_frames: u64,
        pli_requests: u64,
    ) -> Self {
        let bitrate_kbps = if span_ms > 0 {
            (video_bytes as f64) * 8.0 / (span_ms as f64)
        } else {
            0.0
        };
        let quic_loss_rate_pct = if quic.sent_packets > 0 {
            (quic.lost_packets as f64) * 100.0 / (quic.sent_packets as f64)
        } else {
            0.0
        };
        Self {
            video_bytes,
            bitrate_kbps,
            idr_frames,
            pli_requests,
            pli_user: 0,
            pli_auto: 0,
            pli_deferred: 0,
            pli_network: 0,
            pli_consumer: 0,
            quic_rtt_ms: quic.rtt_us as f64 / 1000.0,
            quic_min_rtt_ms: quic.min_rtt_us as f64 / 1000.0,
            quic_lost_packets: quic.lost_packets,
            quic_lost_bytes: quic.lost_bytes,
            quic_sent_packets: quic.sent_packets,
            quic_loss_rate_pct,
            quic_congestion_events: quic.congestion_events,
            quic_udp_tx_bytes: quic.udp_tx_bytes,
            quic_udp_rx_bytes: quic.udp_rx_bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TelemetrySummary {
    pub schema_version: u32,
    pub ts_utc: String,
    pub event: &'static str,
    pub session_id: u64,
    pub version: &'static str,
    pub role: &'static str,
    pub mode: &'static str,
    pub peer: String,
    pub width: u32,
    pub height: u32,
    pub chroma: &'static str,
    pub encoder: String,
    pub decoder: Option<String>,
    pub elapsed_ms: u64,
    pub window_ms: u64,
    pub encode_ms: StageSummary,
    pub net_ms: Option<StageSummary>,
    pub decode_ms: Option<StageSummary>,
    pub decode_queue_ms: Option<StageSummary>,
    pub decode_exec_ms: Option<StageSummary>,
    pub present_ms: Option<StageSummary>,
    pub total_ms: Option<StageSummary>,
    pub clock_offset_us: i64,
    pub ping_min_rtt_ms: Option<f64>,
    pub frames: u64,
    pub stats_samples: u64,
    pub stats_truncated: bool,
    pub fps: f64,
    pub inter_frame_jitter_ms: StageSummary,
    pub active_jitter_ms: Option<StageSummary>,
    pub active_jitter_samples: u64,
    pub transit_jitter_ms: Option<StageSummary>,
    pub backpressure: BackpressureSummary,
    pub transport: TransportSummary,
    pub log_dropped_events: u64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct StageSummaryJson {
    #[serde(serialize_with = "ser_opt_finite_f64")]
    pub p50: Option<f64>,
    #[serde(serialize_with = "ser_opt_finite_f64")]
    pub p95: Option<f64>,
    #[serde(serialize_with = "ser_opt_finite_f64")]
    pub p99: Option<f64>,
}

impl From<StageSummary> for StageSummaryJson {
    fn from(s: StageSummary) -> Self {
        Self {
            p50: Some(s.p50_ms),
            p95: Some(s.p95_ms),
            p99: Some(s.p99_ms),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct LatencyBreakdownJson {
    pub encode: Option<StageSummaryJson>,
    pub net: Option<StageSummaryJson>,
    pub decode: Option<StageSummaryJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_queue: Option<StageSummaryJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_exec: Option<StageSummaryJson>,
    pub present: Option<StageSummaryJson>,
    pub total: Option<StageSummaryJson>,
}

/// Shared wire schema serialized by `observability` and deserialized by `telemetry_check`
/// to prevent write/read schema drift.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TelemetryJsonRecord {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub ts_utc: String,
    pub event: String,
    #[serde(default)]
    pub session_id: u64,
    #[serde(default = "default_unknown_str")]
    pub version: String,
    pub role: String,
    #[serde(default = "default_unknown_str")]
    pub mode: String,
    #[serde(default)]
    pub peer: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default = "default_unknown_str")]
    pub chroma: String,
    #[serde(default)]
    pub encoder: Option<String>,
    #[serde(default)]
    pub decoder: Option<String>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub window_ms: u64,
    #[serde(default)]
    pub latency_ms: Option<LatencyBreakdownJson>,
    #[serde(default)]
    pub clock_offset_us: i64,
    #[serde(default, serialize_with = "ser_opt_finite_f64")]
    pub ping_min_rtt_ms: Option<f64>,
    #[serde(default)]
    pub frames: u64,
    #[serde(default)]
    pub stats_samples: Option<u64>,
    #[serde(default)]
    pub stats_truncated: Option<bool>,
    #[serde(default, serialize_with = "ser_finite_f64")]
    pub fps: f64,
    #[serde(default)]
    pub inter_frame_jitter_ms: Option<StageSummaryJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_jitter_ms: Option<StageSummaryJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_jitter_samples: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transit_jitter_ms: Option<StageSummaryJson>,
    pub backpressure: BackpressureSummary,
    pub transport: TransportSummary,
    #[serde(default)]
    pub log_dropped_events: u64,
}

fn default_schema_version() -> u32 {
    1
}

fn default_unknown_str() -> String {
    "unknown".to_string()
}

fn ser_finite_f64<S: serde::Serializer>(val: &f64, serializer: S) -> std::result::Result<S::Ok, S::Error> {
    let finite = if val.is_finite() { *val } else { 0.0 };
    serializer.serialize_f64(finite)
}

fn ser_opt_finite_f64<S: serde::Serializer>(
    val: &Option<f64>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    match val {
        Some(v) => ser_finite_f64(v, serializer),
        None => serializer.serialize_none(),
    }
}

struct TwoDecimalFormatter;

impl serde_json::ser::Formatter for TwoDecimalFormatter {
    #[inline]
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        write!(writer, "{value:.2}")
    }
}

impl TelemetrySummary {
    fn to_wire_record(&self) -> TelemetryJsonRecord {
        TelemetryJsonRecord {
            schema_version: self.schema_version,
            ts_utc: self.ts_utc.clone(),
            event: self.event.to_string(),
            session_id: self.session_id,
            version: self.version.to_string(),
            role: self.role.to_string(),
            mode: self.mode.to_string(),
            peer: self.peer.clone(),
            width: self.width,
            height: self.height,
            chroma: self.chroma.to_string(),
            encoder: Some(self.encoder.clone()),
            decoder: self.decoder.clone(),
            elapsed_ms: self.elapsed_ms,
            window_ms: self.window_ms,
            latency_ms: Some(LatencyBreakdownJson {
                encode: Some(self.encode_ms.into()),
                net: self.net_ms.map(Into::into),
                decode: self.decode_ms.map(Into::into),
                decode_queue: self.decode_queue_ms.map(Into::into),
                decode_exec: self.decode_exec_ms.map(Into::into),
                present: self.present_ms.map(Into::into),
                total: self.total_ms.map(Into::into),
            }),
            clock_offset_us: self.clock_offset_us,
            ping_min_rtt_ms: self.ping_min_rtt_ms,
            frames: self.frames,
            stats_samples: Some(self.stats_samples),
            stats_truncated: Some(self.stats_truncated),
            fps: self.fps,
            inter_frame_jitter_ms: Some(self.inter_frame_jitter_ms.into()),
            active_jitter_ms: self.active_jitter_ms.map(Into::into),
            active_jitter_samples: Some(self.active_jitter_samples),
            transit_jitter_ms: self.transit_jitter_ms.map(Into::into),
            backpressure: self.backpressure.clone(),
            transport: self.transport.clone(),
            log_dropped_events: self.log_dropped_events,
        }
    }

    pub fn to_json_line(&self) -> Result<String> {
        let mut buf = Vec::with_capacity(768);
        let mut ser = serde_json::Serializer::with_formatter(&mut buf, TwoDecimalFormatter);
        self.to_wire_record().serialize(&mut ser)?;
        String::from_utf8(buf).context("invalid UTF-8 in telemetry JSON")
    }
}

pub fn chroma_tag(chroma: ChromaFormat) -> &'static str {
    match chroma {
        ChromaFormat::Yuv420 => "4:2:0",
        ChromaFormat::Yuv444 => "4:4:4",
    }
}

/// Returns `true` if `name` identifies a hardware-accelerated video encoder backend.
pub fn is_hardware_encoder(name: &str) -> bool {
    localdesk_media::CodecBackend::from_encoder_name(name).is_hardware()
}

/// Returns `true` if `name` identifies a hardware-accelerated video decoder backend.
pub fn is_hardware_decoder(name: &str) -> bool {
    localdesk_media::CodecBackend::from_decoder_name(name).is_hardware()
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Converts Unix epoch seconds to UTC `YYYY-MM-DD` via Howard Hinnant's civil-from-days formula.
pub fn format_utc_date(unix_secs: u64) -> String {
    let days = unix_secs / 86_400;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Converts Unix epoch milliseconds to RFC 3339 UTC timestamp `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_utc_rfc3339_ms(unix_ms: u64) -> String {
    let total_secs = unix_ms / 1000;
    let ms = unix_ms % 1000;
    let days = total_secs / 86_400;
    let sod = total_secs % 86_400;
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{ms:03}Z")
}

fn civil_from_days(days_since_epoch: u64) -> (i64, u32, u32) {
    let z = days_since_epoch as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "localdesk_obs_{label}_{}_{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn utc_date_and_rfc3339_formatting_handles_epoch_leap_and_modern_dates() {
        assert_eq!(format_utc_date(0), "1970-01-01");
        assert_eq!(format_utc_rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        // 2024-02-29T12:34:56.789Z (leap day: 19782 days after 1970-01-01)
        let leap_ms = ((19_782 * 86_400) + (12 * 3600) + (34 * 60) + 56) * 1000 + 789;
        assert_eq!(format_utc_date(leap_ms / 1000), "2024-02-29");
        assert_eq!(format_utc_rfc3339_ms(leap_ms), "2024-02-29T12:34:56.789Z");
        // 2026-12-12T00:00:00.000Z (20799 days after 1970-01-01)
        assert_eq!(format_utc_date(20_799 * 86_400), "2026-12-12");
    }

    #[test]
    fn size_and_daily_rotation_enforces_max_files() {
        let dir = unique_temp_dir("rotate");
        let cfg = RotatingConfig {
            max_bytes: 50,
            max_files: 3,
        };
        let mut core =
            RotatingFileCore::open(dir.clone(), "localdesk", "log", cfg, "2026-12-11".to_string())
                .expect("open core");
        for i in 0..8u32 {
            let line = format!("line-{i:02}-payload-bytes-for-rotation-check\n");
            core.write_record(line.as_bytes(), "2026-12-11")
                .expect("write day1");
        }
        core.write_record(b"day2-rollover-record\n", "2026-12-12")
            .expect("write day2");
        core.flush().expect("flush");

        let files: Vec<String> = fs::read_dir(&dir)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            files.len() <= 3,
            "expected at most 3 rotated files, found {files:?}"
        );
        assert!(
            files.contains(&"localdesk-2026-12-12.log".to_string()),
            "missing active day2 log in {files:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nonblocking_channel_drops_excess_without_blocking() {
        let (tx, _rx) = mpsc::sync_channel::<WriterCmd>(2);
        let dropped = Arc::new(AtomicU64::new(0));
        let handle = AsyncWriterHandle {
            tx,
            dropped: Arc::clone(&dropped),
        };
        for i in 0..5 {
            handle.send_line(format!("event-{i}\n").into_bytes());
        }
        assert_eq!(dropped.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn telemetry_json_line_escapes_strings_and_clamps_non_finite_floats() -> Result<()> {
        let summary = TelemetrySummary {
            schema_version: 1,
            ts_utc: "2026-12-12T13:15:00.042Z".to_string(),
            event: "interval",
            session_id: 7,
            version: "1.0.0",
            role: "viewer",
            mode: "sdl",
            peer: "host\"win\\1\nctrl\x07".to_string(),
            width: 1920,
            height: 1080,
            chroma: "4:4:4",
            encoder: "h264_nvenc".to_string(),
            decoder: Some("ffmpeg-h264".to_string()),
            elapsed_ms: 5000,
            window_ms: 5000,
            encode_ms: StageSummary {
                p50_ms: 4.1,
                p95_ms: 6.2,
                p99_ms: 7.3,
            },
            net_ms: Some(StageSummary {
                p50_ms: 1.2,
                p95_ms: 2.3,
                p99_ms: 3.4,
            }),
            decode_ms: Some(StageSummary {
                p50_ms: 5.0,
                p95_ms: 8.0,
                p99_ms: 9.0,
            }),
            decode_queue_ms: Some(StageSummary {
                p50_ms: 1.0,
                p95_ms: 2.0,
                p99_ms: 2.5,
            }),
            decode_exec_ms: Some(StageSummary {
                p50_ms: 4.0,
                p95_ms: 6.0,
                p99_ms: 6.5,
            }),
            present_ms: Some(StageSummary {
                p50_ms: 0.4,
                p95_ms: 0.9,
                p99_ms: 1.1,
            }),
            total_ms: Some(StageSummary {
                p50_ms: 10.7,
                p95_ms: 17.4,
                p99_ms: 20.8,
            }),
            clock_offset_us: -770_000,
            ping_min_rtt_ms: Some(f64::NAN),
            frames: 300,
            stats_samples: 300,
            stats_truncated: false,
            fps: 60.0,
            inter_frame_jitter_ms: StageSummary {
                p50_ms: 0.5,
                p95_ms: 1.2,
                p99_ms: 1.8,
            },
            active_jitter_ms: Some(StageSummary {
                p50_ms: 0.4,
                p95_ms: 0.9,
                p99_ms: 1.3,
            }),
            active_jitter_samples: 298,
            transit_jitter_ms: Some(StageSummary { p50_ms: 0.0, p95_ms: 1.25, p99_ms: 9.8 }),
            backpressure: BackpressureSummary::default(),
            transport: TransportSummary {
                video_bytes: 7_500_000,
                bitrate_kbps: f64::INFINITY,
                idr_frames: 5,
                pli_requests: 0,
                pli_user: 0,
                pli_auto: 0,
                pli_deferred: 0,
                pli_network: 0,
                pli_consumer: 0,
                quic_rtt_ms: 1.5,
                quic_min_rtt_ms: 1.1,
                quic_lost_packets: 1,
                quic_lost_bytes: 1200,
                quic_sent_packets: 1000,
                quic_loss_rate_pct: 0.1,
                quic_congestion_events: 0,
                quic_udp_tx_bytes: 7_600_000,
                quic_udp_rx_bytes: 12_000,
            },
            log_dropped_events: 0,
        };
        let line = summary.to_json_line()?;
        assert!(line.contains("\"peer\":\"host\\\"win\\\\1\\nctrl\\u0007\""));
        assert!(line.contains("\"ping_min_rtt_ms\":0.00"));
        assert!(line.contains("\"bitrate_kbps\":0.00"));
        assert!(line.contains("\"stats_samples\":300"));
        assert!(line.contains("\"stats_truncated\":false"));
        assert!(!line.contains("NaN"));
        assert!(!line.contains("inf"));

        let parsed: TelemetryJsonRecord =
            serde_json::from_str(&line).expect("serde_json round-trip parses TelemetrySummary");
        assert_eq!(parsed.transit_jitter_ms.unwrap().p95, Some(1.25));
        let legacy = TelemetrySummary { transit_jitter_ms: None, ..summary }.to_json_line()?;
        assert!(!legacy.contains("transit_jitter_ms"));
        assert!(serde_json::from_str::<TelemetryJsonRecord>(&legacy).unwrap().transit_jitter_ms.is_none());
        assert_eq!(parsed.session_id, 7);
        assert_eq!(parsed.peer, "host\"win\\1\nctrl\x07");
        assert_eq!(parsed.ping_min_rtt_ms, Some(0.0));
        assert_eq!(parsed.stats_samples, Some(300));
        assert_eq!(parsed.stats_truncated, Some(false));
        assert_eq!(parsed.latency_ms.unwrap().encode.unwrap().p95, Some(6.2));
        Ok(())
    }

    #[test]
    fn hardware_codec_classification_identifies_hw_and_sw_backends() {
        assert!(is_hardware_encoder("hevc_nvenc"));
        assert!(is_hardware_encoder("h264_nvenc"));
        assert!(is_hardware_encoder("h264_vaapi"));
        assert!(!is_hardware_encoder("libx264"));
        assert!(!is_hardware_encoder("libx265"));
        assert!(!is_hardware_encoder("unknown"));
        assert!(!is_hardware_encoder(""));

        assert!(is_hardware_decoder("hevc-cuda"));
        assert!(is_hardware_decoder("h264-cuda"));
        assert!(is_hardware_decoder("hevc-d3d11va"));
        assert!(is_hardware_decoder("hevc-vaapi"));
        assert!(!is_hardware_decoder("h264-sw"));
        assert!(!is_hardware_decoder("hevc-sw"));
        assert!(!is_hardware_decoder("unknown"));
        assert!(!is_hardware_decoder(""));
    }

    #[test]
    fn failed_reopen_never_redirects_later_records_to_a_placeholder() {
        let dir = unique_temp_dir("reopen");
        let cfg = RotatingConfig { max_bytes: 16, max_files: 3 };
        let date = "2026-12-13";
        let mut core = RotatingFileCore::open(dir.clone(), "localdesk", "log", cfg, date.into())
            .unwrap();
        core.write_record(b"init\n", date).unwrap();
        let original = core.active_path.clone();

        // A missing parent forces both rename and reopen to fail, even as root.
        let offline = dir.join("offline");
        core.active_path = offline.join(original.file_name().unwrap());
        assert!(core.write_record(b"trigger rotation\n", date).is_err());
        assert_eq!(fs::read(&original).unwrap(), b"init\n");
        fs::create_dir(&offline).unwrap();
        core.write_record(b"next\n", date).unwrap();
        core.flush().unwrap();
        assert_eq!(fs::read(&core.active_path).unwrap(), b"next\n");
        assert_eq!(core.current_bytes, 5);
        drop(core);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotate_size_failure_backs_off_and_cleans_temp_file() {
        let unique = format!(
            "localdesk-obs-rotate-fail-{}-{}",
            std::process::id(),
            unix_now_ms()
        );
        let dir = std::env::temp_dir().join(unique);
        let cfg = RotatingConfig {
            max_bytes: 16,
            max_files: 3,
        };
        let mut core = RotatingFileCore::open(dir.clone(), "localdesk", "log", cfg, "2026-12-13".into())
            .expect("open log core");
        // First write brings current_bytes > 0 so next write past 16B attempts rotation.
        core.write_record(b"init\n", "2026-12-13")
            .expect("initial write");
        fs::create_dir_all(dir.join("localdesk-2026-12-13.001.log")).unwrap();
        core.write_record(b"12345678901234567\n", "2026-12-13")
            .expect("write past 16 bytes advances seq past blocking dir");
        assert!(dir.join("localdesk-2026-12-13.002.log").exists());

        // Now force rename() to fail (active_path removed before rotate) and verify next_rotate_at backs off cleanly.
        fs::remove_file(dir.join("localdesk-2026-12-13.log")).unwrap();
        core.current_bytes = 32;
        assert!(core.write_record(b"trigger-fail\n", "2026-12-13").is_err());
        assert_eq!(core.next_rotate_at, core.current_bytes + cfg.max_bytes);
        assert!(
            core.write_record(b"succeeds-without-thrashing\n", "2026-12-13").is_ok(),
            "subsequent write must not thrash rename until backed-off threshold"
        );
        let leftover_tmp = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!leftover_tmp, "temp file leaked after rotation");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn observability_guard_drops_cleanly_without_hanging_on_second_init() {
        let unique = format!(
            "localdesk-obs-reinit-{}-{}",
            std::process::id(),
            unix_now_ms()
        );
        let dir = std::env::temp_dir().join(unique);
        let g1 = init_observability(Some("warn"), Some(dir.clone()), ConsoleLog::Stdout);
        let g2 = init_observability(Some("warn"), Some(dir.clone()), ConsoleLog::Stderr);
        // Whichever call loses the global tracing init race must fail cleanly and clean its threads.
        assert!(g1.is_ok() || g2.is_ok());
        assert!(g1.is_err() || g2.is_err());
        drop(g1);
        drop(g2);
        let _ = fs::remove_dir_all(&dir);
    }
}
