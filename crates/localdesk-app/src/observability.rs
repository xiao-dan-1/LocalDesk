use std::fmt::Write as _;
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
use localdesk_transport::{default_config_dir, QuicStatsSnapshot};
use tracing_subscriber::fmt::MakeWriter;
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
    writer: BufWriter<File>,
}

impl RotatingFileCore {
    fn open(dir: PathBuf, prefix: &str, ext: &str, cfg: RotatingConfig, date: String) -> Result<Self> {
        ensure_private_dir(&dir)?;
        let active_path = dir.join(format!("{prefix}-{date}.{ext}"));
        let (writer, current_bytes) = open_append_private(&active_path)?;
        let core = Self {
            dir,
            prefix: prefix.to_string(),
            ext: ext.to_string(),
            cfg: RotatingConfig {
                max_bytes: cfg.max_bytes.max(1),
                max_files: cfg.max_files.max(1),
            },
            active_date: date,
            active_path,
            current_bytes,
            writer,
        };
        core.prune_old_files()?;
        Ok(core)
    }

    fn write_record(&mut self, bytes: &[u8], date: &str) -> Result<()> {
        if date != self.active_date {
            self.switch_date(date)?;
        } else if self.current_bytes > 0
            && self.current_bytes.saturating_add(bytes.len() as u64) > self.cfg.max_bytes
        {
            self.rotate_size()?;
        }

        self.writer.write_all(bytes)?;
        self.current_bytes = self.current_bytes.saturating_add(bytes.len() as u64);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }

    fn switch_date(&mut self, new_date: &str) -> Result<()> {
        self.writer.flush()?;
        let new_path = self.dir.join(format!("{}-{new_date}.{}", self.prefix, self.ext));
        let (new_writer, len) = open_append_private(&new_path)?;
        self.writer = new_writer;
        self.active_date = new_date.to_string();
        self.active_path = new_path;
        self.current_bytes = len;
        self.prune_old_files()
    }

    fn rotate_size(&mut self) -> Result<()> {
        self.writer.flush()?;
        let mut seq = 1u32;
        loop {
            let rotated = self.dir.join(format!(
                "{}-{}.{seq:03}.{}",
                self.prefix, self.active_date, self.ext
            ));
            if !rotated.exists() {
                // Close old handle before rename (required on Windows).
                let tmp = self.dir.join(format!(
                    ".{}-{}.tmp.{}.{}",
                    self.prefix,
                    self.active_date,
                    std::process::id(),
                    self.ext
                ));
                let (placeholder, _) = open_append_private(&tmp)?;
                let old = std::mem::replace(&mut self.writer, placeholder);
                drop(old);
                let _ = fs::rename(&self.active_path, &rotated);
                let (fresh, len) = open_append_private(&self.active_path)?;
                self.writer = fresh;
                self.current_bytes = len;
                let _ = fs::remove_file(&tmp);
                break;
            }
            seq = seq.saturating_add(1);
        }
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
    let file = OpenOptions::new()
        .create(true)
        .append(true)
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

fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("create log directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
    }
    Ok(())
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

/// Initializes terminal + non-blocking rotating file logging and the JSONL telemetry sink.
pub fn init_observability(
    log_level: Option<&str>,
    explicit_log_dir: Option<PathBuf>,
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
    let mut log_thread: Option<ManagedWriterThread> = None;
    let mut telemetry_thread: Option<ManagedWriterThread> = None;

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
                log_thread = Some(lt);

                match spawn_rotating_writer(
                    dir,
                    "telemetry",
                    "jsonl",
                    cfg,
                    "localdesk-telemetry-writer",
                ) {
                    Ok((th, tt)) => {
                        let slot = TELEMETRY_WRITER.get_or_init(|| Mutex::new(None));
                        if let Ok(mut guard) = slot.lock() {
                            *guard = Some(th);
                        }
                        telemetry_thread = Some(tt);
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

    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(file_layer)
        .try_init()
        .context("initialize tracing subscriber")?;

    Ok(ObservabilityGuard {
        log_thread,
        telemetry_thread,
    })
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
        let mut line = summary.to_json_line().into_bytes();
        line.push(b'\n');
        h.send_line(line);
    }
}

#[derive(Debug, Clone, Default)]
pub struct BackpressureSummary {
    pub frames_dropped: u64,
    pub queue_overwrites: u64,
    pub queue_backpressure: u64,
    pub seq_gap_dropped: u64,
    pub codec_errors: u64,
}

#[derive(Debug, Clone, Default)]
pub struct TransportSummary {
    pub video_bytes: u64,
    pub bitrate_kbps: f64,
    pub idr_frames: u64,
    pub pli_requests: u64,
    pub quic_rtt_ms: f64,
    pub quic_min_rtt_ms: f64,
    pub quic_lost_packets: u64,
    pub quic_lost_bytes: u64,
    pub quic_sent_packets: u64,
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
    pub present_ms: Option<StageSummary>,
    pub total_ms: Option<StageSummary>,
    pub clock_offset_us: i64,
    pub ping_min_rtt_ms: Option<f64>,
    pub frames: u64,
    pub stats_samples: u64,
    pub stats_truncated: bool,
    pub fps: f64,
    pub inter_frame_jitter_ms: StageSummary,
    pub backpressure: BackpressureSummary,
    pub transport: TransportSummary,
    pub log_dropped_events: u64,
}

impl TelemetrySummary {
    pub fn to_json_line(&self) -> String {
        let mut out = String::with_capacity(768);
        out.push('{');
        let _ = write!(
            out,
            "\"schema_version\":{},\"ts_utc\":",
            self.schema_version
        );
        push_json_str(&mut out, &self.ts_utc);
        out.push_str(",\"event\":");
        push_json_str(&mut out, self.event);
        let _ = write!(out, ",\"session_id\":{},\"version\":", self.session_id);
        push_json_str(&mut out, self.version);
        out.push_str(",\"role\":");
        push_json_str(&mut out, self.role);
        out.push_str(",\"mode\":");
        push_json_str(&mut out, self.mode);
        out.push_str(",\"peer\":");
        push_json_str(&mut out, &self.peer);
        let _ = write!(
            out,
            ",\"width\":{},\"height\":{},\"chroma\":",
            self.width, self.height
        );
        push_json_str(&mut out, self.chroma);
        out.push_str(",\"encoder\":");
        push_json_str(&mut out, &self.encoder);
        out.push_str(",\"decoder\":");
        push_opt_str(&mut out, self.decoder.as_deref());
        let _ = write!(
            out,
            ",\"elapsed_ms\":{},\"window_ms\":{},\"latency_ms\":{{\"encode\":",
            self.elapsed_ms, self.window_ms
        );
        push_stage_summary(&mut out, &self.encode_ms);
        out.push_str(",\"net\":");
        push_opt_stage_summary(&mut out, self.net_ms.as_ref());
        out.push_str(",\"decode\":");
        push_opt_stage_summary(&mut out, self.decode_ms.as_ref());
        out.push_str(",\"present\":");
        push_opt_stage_summary(&mut out, self.present_ms.as_ref());
        out.push_str(",\"total\":");
        push_opt_stage_summary(&mut out, self.total_ms.as_ref());
        let _ = write!(out, "}},\"clock_offset_us\":{},\"ping_min_rtt_ms\":", self.clock_offset_us);
        match self.ping_min_rtt_ms {
            Some(v) => push_f64_2(&mut out, v),
            None => out.push_str("null"),
        }
        let _ = write!(
            out,
            ",\"frames\":{},\"stats_samples\":{},\"stats_truncated\":{},\"fps\":",
            self.frames, self.stats_samples, self.stats_truncated
        );
        push_f64_2(&mut out, self.fps);
        out.push_str(",\"inter_frame_jitter_ms\":");
        push_stage_summary(&mut out, &self.inter_frame_jitter_ms);
        let _ = write!(
            out,
            ",\"backpressure\":{{\"frames_dropped\":{},\"queue_overwrites\":{},\"queue_backpressure\":{},\"seq_gap_dropped\":{},\"codec_errors\":{}}}",
            self.backpressure.frames_dropped,
            self.backpressure.queue_overwrites,
            self.backpressure.queue_backpressure,
            self.backpressure.seq_gap_dropped,
            self.backpressure.codec_errors,
        );
        let _ = write!(
            out,
            ",\"transport\":{{\"video_bytes\":{},\"bitrate_kbps\":",
            self.transport.video_bytes
        );
        push_f64_2(&mut out, self.transport.bitrate_kbps);
        let _ = write!(
            out,
            ",\"idr_frames\":{},\"pli_requests\":{},\"quic_rtt_ms\":",
            self.transport.idr_frames, self.transport.pli_requests
        );
        push_f64_2(&mut out, self.transport.quic_rtt_ms);
        out.push_str(",\"quic_min_rtt_ms\":");
        push_f64_2(&mut out, self.transport.quic_min_rtt_ms);
        let _ = write!(
            out,
            ",\"quic_lost_packets\":{},\"quic_lost_bytes\":{},\"quic_sent_packets\":{},\"quic_loss_rate_pct\":",
            self.transport.quic_lost_packets,
            self.transport.quic_lost_bytes,
            self.transport.quic_sent_packets
        );
        push_f64_2(&mut out, self.transport.quic_loss_rate_pct);
        let _ = write!(
            out,
            ",\"quic_congestion_events\":{},\"quic_udp_tx_bytes\":{},\"quic_udp_rx_bytes\":{}}}",
            self.transport.quic_congestion_events,
            self.transport.quic_udp_tx_bytes,
            self.transport.quic_udp_rx_bytes
        );
        let _ = write!(out, ",\"log_dropped_events\":{}}}", self.log_dropped_events);
        out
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
    name.ends_with("_nvenc")
        || name.ends_with("_vaapi")
        || name.ends_with("_amf")
        || name.ends_with("_qsv")
        || name.ends_with("_videotoolbox")
}

/// Returns `true` if `name` identifies a hardware-accelerated video decoder backend.
pub fn is_hardware_decoder(name: &str) -> bool {
    name.ends_with("-cuda")
        || name.ends_with("-d3d11va")
        || name.ends_with("-vaapi")
        || name.ends_with("-videotoolbox")
        || name.ends_with("-qsv")
}

fn push_opt_str(out: &mut String, opt: Option<&str>) {
    match opt {
        Some(s) => push_json_str(out, s),
        None => out.push_str("null"),
    }
}

fn push_opt_stage_summary(out: &mut String, opt: Option<&StageSummary>) {
    match opt {
        Some(s) => push_stage_summary(out, s),
        None => out.push_str("null"),
    }
}

fn push_stage_summary(out: &mut String, s: &StageSummary) {
    out.push_str("{\"p50\":");
    push_f64_2(out, s.p50_ms);
    out.push_str(",\"p95\":");
    push_f64_2(out, s.p95_ms);
    out.push_str(",\"p99\":");
    push_f64_2(out, s.p99_ms);
    out.push('}');
}

fn push_f64_2(out: &mut String, val: f64) {
    let finite = if val.is_finite() { val } else { 0.0 };
    let _ = write!(out, "{finite:.2}");
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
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
    fn telemetry_json_line_escapes_strings_and_clamps_non_finite_floats() {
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
            backpressure: BackpressureSummary::default(),
            transport: TransportSummary {
                video_bytes: 7_500_000,
                bitrate_kbps: f64::INFINITY,
                idr_frames: 5,
                pli_requests: 0,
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
        let line = summary.to_json_line();
        assert!(line.contains("\"peer\":\"host\\\"win\\\\1\\nctrl\\u0007\""));
        assert!(line.contains("\"ping_min_rtt_ms\":0.00"));
        assert!(line.contains("\"bitrate_kbps\":0.00"));
        assert!(line.contains("\"stats_samples\":300"));
        assert!(line.contains("\"stats_truncated\":false"));
        assert!(!line.contains("NaN"));
        assert!(!line.contains("inf"));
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
}
