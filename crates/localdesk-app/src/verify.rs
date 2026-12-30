use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{
    evaluate_bgra_quality, percentile_index, CaptureMonitor, ClipboardBackend, CursorBitmap,
    CursorUpdate, EncodedPacket, FineTextCapturer, InputInjector, LatencyStats, QualityMetrics, RawFrame,
    ScreenCapturer, SyntheticCapturer, VideoDecoder, VideoEncoder,
};
use localdesk_media::{
    annex_b_has_idr, decode_png_to_bgra, encode_bgra_to_png, raw_frame_to_bgra, CodecBackend,
    DesktopEncoder, EncoderConfig, EncoderPreference, FfmpegH264Decoder,
};
use localdesk_proto::keymap::HID_KEY_LEFT_CTRL;
use localdesk_proto::{
    cursor_shape_hash, unix_now_us, ChromaFormat, ClipboardImageGuard, ControlMsg, DatagramMsg,
    DatagramSeqGuard, InputEvent, InputStateTracker, MouseButton, VideoCodec,
    MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_TEXT_BYTES, PNG_SIGNATURE,
};
use localdesk_transport::{BulkMessage, ClientSession, PairingRejectedError, QuicClient};

use serde::{Deserialize, Serialize};

use crate::host::{
    prepare_host_with_capturer, serve_sessions, serve_single_session, PreparedHost,
};
use crate::pli::PliRequest;
use crate::sys_metrics::{ProcessResourceMonitor, ResourceSampleSummary};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VerifyCheckItem {
    pub suite: String,
    pub metric: String,
    pub measured: String,
    pub threshold: String,
    pub passed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VerifyQualitySnapshot {
    pub ssim_luma: f64,
    pub psnr_rgb_db: f64,
    pub stroke_retention_pct: f64,
    pub chroma_444_db: f64,
    pub chroma_420_db: f64,
    pub chroma_gain_db: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VerifyLatencySnapshot {
    pub chroma: String,
    pub encoder: String,
    pub decoder: String,
    pub hw_accel: bool,
    pub fps: f64,
    pub encode_p50_ms: f64,
    pub encode_p95_ms: f64,
    pub decode_p50_ms: f64,
    pub decode_p95_ms: f64,
    pub total_p50_ms: f64,
    pub total_p95_ms: f64,
    pub jitter_p95_ms: f64,
    pub bitrate_kbps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VerifyRecoverySnapshot {
    pub pli_420_ms: f64,
    pub pli_444_ms: f64,
    pub static_idle_frames: u64,
    pub control_rtt_p95_ms: Option<f64>,
    pub resize_recovery_max_ms: Option<f64>,
    pub monitor_switch_max_ms: Option<f64>,
    pub idle_resume_ttff_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VerifySuiteReport {
    pub width: u32,
    pub height: u32,
    pub quality: VerifyQualitySnapshot,
    pub latency_420: VerifyLatencySnapshot,
    pub latency_444: VerifyLatencySnapshot,
    pub recovery: VerifyRecoverySnapshot,
    pub steady_444_resources: ResourceSampleSummary,
    pub checks: Vec<VerifyCheckItem>,
    pub passed_checks: usize,
    pub total_checks: usize,
    pub all_passed: bool,
    #[serde(skip)]
    pub codec_notes: Vec<String>,
}

fn decoder_for_welcome(welcome: &ControlMsg) -> Result<FfmpegH264Decoder> {
    let codec = match welcome {
        ControlMsg::Welcome { codec, .. } => *codec,
        _ => VideoCodec::H264,
    };
    FfmpegH264Decoder::new_for_codec(codec)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BackendSample {
    name: &'static str,
    backend: CodecBackend,
    idr_free: Option<bool>,
}

impl BackendSample {
    fn encoder(enc: &DesktopEncoder) -> Self {
        Self {
            name: enc.name(),
            backend: enc.backend(),
            idr_free: Some(enc.supports_idr_free_reconfig()),
        }
    }

    fn decoder(dec: &FfmpegH264Decoder) -> Self {
        Self {
            name: dec.name(),
            backend: dec.backend(),
            idr_free: None,
        }
    }
}

// Index zero is the opened backend. Record changes even if the original backend returns.
struct BackendTrace {
    changes: Vec<(usize, BackendSample)>,
    observations: usize,
}

impl BackendTrace {
    fn new(initial: BackendSample) -> Self {
        Self {
            changes: vec![(0, initial)],
            observations: 0,
        }
    }

    fn observe(&mut self, sample: BackendSample) {
        self.observations += 1;
        if self.changes.last().is_none_or(|&(_, last)| last != sample) {
            self.changes.push((self.observations, sample));
        }
    }

    fn all_hw(&self) -> bool {
        self.observations > 0 && self.changes.iter().all(|(_, s)| s.backend.is_hardware())
    }

    fn all_native(&self) -> bool {
        self.observations > 0
            && self
                .changes
                .iter()
                .all(|(_, s)| s.backend.is_native())
    }

    fn fell_back(&self) -> bool {
        self.changes.windows(2).any(|pair| {
            let (before, after) = (pair[0].1, pair[1].1);
            (before.backend.is_hardware() && !after.backend.is_hardware())
                || (before.backend.is_native() && after.backend != before.backend)
                || (before.idr_free == Some(true) && after.idr_free != Some(true))
        })
    }

    fn passes_reconfig(&self, extra_idrs: usize) -> bool {
        let promised = self.changes.iter().any(|(_, s)| s.idr_free == Some(true));
        self.observations > 0 && (!promised || (!self.fell_back() && extra_idrs == 0))
    }

    fn names(&self) -> String {
        self.changes
            .iter()
            .map(|(_, s)| s.name)
            .collect::<Vec<_>>()
            .join("->")
    }

    fn describe(&self) -> String {
        let path = self
            .changes
            .iter()
            .map(|(i, s)| {
                let capability = s
                    .idr_free
                    .map(|v| format!("(idr_free={v})"))
                    .unwrap_or_default();
                format!("{i}:{}{capability}", s.name)
            })
            .collect::<Vec<_>>()
            .join("->");
        format!(
            "observations={} path={path} switched={} fallback={}",
            self.observations,
            self.changes.len() > 1,
            self.fell_back()
        )
    }
}

// Observe the in-process Host at the encode boundary, never via Welcome or a telemetry tick.
fn watch_encoder(host: &mut PreparedHost) -> Arc<Mutex<BackendTrace>> {
    let trace = Arc::new(Mutex::new(BackendTrace::new(BackendSample::encoder(
        &host.encoder,
    ))));
    let writer = Arc::clone(&trace);
    host.encoder_observer = Some(Box::new(move |enc| {
        writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe(BackendSample::encoder(enc));
    }));
    trace
}

fn finish_encoder_trace(trace: Arc<Mutex<BackendTrace>>, frames: usize) -> Result<BackendTrace> {
    let trace = Arc::into_inner(trace)
        .context("encoder observer still running")?
        .into_inner()
        .map_err(|_| anyhow!("encoder trace poisoned"))?;
    if trace.observations < frames {
        bail!(
            "incomplete encoder trace: {} observations for {frames} frames",
            trace.observations
        );
    }
    Ok(trace)
}

struct CodecTrace {
    encoder: BackendTrace,
    decoder: BackendTrace,
}

impl CodecTrace {
    fn all_hw(&self) -> bool {
        self.encoder.all_hw() && self.decoder.all_hw()
    }

    fn passes_hw(&self) -> bool {
        self.all_hw() && !self.encoder.fell_back() && !self.decoder.fell_back()
    }

    fn describe(&self) -> String {
        format!(
            "all_hw={} all_native_enc={} enc[{}] dec[{}]",
            self.all_hw(),
            self.encoder.all_native(),
            self.encoder.describe(),
            self.decoder.describe()
        )
    }
}

struct VerifyHost {
    addr: SocketAddr,
    fp: String,
    token: String,
    stop: Arc<AtomicBool>,
    host_task: tokio::task::JoinHandle<Result<()>>,
}

impl VerifyHost {
    fn spawn(prepared: PreparedHost, persistent: bool) -> Result<Self> {
        let addr = prepared.local_addr()?;
        let fp = prepared.fingerprint().to_string();
        let token = prepared.pairing_token().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_host = Arc::clone(&stop);
        let host_task = tokio::spawn(async move {
            if persistent {
                serve_sessions(prepared, stop_host).await
            } else {
                serve_single_session(prepared, stop_host).await
            }
        });
        Ok(Self {
            addr,
            fp,
            token,
            stop,
            host_task,
        })
    }

    async fn connect(&self, client_name: &str) -> Result<(ClientSession, ControlMsg)> {
        QuicClient::connect(self.addr, &self.fp, &self.token, client_name).await
    }

    fn wrong_token(token: &str) -> Result<String> {
        let number = token
            .parse::<u32>()
            .context("invalid verification host token")?;
        Ok(format!("{:06}", (number + 1) % 1_000_000))
    }

    async fn connect_rejected(&self, client_name: &str) -> Result<()> {
        let token = Self::wrong_token(&self.token)?;
        match QuicClient::connect(self.addr, &self.fp, &token, client_name).await {
            Err(err) if err.downcast_ref::<PairingRejectedError>().is_some() => Ok(()),
            Err(err) => Err(err).context("expected an explicit pairing rejection"),
            Ok((client, _)) => {
                client.close("unexpected authentication success");
                bail!("Host accepted an invalid pairing token")
            }
        }
    }

    async fn shutdown_checked(self, label: &str) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        self.join_checked(label).await
    }

    async fn join_checked(mut self, label: &str) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), &mut self.host_task)
            .await
            .with_context(|| format!("{label} did not shut down cleanly"))?
            .with_context(|| format!("{label} join error"))?
            .with_context(|| format!("{label} host failed"))
    }
}

impl Drop for VerifyHost {
    fn drop(&mut self) {
        // Early verification errors must also stop the local capture loop.
        self.stop.store(true, Ordering::Release);
    }
}

async fn ping_barrier(client: &mut ClientSession, label: &str) -> Result<f64> {
    let t0 = Instant::now();
    client
        .control_tx
        .send_control(&ControlMsg::Ping {
            client_us: unix_now_us(),
        })
        .await?;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(2), client.control_rx.recv_control())
            .await
            .with_context(|| format!("timed out waiting for Pong ({label})"))??;
        if matches!(msg, ControlMsg::Pong { .. }) {
            return Ok(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
}

struct RecordingInputState {
    events: Vec<InputEvent>,
    tracker: InputStateTracker,
    release_all_calls: usize,
}

struct RecordingInjector {
    state: Arc<Mutex<RecordingInputState>>,
}

impl RecordingInjector {
    fn new() -> (Self, Arc<Mutex<RecordingInputState>>) {
        let state = Arc::new(Mutex::new(RecordingInputState {
            events: Vec::new(),
            tracker: InputStateTracker::new(),
            release_all_calls: 0,
        }));
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl InputInjector for RecordingInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| anyhow!("RecordingInjector mutex poisoned"))?;
        guard.tracker.apply(event);
        guard.events.push(event.clone());
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| anyhow!("RecordingInjector mutex poisoned"))?;
        guard.release_all_calls += 1;
        let residual = guard.tracker.release_all();
        guard.events.extend(residual);
        Ok(())
    }
}

struct MemoryClipboardState {
    remote_applied: Vec<String>,
    pending_local: VecDeque<String>,
    remote_applied_images: Vec<Vec<u8>>,
    pending_local_images: VecDeque<Vec<u8>>,
}

struct MemoryClipboard {
    state: Arc<Mutex<MemoryClipboardState>>,
}

impl MemoryClipboard {
    fn new() -> (Self, Arc<Mutex<MemoryClipboardState>>) {
        let state = Arc::new(Mutex::new(MemoryClipboardState {
            remote_applied: Vec::new(),
            pending_local: VecDeque::new(),
            remote_applied_images: Vec::new(),
            pending_local_images: VecDeque::new(),
        }));
        (
            Self {
                state: Arc::clone(&state),
            },
            state,
        )
    }
}

impl ClipboardBackend for MemoryClipboard {
    fn set_text(&mut self, text: &str) -> Result<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| anyhow!("MemoryClipboard mutex poisoned"))?;
        guard.remote_applied.push(text.to_string());
        Ok(())
    }

    fn poll_local_change(&mut self) -> Option<String> {
        let mut guard = self.state.lock().ok()?;
        guard.pending_local.pop_front()
    }

    fn set_image_png(&mut self, png: &[u8]) -> Result<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| anyhow!("MemoryClipboard mutex poisoned"))?;
        guard.remote_applied_images.push(png.to_vec());
        Ok(())
    }

    fn poll_local_image_png(&mut self) -> Option<Vec<u8>> {
        let mut guard = self.state.lock().ok()?;
        guard.pending_local_images.pop_front()
    }
}

struct CheckRow {
    suite: &'static str,
    metric: &'static str,
    measured: String,
    threshold: &'static str,
    passed: bool,
}

impl From<CheckRow> for VerifyCheckItem {
    fn from(r: CheckRow) -> Self {
        Self {
            suite: r.suite.to_string(),
            metric: r.metric.to_string(),
            measured: r.measured,
            threshold: r.threshold.to_string(),
            passed: r.passed,
        }
    }
}

type RecordedFrames = Arc<Mutex<HashMap<u64, Vec<u8>>>>;

struct RecordingCapturer {
    inner: FineTextCapturer,
    recorded: RecordedFrames,
}

impl RecordingCapturer {
    fn new(width: u32, height: u32) -> (Self, RecordedFrames) {
        let recorded = RecordedFrames::default();
        let capturer = Self {
            inner: FineTextCapturer::new(width, height),
            recorded: Arc::clone(&recorded),
        };
        (capturer, recorded)
    }
}

impl ScreenCapturer for RecordingCapturer {
    fn resolution(&self) -> (u32, u32) {
        self.inner.resolution()
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        let maybe = self.inner.next_frame()?;
        if let Some(ref frame) = maybe {
            if let Ok(mut map) = self.recorded.lock() {
                // Keep memory bounded while retaining recent frames for quality checks.
                if map.len() > 32 {
                    if let Some(&oldest) = map.keys().min() {
                        map.remove(&oldest);
                    }
                }
                map.insert(frame.seq, frame.data.clone());
            }
        }
        Ok(maybe)
    }
}

pub async fn run_verify(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
    require_hw: bool,
) -> Result<()> {
    let report = run_verify_report(encoder, width, height, require_hw).await?;
    print_summary_table(width, height, &report.checks, &report.codec_notes);

    let failed = report.total_checks.saturating_sub(report.passed_checks);
    if failed > 0 {
        bail!("localdesk verify failed: {failed} check(s) did not meet thresholds");
    }
    Ok(())
}

pub(crate) async fn run_verify_report(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
    require_hw: bool,
) -> Result<VerifySuiteReport> {
    let mut rows = Vec::new();

    let q420 = measure_text_quality(encoder, ChromaFormat::Yuv420, width, height)
        .await
        .context("Suite 1 (4:2:0 quality)")?;
    let q444 = measure_text_quality(encoder, ChromaFormat::Yuv444, width, height)
        .await
        .context("Suite 1 (4:4:4 quality)")?;

    rows.push(CheckRow {
        suite: "1. Quality (4:4:4)",
        metric: "SSIM (Luma)",
        measured: format!("{:.4}", q444.ssim_luma),
        threshold: ">= 0.9600",
        passed: q444.ssim_luma >= 0.96,
    });
    rows.push(CheckRow {
        suite: "1. Quality (4:4:4)",
        metric: "PSNR (RGB)",
        measured: format!("{:.2} dB", q444.psnr_rgb_db),
        threshold: ">= 32.00 dB",
        passed: q444.psnr_rgb_db >= 32.0,
    });
    rows.push(CheckRow {
        suite: "1. Quality (4:4:4)",
        metric: "1px Stroke Retention",
        measured: format!("{:.1}%", q444.stroke_retention * 100.0),
        threshold: ">= 90.0%",
        passed: q444.stroke_retention >= 0.90,
    });
    let chroma_gain = q444.psnr_colored_chroma_db - q420.psnr_colored_chroma_db;
    rows.push(CheckRow {
        suite: "1. Quality (444 vs 420)",
        metric: "Colored Chroma Gain",
        measured: format!(
            "{:.2} vs {:.2} dB ({:+.2} dB)",
            q444.psnr_colored_chroma_db, q420.psnr_colored_chroma_db, chroma_gain
        ),
        threshold: "> +3.00 dB",
        passed: chroma_gain > 3.0,
    });

    let quality = VerifyQualitySnapshot {
        ssim_luma: q444.ssim_luma,
        psnr_rgb_db: q444.psnr_rgb_db,
        stroke_retention_pct: q444.stroke_retention * 100.0,
        chroma_444_db: q444.psnr_colored_chroma_db,
        chroma_420_db: q420.psnr_colored_chroma_db,
        chroma_gain_db: chroma_gain,
    };

    let mut codec_notes = Vec::new();
    let mut latency_420: Option<VerifyLatencySnapshot> = None;
    let mut latency_444: Option<VerifyLatencySnapshot> = None;
    let mut steady_444_resources: Option<ResourceSampleSummary> = None;
    for (label, chroma_tag, chroma) in [
        ("2. Latency (4:2:0)", "4:2:0", ChromaFormat::Yuv420),
        ("2. Latency (4:4:4)", "4:4:4", ChromaFormat::Yuv444),
    ] {
        let monitor = if chroma == ChromaFormat::Yuv444 {
            Some(ProcessResourceMonitor::start())
        } else {
            None
        };
        let (rep, trace, bitrate_kbps) =
            measure_latency_60fps(encoder, chroma, width, height)
                .await
                .with_context(|| format!("{label} benchmark"))?;
        if let Some(m) = monitor {
            steady_444_resources = Some(m.finish());
        }
        let enc_name = trace.encoder.names();
        let dec_name = trace.decoder.names();
        let hw_ok = trace.passes_hw();
        let hw_tag = if hw_ok { "[HW]" } else { "[WARN: software or backend fallback]" };
        let path = trace.describe();
        if !hw_ok {
            tracing::warn!(chroma = chroma_tag, %path, "verify Suite 2 hardware path not sustained");
        }
        codec_notes.push(format!(
            "{chroma_tag} [{enc_name} -> {dec_name}] {hw_tag}: dec P50/P95={:.2}/{:.2}ms, enc P50/P95={:.2}/{:.2}ms, jitter P95={:.2}ms, total P50/P95/P99={:.4}/{:.4}/{:.4}ms, {path}",
            rep.decode.p50_ms,
            rep.decode.p95_ms,
            rep.encode.p50_ms,
            rep.encode.p95_ms,
            rep.jitter.p95_ms,
            rep.total.p50_ms,
            rep.total.p95_ms,
            rep.total.p99_ms,
        ));
        let snap = VerifyLatencySnapshot {
            chroma: chroma_tag.to_string(),
            encoder: enc_name,
            decoder: dec_name,
            hw_accel: hw_ok,
            fps: rep.fps,
            encode_p50_ms: rep.encode.p50_ms,
            encode_p95_ms: rep.encode.p95_ms,
            decode_p50_ms: rep.decode.p50_ms,
            decode_p95_ms: rep.decode.p95_ms,
            total_p50_ms: rep.total.p50_ms,
            total_p95_ms: rep.total.p95_ms,
            jitter_p95_ms: rep.jitter.p95_ms,
            bitrate_kbps,
        };
        if chroma == ChromaFormat::Yuv420 {
            latency_420 = Some(snap);
        } else {
            latency_444 = Some(snap);
        }
        if require_hw {
            rows.push(CheckRow {
                suite: label,
                metric: "Codec HW Accel",
                measured: path,
                threshold: "HW throughout, no fallback",
                passed: hw_ok,
            });
        }
        rows.push(CheckRow {
            suite: label,
            metric: "Throughput FPS",
            measured: format!("{:.1} fps", rep.fps),
            threshold: ">= 55.0 fps",
            passed: rep.fps >= 55.0,
        });
        rows.push(CheckRow {
            suite: label,
            metric: "Total Latency P50",
            measured: format!("{:.2} ms", rep.total.p50_ms),
            threshold: "< 25.00 ms",
            passed: rep.total.p50_ms < 25.0,
        });
        rows.push(CheckRow {
            suite: label,
            metric: "Total Latency P95",
            measured: format!("{:.2} ms", rep.total.p95_ms),
            threshold: "< 40.00 ms",
            passed: rep.total.p95_ms < 40.0,
        });
        rows.push(CheckRow {
            suite: label,
            metric: "Inter-Frame Jitter P95",
            measured: format!("{:.2} ms", rep.jitter.p95_ms),
            threshold: "< 10.00 ms",
            passed: rep.jitter.p95_ms < 10.0,
        });
    }

    let mut pli_420_ms = 0.0;
    let mut pli_444_ms = 0.0;
    for (suite_label, chroma) in [
        ("3. Loss & PLI (4:2:0)", ChromaFormat::Yuv420),
        ("3. Loss & PLI (4:4:4)", ChromaFormat::Yuv444),
    ] {
        let (pli_ms, recovered_ssim) = measure_pli_recovery(encoder, chroma, width, height)
            .await
            .with_context(|| format!("{suite_label} recovery"))?;
        if chroma == ChromaFormat::Yuv420 {
            pli_420_ms = pli_ms;
        } else {
            pli_444_ms = pli_ms;
        }
        rows.push(CheckRow {
            suite: suite_label,
            metric: "Keyframe Recovery Time",
            measured: format!("{pli_ms:.2} ms"),
            threshold: "<= 200.00 ms",
            passed: pli_ms <= 200.0,
        });
        rows.push(CheckRow {
            suite: suite_label,
            metric: "Recovered Frame SSIM",
            measured: format!("{recovered_ssim:.4}"),
            threshold: ">= 0.9500",
            passed: recovered_ssim >= 0.95,
        });
    }

    let (idle_frames, cursor_shapes, cursor_pos, cursor_hash_ok) =
        measure_static_idle_frames(encoder, width, height)
            .await
            .context("Suite 4 (static idle)")?;
    rows.push(CheckRow {
        suite: "4. Static Idle",
        metric: "Frames Sent While Idle",
        measured: format!("{idle_frames}"),
        threshold: "== 0",
        passed: idle_frames == 0,
    });
    rows.push(CheckRow {
        suite: "4. Static Idle",
        metric: "Cursor-Only Out-of-Band",
        measured: format!("shapes={cursor_shapes}, pos={cursor_pos}, hash={cursor_hash_ok}"),
        threshold: ">=1, >=20, ok",
        passed: idle_frames == 0 && cursor_shapes >= 1 && cursor_pos >= 20 && cursor_hash_ok,
    });

    let (mut input_rows, rtt_p95_ms) = measure_input_and_safety(encoder, width, height)
        .await
        .context("Suite 5 (input & safety)")?;
    rows.append(&mut input_rows);

    let mut lifecycle_rows = measure_session_lifecycle(encoder, width, height)
        .await
        .context("Suite 6 (session lifecycle)")?;
    rows.append(&mut lifecycle_rows);

    let (mut dynamic_res_rows, resize_max_ms) = measure_dynamic_resolution(encoder, width, height)
        .await
        .context("Suite 7 (dynamic resolution)")?;
    rows.append(&mut dynamic_res_rows);

    let mut abr_rows = measure_congestion_and_abr(encoder, width, height, require_hw)
        .await
        .context("Suite 8 (congestion & ABR)")?;
    rows.append(&mut abr_rows);

    let (mut mon_rows, switch_max_ms) = measure_multi_monitor_switch(encoder, width, height)
        .await
        .context("Suite 9 (multi-monitor switch)")?;
    rows.append(&mut mon_rows);

    let (mut idle_clip_rows, resume_ttff_ms) =
        measure_idle_suspend_and_image_clipboard(encoder, width, height)
            .await
            .context("Suite 10 (idle suspend & image clipboard)")?;
    rows.append(&mut idle_clip_rows);

    let checks: Vec<VerifyCheckItem> = rows.into_iter().map(VerifyCheckItem::from).collect();
    let total_checks = checks.len();
    let passed_checks = checks.iter().filter(|c| c.passed).count();

    Ok(VerifySuiteReport {
        width,
        height,
        quality,
        latency_420: latency_420.ok_or_else(|| anyhow!("missing 4:2:0 latency snapshot"))?,
        latency_444: latency_444.ok_or_else(|| anyhow!("missing 4:4:4 latency snapshot"))?,
        recovery: VerifyRecoverySnapshot {
            pli_420_ms,
            pli_444_ms,
            static_idle_frames: idle_frames as u64,
            control_rtt_p95_ms: Some(rtt_p95_ms),
            resize_recovery_max_ms: Some(resize_max_ms),
            monitor_switch_max_ms: Some(switch_max_ms),
            idle_resume_ttff_ms: Some(resume_ttff_ms),
        },
        steady_444_resources: steady_444_resources
            .ok_or_else(|| anyhow!("missing 4:4:4 steady resource snapshot"))?,
        checks,
        passed_checks,
        total_checks,
        all_passed: passed_checks == total_checks,
        codec_notes,
    })
}

async fn measure_text_quality(
    encoder: EncoderPreference,
    chroma: ChromaFormat,
    width: u32,
    height: u32,
) -> Result<QualityMetrics> {
    let (capturer, recorded) = RecordingCapturer::new(width, height);
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        chroma,
        12000,
        60,
        true,
    )?;
    let vhost = VerifyHost::spawn(prepared, false)?;

    let (client, welcome) = vhost.connect("verify-quality").await?;
    let mut decoder = decoder_for_welcome(&welcome)?;

    let mut target_metrics: Option<QualityMetrics> = None;
    for _ in 0..10 {
        let pkt = tokio::time::timeout(Duration::from_secs(5), client.video.recv_video_frame())
            .await
            .context("timed out waiting for video frame in Suite 1")??;
        let seq = pkt.header.seq;
        tracing::debug!(seq, is_keyframe = pkt.header.is_keyframe, size = pkt.payload.len(), "suite3 rx");
        let decoded = decoder.decode(&pkt)?;
        if seq == 4 {
            let cand_bgra = raw_frame_to_bgra(&decoded)?;
            let ref_bgra = recorded
                .lock()
                .map_err(|_| anyhow!("recorded mutex poisoned"))?
                .get(&seq)
                .cloned()
                .ok_or_else(|| anyhow!("missing recorded reference frame seq={seq}"))?;
            target_metrics = Some(evaluate_bgra_quality(
                &ref_bgra,
                &cand_bgra,
                decoded.width,
                decoded.height,
            ));
            break;
        }
    }

    client.close("verify done");
    vhost.shutdown_checked("Suite 1").await?;

    target_metrics.ok_or_else(|| anyhow!("never decoded target frame seq 4"))
}

async fn measure_latency_60fps(
    encoder: EncoderPreference,
    chroma: ChromaFormat,
    width: u32,
    height: u32,
) -> Result<(localdesk_core::LatencyReport, CodecTrace, f64)> {
    let profile = crate::decode_profile::Profile::from_env()?;
    let capturer = Box::new(SyntheticCapturer::new(width, height));
    let mut prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        encoder,
        chroma,
        12000,
        60,
        true,
    )?;
    let enc_trace = watch_encoder(&mut prepared);
    let vhost = VerifyHost::spawn(prepared, false)?;

    let (client, welcome) = vhost.connect("verify-latency").await?;
    const WARMUP_FRAMES: usize = 5;
    const SAMPLE_FRAMES: usize = 180;
    const TOTAL_FRAMES: usize = WARMUP_FRAMES + SAMPLE_FRAMES;

    let video_rx = client.video.clone();
    let (pkt_tx, mut pkt_rx) = tokio::sync::mpsc::channel(4);
    let recv_task = tokio::spawn(async move {
        for _ in 0..TOTAL_FRAMES {
            match tokio::time::timeout(Duration::from_secs(5), video_rx.recv_video_frame()).await {
                Ok(Ok(pkt)) => {
                    if pkt_tx.send(pkt).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    });

    let mut decoder = decoder_for_welcome(&welcome)?;
    let mut dec_trace = BackendTrace::new(BackendSample::decoder(&decoder));
    let mut stats = LatencyStats::new(SAMPLE_FRAMES);
    let mut sample_video_bytes: u64 = 0;
    let mut sample_t0: Option<Instant> = None;

    for idx in 0..TOTAL_FRAMES {
        let pkt = pkt_rx
            .recv()
            .await
            .ok_or_else(|| anyhow!("video channel closed at frame {idx}/{TOTAL_FRAMES} in Suite 2"))?;
        let mut sample = profile.start(&pkt);
        let start_us = sample.as_ref().map(|_| unix_now_us());
        let (raw, mut ts) = decoder.decode_cpu_with_profile(
            &pkt, sample.as_mut().map(|p| p.decode()),
        )?;
        ts.present_us = unix_now_us();
        dec_trace.observe(BackendSample::decoder(&decoder));
        if let (Some(p), Some(start)) = (&mut sample, start_us) {
            p.decoded(start, raw.width, raw.height);
            p.verify(idx < WARMUP_FRAMES);
        }
        decoder.recycle_buffer(raw.data);
        if idx >= WARMUP_FRAMES {
            if sample_t0.is_none() {
                sample_t0 = Some(Instant::now());
            }
            sample_video_bytes += pkt.payload.len() as u64;
            stats.push_timestamps(ts);
        }
    }

    let sample_secs = sample_t0
        .map(|t| t.elapsed().as_secs_f64())
        .unwrap_or(0.0)
        .max(1e-6);
    let bitrate_kbps = (sample_video_bytes as f64) * 8.0 / 1000.0 / sample_secs;

    client.close("verify done");
    recv_task.await.context("Suite 2 receive task join error")?;
    vhost.shutdown_checked("Suite 2").await?;

    let report = stats
        .report()
        .ok_or_else(|| anyhow!("no latency samples recorded"))?;
    let trace = CodecTrace {
        encoder: finish_encoder_trace(enc_trace, TOTAL_FRAMES)?,
        decoder: dec_trace,
    };
    Ok((report, trace, bitrate_kbps))
}

async fn measure_pli_recovery(
    encoder: EncoderPreference,
    chroma: ChromaFormat,
    width: u32,
    height: u32,
) -> Result<(f64, f64)> {
    let (capturer, recorded) = RecordingCapturer::new(width, height);
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        chroma,
        12000,
        60,
        true,
    )?;
    let vhost = VerifyHost::spawn(prepared, false)?;

    let (mut client, welcome) = vhost.connect("verify-pli").await?;
    let mut decoder = decoder_for_welcome(&welcome)?;

    let mut pli_sent_at: Option<Instant> = None;
    let mut recovery_result: Option<(f64, f64)> = None;

    for _ in 0..45 {
        let pkt = tokio::time::timeout(Duration::from_secs(5), client.video.recv_video_frame())
            .await
            .context("timed out waiting for frame in Suite 3")??;
        let seq = pkt.header.seq;

        // Simulate 3-frame Wi-Fi burst loss (seq 10..=12); detect the gap when
        // seq 13 arrives and immediately send a PLI keyframe request.
        if (10..=12).contains(&seq) {
            continue;
        }

        if seq >= 13 && pli_sent_at.is_none() {
            pli_sent_at = Some(Instant::now());
            client
                .control_tx
                .send_control(&PliRequest::SimulatedLoss.message())
                .await?;
            continue;
        }

        if let Some(started) = pli_sent_at {
            if seq > 13 && pkt.header.is_keyframe {
                let decoded = decoder.decode(&pkt)?;
                let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                let cand_bgra = raw_frame_to_bgra(&decoded)?;
                let ref_bgra = recorded
                    .lock()
                    .map_err(|_| anyhow!("recorded mutex poisoned"))?
                    .get(&seq)
                    .cloned()
                    .ok_or_else(|| anyhow!("missing recorded reference frame seq={seq}"))?;
                let q = evaluate_bgra_quality(&ref_bgra, &cand_bgra, decoded.width, decoded.height);
                recovery_result = Some((elapsed_ms, q.ssim_luma));
                break;
            }
            // Skip decoding post-loss P-frames until forced IDR arrives
            continue;
        }

        let _ = decoder.decode(&pkt)?;
    }

    client.close("verify done");
    vhost.shutdown_checked("Suite 3").await?;

    recovery_result.ok_or_else(|| anyhow!("did not receive recovery keyframe after PLI"))
}

struct IdleCapturer {
    inner: FineTextCapturer,
    scene: Arc<Mutex<IdleScene>>,
}

struct IdleScene {
    static_flag: Arc<AtomicBool>,
    captured: HashSet<u64>,
    cursors: VecDeque<CursorUpdate>,
}

struct IdleFrames {
    in_flight: HashSet<u64>,
    unexpected: usize,
}

impl IdleFrames {
    fn observe(&mut self, seq: u64) {
        if !self.in_flight.remove(&seq) {
            self.unexpected += 1;
        }
    }
}

impl IdleCapturer {
    fn new(width: u32, height: u32) -> Self {
        let inner = FineTextCapturer::new(width, height);
        let scene = IdleScene {
            static_flag: inner.static_flag(),
            captured: HashSet::new(),
            cursors: VecDeque::new(),
        };
        Self {
            inner,
            scene: Arc::new(Mutex::new(scene)),
        }
    }
}

impl ScreenCapturer for IdleCapturer {
    fn resolution(&self) -> (u32, u32) {
        self.inner.resolution()
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        // Freeze and capture share a lock so every frame belongs to exactly one phase.
        let mut scene = self
            .scene
            .lock()
            .map_err(|_| anyhow!("idle scene poisoned"))?;
        let frame = self.inner.next_frame()?;
        if let Some(ref frame) = frame {
            scene.captured.insert(frame.seq);
        }
        Ok(frame)
    }

    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        self.scene.lock().ok()?.cursors.pop_front()
    }
}

impl IdleScene {
    fn freeze(&mut self, received: &[u64]) -> Result<IdleFrames> {
        self.static_flag.store(true, Ordering::Release);
        for seq in received {
            if !self.captured.remove(seq) {
                bail!("unexpected warmup frame {seq} in Suite 4");
            }
        }
        Ok(IdleFrames {
            in_flight: std::mem::take(&mut self.captured),
            unexpected: 0,
        })
    }
}

#[test]
fn idle_exempts_only_outstanding_warmup_frames_once() -> Result<()> {
    let mut source = IdleCapturer::new(320, 192);
    let mut frames = Vec::new();
    for _ in 0..4 {
        frames.push(source.next_frame()?.context("missing idle warmup frame")?.seq);
    }
    let mut idle = source
        .scene
        .lock()
        .map_err(|_| anyhow!("idle scene poisoned"))?
        .freeze(&frames[..3])?;
    assert!(source.next_frame()?.is_none());
    idle.observe(frames[3]);
    assert_eq!(idle.unexpected, 0);
    idle.observe(frames[3]);
    idle.observe(frames[0]);
    assert_eq!(idle.unexpected, 2);
    source.inner.set_static_mode(false);
    let late = source.next_frame()?.context("missing frame after unfreeze")?.seq;
    idle.observe(late);
    assert_eq!(idle.unexpected, 3);
    Ok(())
}

async fn measure_static_idle_frames(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<(usize, usize, usize, bool)> {
    let capturer = IdleCapturer::new(width, height);
    let scene = Arc::clone(&capturer.scene);
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        ChromaFormat::Yuv420,
        12000,
        60,
        true,
    )?;
    let vhost = VerifyHost::spawn(prepared, false)?;

    let (mut client, _) = vhost.connect("verify-idle").await?;

    let mut received = Vec::new();
    for _ in 0..3 {
        let packet = tokio::time::timeout(Duration::from_secs(5), client.video.recv_video_frame())
            .await
            .context("timed out waiting for initial frames in Suite 4")??;
        received.push(packet.header.seq);
    }

    let rgba = vec![0xffu8; 4 * 4 * 4];
    let expected_hash = cursor_shape_hash(4, 4, 1, 1, &rgba);
    let mut idle = {
        let mut scene = scene.lock().map_err(|_| anyhow!("idle scene poisoned"))?;
        let idle = scene.freeze(&received)?;
        let q = &mut scene.cursors;
        q.push_back(CursorUpdate {
            pos: Some((0.25, 0.25)),
            visible: true,
            shape: Some(CursorBitmap {
                shape_hash: expected_hash,
                width: 4,
                height: 4,
                hotspot_x: 1,
                hotspot_y: 1,
                rgba,
            }),
        });
        for i in 0..20u32 {
            q.push_back(CursorUpdate {
                pos: Some((0.26 + (i as f32) * 0.01, 0.30)),
                visible: true,
                shape: None,
            });
        }
        idle
    };

    let dgram_rx = client
        .datagram_receiver()
        .context("Suite 4 requires datagrams")?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(550);
    // Each channel keeps its own read alive across activity on the other channels.
    let video = async {
        while tokio::time::Instant::now() < deadline {
            let Ok(stream) =
                tokio::time::timeout_at(deadline, client.video.accept_video_stream()).await
            else {
                break;
            };
            let mut stream = stream?;
            let packet = tokio::time::timeout(Duration::from_secs(5), stream.read_frame())
                .await
                .context("timed out reading an idle video stream")??;
            idle.observe(packet.header.seq);
        }
        Ok::<_, anyhow::Error>(idle.unexpected)
    };
    let controls = async {
        let mut shapes = 0;
        let mut positions = 0;
        let mut hash_ok = false;
        while let Ok(message) =
            tokio::time::timeout_at(deadline, client.control_rx.recv_control()).await
        {
            match message? {
                ControlMsg::CursorShape { shape_hash, .. } => {
                    shapes += 1;
                    hash_ok |= shape_hash == expected_hash;
                }
                ControlMsg::CursorPos { .. } => positions += 1,
                _ => {}
            }
        }
        Ok((shapes, positions, hash_ok))
    };
    let datagrams = async {
        let mut seq_guard = DatagramSeqGuard::default();
        let mut positions = 0;
        while let Ok(message) = tokio::time::timeout_at(deadline, dgram_rx.recv_datagram()).await {
            if let DatagramMsg::CursorPos { seq, .. } = message? {
                if seq_guard.accept(seq) {
                    positions += 1;
                }
            }
        }
        Ok(positions)
    };
    let result = tokio::try_join!(video, controls, datagrams);
    client.close("verify done");
    vhost.shutdown_checked("Suite 4").await?;
    let (idle_count, (shapes, positions, hash_ok), datagram_positions) = result?;
    if datagram_positions == 0 {
        bail!("Suite 4 expected out-of-band cursor datagrams");
    }

    Ok((idle_count, shapes, positions + datagram_positions, hash_ok))
}

fn verification_inputs() -> Vec<InputEvent> {
    const MOVES_PER_ACTION: usize = 4;
    let mut actions = Vec::with_capacity(50);
    for i in 0..20u32 {
        let sc = 0x04 + i;
        actions.push(InputEvent::Key {
            scancode: sc,
            pressed: true,
        });
        actions.push(InputEvent::Key {
            scancode: sc,
            pressed: false,
        });
    }
    for btn in [
        MouseButton::Left,
        MouseButton::Right,
        MouseButton::Middle,
        MouseButton::X1,
    ] {
        actions.push(InputEvent::MouseButton {
            button: btn,
            pressed: true,
        });
        actions.push(InputEvent::MouseButton {
            button: btn,
            pressed: false,
        });
    }
    actions.push(InputEvent::MouseWheel { dx: 0, dy: 1 });
    actions.push(InputEvent::MouseWheel { dx: -1, dy: -2 });

    let moves = actions.len() * MOVES_PER_ACTION;
    let mut events = Vec::with_capacity(moves + actions.len());
    for i in 0..moves {
        let t = i as f32 / (moves - 1) as f32;
        events.push(InputEvent::MouseMoveAbs { x: t, y: 1.0 - t });
        if i % MOVES_PER_ACTION == 0 {
            events.push(actions[i / MOVES_PER_ACTION].clone());
        }
    }
    events
}

fn input_order_check(expected: &[InputEvent], actual: &[InputEvent]) -> CheckRow {
    let count_moves = |events: &[InputEvent]| {
        events
            .iter()
            .filter(|e| matches!(e, InputEvent::MouseMoveAbs { .. }))
            .count()
    };
    let moves = count_moves(actual);
    let actions = actual.len() - moves;
    let expected_actions = expected.len() - count_moves(expected);
    let passed = actual == expected;
    let measured = if passed {
        format!("{actions}/{expected_actions} (+{moves} moves)")
    } else {
        let first = expected
            .iter()
            .zip(actual)
            .take_while(|(a, b)| a == b)
            .count()
            + 1;
        format!("{actions}/{expected_actions} actions, {moves} moves, first difference #{first}")
    };
    CheckRow {
        suite: "5. Input & Safety",
        metric: "Key/Click Order & Drop",
        measured,
        threshold: "exact sequence",
        passed,
    }
}

#[test]
fn input_check_requires_the_entire_interleaved_sequence() {
    let expected = verification_inputs();
    let correct = input_order_check(&expected, &expected);
    assert!(correct.passed);
    assert_eq!(correct.measured, "50/50 (+200 moves)");

    let mut extra = expected.clone();
    extra.push(InputEvent::MouseWheel { dx: 0, dy: 1 });
    let check = input_order_check(&expected, &extra);
    assert!(!check.passed);
    assert!(check.measured.contains("51/50 actions"));
    assert!(check.measured.contains("#251"));
    assert!(!input_order_check(&expected, &expected[..expected.len() - 1]).passed);

    for (a, b) in [(0, 1), (2, 3), (1, 6)] {
        let mut reordered = expected.clone();
        reordered.swap(a, b);
        assert!(!input_order_check(&expected, &reordered).passed);
    }
}

async fn measure_input_and_safety(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<(Vec<CheckRow>, f64)> {
    let (recorder_a, state_a) = RecordingInjector::new();
    let prepared_a = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(SyntheticCapturer::new(width, height)),
        encoder,
        ChromaFormat::Yuv420,
        12000,
        60,
        true,
    )?
    .with_injector(Some(Box::new(recorder_a)));
    let vhost_a = VerifyHost::spawn(prepared_a, false)?;

    let (mut client_a, _) = vhost_a.connect("verify-input-a").await?;

    let expected_inputs = verification_inputs();
    for event in &expected_inputs {
        client_a
            .control_tx
            .send_control(&ControlMsg::Input(event.clone()))
            .await?;
    }

    let mut rtts_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        rtts_ms.push(ping_barrier(&mut client_a, "Suite 5 Phase A").await?);
    }

    client_a.close("verify input phase A done");
    vhost_a.shutdown_checked("Suite 5 Phase A").await?;
    let input_check = {
        let guard = state_a
            .lock()
            .map_err(|_| anyhow!("Suite 5 state_a mutex poisoned"))?;
        input_order_check(&expected_inputs, &guard.events)
    };

    rtts_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_idx = percentile_index(rtts_ms.len(), 0.95);
    let rtt_p95_ms = rtts_ms[p95_idx];

    // Phase B: Hard disconnect while Ctrl + A + MouseLeft are held; verify InputGuard releases all.
    let (recorder_b, state_b) = RecordingInjector::new();
    let prepared_b = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(SyntheticCapturer::new(width, height)),
        encoder,
        ChromaFormat::Yuv420,
        12000,
        60,
        true,
    )?
    .with_injector(Some(Box::new(recorder_b)));
    let vhost_b = VerifyHost::spawn(prepared_b, false)?;

    let (mut client_b, _) = vhost_b.connect("verify-input-b").await?;
    for held in [
        InputEvent::Key {
            scancode: HID_KEY_LEFT_CTRL,
            pressed: true,
        },
        InputEvent::Key {
            scancode: 0x04,
            pressed: true,
        },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
    ] {
        client_b
            .control_tx
            .send_control(&ControlMsg::Input(held))
            .await?;
    }

    // Ping/Pong barrier proves Host injected all 3 press events before simulated crash.
    let _ = ping_barrier(&mut client_b, "Suite 5 Phase B").await?;

    let held_before = state_b
        .lock()
        .map_err(|_| anyhow!("Suite 5 state_b mutex poisoned"))?
        .tracker
        .active_count();

    // Simulate hard disconnect without sending ReleaseAll or key-up events.
    client_b.close("simulated viewer crash");
    // The disconnect itself must stop this Host, without a verifier stop signal.
    vhost_b.join_checked("Suite 5 Phase B").await?;

    let (residual_held, release_calls) = {
        let guard = state_b
            .lock()
            .map_err(|_| anyhow!("Suite 5 state_b mutex poisoned"))?;
        (guard.tracker.active_count(), guard.release_all_calls)
    };

    Ok((
        vec![
            input_check,
            CheckRow {
                suite: "5. Input & Safety",
                metric: "Control Stream RTT P95",
                measured: format!("{rtt_p95_ms:.2} ms"),
                threshold: "< 5.00 ms",
                passed: rtt_p95_ms < 5.0,
            },
            CheckRow {
                suite: "5. Input & Safety",
                metric: "Disconnect Residual Held",
                measured: format!("{residual_held} (from {held_before} held)"),
                threshold: "== 0",
                passed: held_before == 3 && residual_held == 0 && release_calls >= 1,
            },
        ],
        rtt_p95_ms,
    ))
}

#[tokio::test]
async fn late_mouse_datagram_cannot_retarget_reliable_pointer_actions() -> Result<()> {
    let (recorder, state) = RecordingInjector::new();
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(SyntheticCapturer::new(320, 192)),
        EncoderPreference::X264,
        ChromaFormat::Yuv420,
        2000,
        20,
        true,
    )?
    .with_injector(Some(Box::new(recorder)));
    let host = VerifyHost::spawn(prepared, false)?;
    let (mut client, _) = host.connect("pointer-order").await?;
    use localdesk_proto::{encode_datagram, PointerAction, PointerCommand, PointerMove};

    assert!(client.datagrams_enabled());
    let conn = client.conn.clone();
    let send = |epoch, seq, x| -> Result<()> {
        let (buf, n) = encode_datagram(DatagramMsg::MouseMoveAbs(PointerMove {
            epoch,
            seq,
            x,
            y: 0.5,
        }));
        conn.send_datagram(buf[..n].to_vec().into())?;
        Ok(())
    };
    let pos = |x| InputEvent::MouseMoveAbs { x, y: 0.5 };
    let recorded = &state;
    let wait_for = |x| async move {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !recorded
                .lock()
                .map_err(|_| anyhow!("RecordingInjector mutex poisoned"))?
                .events
                .contains(&pos(x))
            {
                tokio::task::yield_now().await;
            }
            anyhow::Ok(())
        })
        .await
        .context("motion did not reach the injector")?
    };
    let button = |pressed| PointerAction::Button {
        button: MouseButton::Left,
        pressed,
    };
    let action = |position, action| PointerCommand::Action { position, action };
    let wheel = PointerAction::Wheel { dx: -1, dy: 2 };

    // Deliver a drag before its press, then the first copy of an older move after the press.
    send(1, 0, 0.625)?;
    send(0, 0, 0.125)?;
    wait_for(0.125).await?;
    client
        .control_tx
        .send_pointer(action(Some((0.75, 0.5)), button(true)))
        .await?;
    wait_for(0.625).await?;
    send(0, 1, 0.375)?;
    send(1, 0, 0.625)?;
    send(1, 1, 0.875)?;
    wait_for(0.875).await?;
    client
        .control_tx
        .send_pointer(action(None, button(false)))
        .await?;

    client
        .control_tx
        .send_pointer(PointerCommand::Move { x: 0.5, y: 0.5 })
        .await?;
    let moved = client
        .control_tx
        .send_mouse_move(0.25, 0.5)
        .await?
        .context("expected a datagram")?;
    assert_eq!((moved.epoch, moved.seq), (3, 0));
    wait_for(0.25).await?;
    client.control_tx.send_pointer(action(None, wheel)).await?;
    client
        .control_tx
        .send_pointer(action(Some((0.75, 0.5)), wheel))
        .await?;
    ping_barrier(&mut client, "pointer actions injected").await?;
    send(3, 1, 0.25)?;
    send(5, 0, 1.0)?;
    wait_for(1.0).await?;
    client.close("done");
    host.shutdown_checked("pointer-order").await?;

    assert_eq!(
        state.lock().map_err(|_| anyhow!("RecordingInjector mutex poisoned"))?.events,
        [
            pos(0.125),
            pos(0.75),
            button(true).into(),
            pos(0.625),
            pos(0.875),
            button(false).into(),
            pos(0.5),
            pos(0.25),
            wheel.into(),
            pos(0.75),
            wheel.into(),
            pos(1.0),
        ]
    );
    Ok(())
}

async fn measure_session_lifecycle(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<Vec<CheckRow>> {
    let capturer = FineTextCapturer::new(width, height);
    let static_flag = capturer.static_flag();
    let (recorder, rec_state) = RecordingInjector::new();
    let (mem_clip, clip_state) = MemoryClipboard::new();

    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        ChromaFormat::Yuv420,
        12000,
        60,
        true,
    )?
    .with_injector(Some(Box::new(recorder)))
    .with_clipboard(Some(Box::new(mem_clip)));

    let vhost = VerifyHost::spawn(prepared, true)?;

    vhost.connect_rejected("verify-bad-idle").await?;
    let mut bad_rejected = 1usize;

    let mut reconnect_ok = 0usize;
    for cycle in 0..5usize {
        let (client, welcome) = vhost.connect(&format!("verify-reconn-{cycle}")).await?;
        let mut decoder = decoder_for_welcome(&welcome)?;
        let mut decoded = 0usize;
        for f in 0..2usize {
            let pkt =
                tokio::time::timeout(Duration::from_secs(5), client.video.recv_video_frame())
                    .await
                    .with_context(|| format!("Suite 6 cycle {cycle} frame {f} timeout"))??;
            let _ = decoder.decode(&pkt)?;
            decoded += 1;
            if cycle == 2 && f == 0 {
                vhost.connect_rejected("verify-bad-active").await?;
                bad_rejected += 1;
            }
        }
        if decoded == 2 {
            reconnect_ok += 1;
        }
        client.close("verify lifecycle cycle done");
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    // Takeover while LCtrl + A + MouseLeft are held on Viewer A.
    let (mut client_a, _) = vhost.connect("verify-takeover-a").await?;
    let _ = tokio::time::timeout(Duration::from_secs(5), client_a.video.recv_video_frame())
        .await
        .context("Suite 6 Viewer A first frame timeout")??;
    for held in [
        InputEvent::Key {
            scancode: HID_KEY_LEFT_CTRL,
            pressed: true,
        },
        InputEvent::Key {
            scancode: 0x04,
            pressed: true,
        },
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
    ] {
        client_a
            .control_tx
            .send_control(&ControlMsg::Input(held))
            .await?;
    }
    let _ = ping_barrier(&mut client_a, "Suite 6 Viewer A").await?;
    let held_before = rec_state
        .lock()
        .map_err(|_| anyhow!("Suite 6 rec_state mutex poisoned"))?
        .tracker
        .active_count();

    let (client_b, welcome_b) = vhost.connect("verify-takeover-b").await?;
    let mut dec_b = decoder_for_welcome(&welcome_b)?;
    let mut takeover_idr = false;
    for _ in 0..2usize {
        let pkt_b =
            tokio::time::timeout(Duration::from_secs(5), client_b.video.recv_video_frame())
                .await
                .context("Suite 6 Viewer B takeover frame timeout")??;
        if pkt_b.header.is_keyframe {
            takeover_idr = true;
        }
        let _ = dec_b.decode(&pkt_b)?;
    }

    let viewer_a_closed =
        tokio::time::timeout(Duration::from_secs(2), client_a.video.recv_video_frame())
            .await
            .is_ok_and(|res| res.is_err());

    let (residual_held, release_calls) = {
        let guard = rec_state
            .lock()
            .map_err(|_| anyhow!("Suite 6 rec_state mutex poisoned"))?;
        (guard.tracker.active_count(), guard.release_all_calls)
    };

    // Static-desktop reconnect TTFF: switch capturer to idle/static mode, close B, then connect C.
    static_flag.store(true, Ordering::Release);
    client_b.close("verify static desktop test");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let t0 = Instant::now();
    let (mut client_c, welcome_c) = vhost.connect("verify-static-c").await?;
    let mut dec_c = decoder_for_welcome(&welcome_c)?;
    let pkt_c = tokio::time::timeout(Duration::from_secs(5), client_c.video.recv_video_frame())
        .await
        .context("Suite 6 Viewer C static-desktop first frame timeout")??;
    let _ = dec_c.decode(&pkt_c)?;
    let static_ttff_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let static_idr = pkt_c.header.is_keyframe;

    // Clipboard bidirectional sync, anti-loop, & >256 KiB drop without blocking Ping/Pong.
    let mut clip_ok = true;
    let mut roundtrips = 0usize;
    for i in 0..10usize {
        let v2h = format!("viewer-to-host-{i}");
        client_c
            .control_tx
            .send_control(&ControlMsg::ClipboardText(v2h.clone()))
            .await?;
        client_c
            .control_tx
            .send_control(&ControlMsg::Ping {
                client_us: unix_now_us(),
            })
            .await?;
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(2), client_c.control_rx.recv_control())
                .await
                .context("Suite 6 clipboard Ping barrier timeout")??;
            match msg {
                ControlMsg::Pong { .. } => break,
                ControlMsg::ClipboardText(_) => {
                    // Viewer->Host must never echo back to Viewer.
                    clip_ok = false;
                }
                _ => {}
            }
        }
        {
            let guard = clip_state
                .lock()
                .map_err(|_| anyhow!("Suite 6 clip_state mutex poisoned"))?;
            if guard.remote_applied.last().map(String::as_str) != Some(v2h.as_str()) {
                clip_ok = false;
            }
        }

        let h2v = format!("host-to-viewer-{i}");
        {
            let mut guard = clip_state
                .lock()
                .map_err(|_| anyhow!("Suite 6 clip_state mutex poisoned"))?;
            guard.pending_local.push_back(h2v.clone());
        }
        let msg = tokio::time::timeout(Duration::from_secs(2), client_c.control_rx.recv_control())
            .await
            .context("Suite 6 host-to-viewer clipboard timeout")??;
        if msg != ControlMsg::ClipboardText(h2v) {
            clip_ok = false;
        }
        roundtrips += 1;
    }

    // Send oversized (>256 KiB) clipboard payload and verify it is ignored and Ping still completes fast.
    let applied_before_oversize = clip_state
        .lock()
        .map_err(|_| anyhow!("Suite 6 clip_state mutex poisoned"))?
        .remote_applied
        .len();
    let oversized = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1024);
    client_c
        .control_tx
        .send_control(&ControlMsg::ClipboardText(oversized))
        .await?;
    let ping_t0 = Instant::now();
    client_c
        .control_tx
        .send_control(&ControlMsg::Ping {
            client_us: unix_now_us(),
        })
        .await?;
    let mut ping_ok = false;
    while let Ok(Ok(msg)) =
        tokio::time::timeout(Duration::from_secs(1), client_c.control_rx.recv_control()).await
    {
        if matches!(msg, ControlMsg::Pong { .. }) {
            ping_ok = ping_t0.elapsed() < Duration::from_millis(200);
            break;
        }
    }
    let applied_after_oversize = clip_state
        .lock()
        .map_err(|_| anyhow!("Suite 6 clip_state mutex poisoned"))?
        .remote_applied
        .len();
    let oversize_dropped = applied_after_oversize == applied_before_oversize && ping_ok;

    client_c.close("verify suite 6 done");
    vhost.shutdown_checked("Suite 6 persistent host").await?;

    Ok(vec![
        CheckRow {
            suite: "6. Session Lifecycle",
            metric: "Reconnect & Bad Token",
            measured: format!("{reconnect_ok}/5 reconnects, {bad_rejected}/2 bad rejected"),
            threshold: "== 5/5 & 2/2",
            passed: reconnect_ok == 5 && bad_rejected == 2,
        },
        CheckRow {
            suite: "6. Session Lifecycle",
            metric: "Takeover Anti-Stuck-Key",
            measured: format!(
                "held={residual_held}/{held_before}, idr={takeover_idr}, evicted={viewer_a_closed}"
            ),
            threshold: "== 0 & IDR",
            passed: held_before == 3
                && residual_held == 0
                && release_calls >= 1
                && takeover_idr
                && viewer_a_closed,
        },
        CheckRow {
            suite: "6. Session Lifecycle",
            metric: "Static Reconnect TTFF",
            measured: format!("{static_ttff_ms:.2} ms (idr={static_idr})"),
            threshold: "<= 300.00 ms",
            passed: static_idr && static_ttff_ms <= 300.0,
        },
        CheckRow {
            suite: "6. Session Lifecycle",
            metric: "Clipboard & Anti-Loop",
            measured: format!("{roundtrips}/10 roundtrips, loop_free={clip_ok}, oversize_drop={oversize_dropped}"),
            threshold: "== 10/10 & safe",
            passed: roundtrips == 10 && clip_ok && oversize_dropped,
        },
    ])
}

type RecordedResolutionMap = Arc<Mutex<HashMap<u64, (u32, u32, Vec<u8>)>>>;
type RecordedMonitorMap = Arc<Mutex<HashMap<u64, (usize, u32, u32, Vec<u8>)>>>;

struct DynamicResolutionCapturer {
    primary: FineTextCapturer,
    alternate: FineTextCapturer,
    use_alt: Arc<AtomicBool>,
    recorded: RecordedResolutionMap,
    seq: u64,
}

impl DynamicResolutionCapturer {
    fn new(
        width: u32,
        height: u32,
        alt_width: u32,
        alt_height: u32,
    ) -> (Self, Arc<AtomicBool>, RecordedResolutionMap) {
        let use_alt = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(HashMap::new()));
        let cap = Self {
            primary: FineTextCapturer::new(width, height),
            alternate: FineTextCapturer::new(alt_width, alt_height),
            use_alt: Arc::clone(&use_alt),
            recorded: Arc::clone(&recorded),
            seq: 0,
        };
        (cap, use_alt, recorded)
    }
}

impl ScreenCapturer for DynamicResolutionCapturer {
    fn resolution(&self) -> (u32, u32) {
        if self.use_alt.load(Ordering::Acquire) {
            self.alternate.resolution()
        } else {
            self.primary.resolution()
        }
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        let maybe = if self.use_alt.load(Ordering::Acquire) {
            self.alternate.next_frame()?
        } else {
            self.primary.next_frame()?
        };
        Ok(maybe.map(|mut frame| {
            frame.seq = self.seq;
            self.seq += 1;
            if let Ok(mut map) = self.recorded.lock() {
                if map.len() > 32 {
                    if let Some(&oldest) = map.keys().min() {
                        map.remove(&oldest);
                    }
                }
                map.insert(frame.seq, (frame.width, frame.height, frame.data.clone()));
            }
            frame
        }))
    }
}

async fn measure_dynamic_resolution(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<(Vec<CheckRow>, f64)> {
    let (alt_w, alt_h) = if width > 1920 {
        (1920u32, 1080u32)
    } else {
        (1280u32, 720u32)
    };
    let (capturer, use_alt, recorded) = DynamicResolutionCapturer::new(width, height, alt_w, alt_h);
    let (inj, inj_state) = RecordingInjector::new();

    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        ChromaFormat::Yuv444,
        12000,
        60,
        true,
    )?
    .with_injector(Some(Box::new(inj)));
    let vhost = VerifyHost::spawn(prepared, true)?;

    let (mut client, welcome) = vhost.connect("verify-dynres-1").await?;
    let mut decoder = decoder_for_welcome(&welcome)?;

    // Warm up at initial resolution before switching.
    let mut init_ok = false;
    for _ in 0..10 {
        let pkt = tokio::time::timeout(Duration::from_secs(3), client.video.recv_video_frame())
            .await
            .context("Suite 7 initial frame timeout")??;
        let decoded = decoder.decode(&pkt)?;
        decoder.recycle_buffer(decoded.data);
        if decoded.width == width && decoded.height == height {
            init_ok = true;
            break;
        }
    }
    if !init_ok {
        bail!("Suite 7 never received initial {width}x{height} frame");
    }

    // Hold a modifier key across the resize to verify anti-stuck-key ReleaseAll runs on resize.
    client
        .control_tx
        .send_control(&ControlMsg::Input(InputEvent::Key {
            scancode: HID_KEY_LEFT_CTRL,
            pressed: true,
        }))
        .await?;
    let held_deadline = Instant::now() + Duration::from_secs(1);
    let mut held_before = 0usize;
    while Instant::now() < held_deadline {
        held_before = inj_state
            .lock()
            .map_err(|_| anyhow!("RecordingInjector mutex poisoned"))?
            .tracker
            .active_count();
        if held_before == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let down_started = Instant::now();
    use_alt.store(true, Ordering::Release);
    let mut down_ms = 0.0;
    let mut down_idr = false;
    let mut down_ssim = 0.0;
    let deadline_down = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline_down {
        let pkt = tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame())
            .await
            .context("Suite 7 downscale frame timeout")??;
        let seq = pkt.header.seq;
        let is_key = pkt.header.is_keyframe;
        let decoded = decoder.decode(&pkt)?;
        if decoded.width == alt_w && decoded.height == alt_h {
            down_ms = down_started.elapsed().as_secs_f64() * 1000.0;
            down_idr = is_key;
            let cand_bgra = raw_frame_to_bgra(&decoded)?;
            decoder.recycle_buffer(decoded.data);
            let ref_entry = recorded
                .lock()
                .map_err(|_| anyhow!("Suite 7 recorded mutex poisoned"))?
                .get(&seq)
                .cloned()
                .ok_or_else(|| anyhow!("Suite 7 missing reference frame seq={seq}"))?;
            if ref_entry.0 == alt_w && ref_entry.1 == alt_h {
                down_ssim = evaluate_bgra_quality(&ref_entry.2, &cand_bgra, alt_w, alt_h).ssim_luma;
            }
            break;
        }
        decoder.recycle_buffer(decoded.data);
    }

    let (held_after_resize, release_calls) = {
        let guard = inj_state
            .lock()
            .map_err(|_| anyhow!("RecordingInjector mutex poisoned"))?;
        (guard.tracker.active_count(), guard.release_all_calls)
    };

    let up_started = Instant::now();
    use_alt.store(false, Ordering::Release);
    let mut up_ms = 0.0;
    let mut up_idr = false;
    let mut up_ssim = 0.0;
    let deadline_up = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline_up {
        let pkt = tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame())
            .await
            .context("Suite 7 restore-res frame timeout")??;
        let seq = pkt.header.seq;
        let is_key = pkt.header.is_keyframe;
        let decoded = decoder.decode(&pkt)?;
        if decoded.width == width && decoded.height == height {
            up_ms = up_started.elapsed().as_secs_f64() * 1000.0;
            up_idr = is_key;
            let cand_bgra = raw_frame_to_bgra(&decoded)?;
            decoder.recycle_buffer(decoded.data);
            let ref_entry = recorded
                .lock()
                .map_err(|_| anyhow!("Suite 7 recorded mutex poisoned"))?
                .get(&seq)
                .cloned()
                .ok_or_else(|| anyhow!("Suite 7 missing reference frame seq={seq}"))?;
            if ref_entry.0 == width && ref_entry.1 == height {
                up_ssim = evaluate_bgra_quality(&ref_entry.2, &cand_bgra, width, height).ssim_luma;
            }
            break;
        }
        decoder.recycle_buffer(decoded.data);
    }

    // Flip once more to alternate resolution and confirm a fresh connection's `Welcome` reflects it.
    use_alt.store(true, Ordering::Release);
    let deadline_sync = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline_sync {
        let pkt = tokio::time::timeout(Duration::from_secs(2), client.video.recv_video_frame())
            .await
            .context("Suite 7 welcome-sync pre-frame timeout")??;
        let w = pkt.header.width;
        let h = pkt.header.height;
        let decoded = decoder.decode(&pkt)?;
        decoder.recycle_buffer(decoded.data);
        if w == alt_w && h == alt_h {
            break;
        }
    }
    client.close("verify suite 7 phase 1 done");

    let (client2, welcome2) = vhost.connect("verify-dynres-2").await?;
    let welcome_sync = matches!(
        welcome2,
        ControlMsg::Welcome { width: w2, height: h2, .. } if w2 == alt_w && h2 == alt_h
    );
    client2.close("verify suite 7 done");

    vhost.shutdown_checked("Suite 7 persistent host").await?;

    let max_ms = down_ms.max(up_ms);
    let idr_ok = down_idr && up_idr;
    let min_ssim = down_ssim.min(up_ssim);

    Ok((vec![
        CheckRow {
            suite: "7. Dynamic Resolution",
            metric: "Resize Recovery Time",
            measured: format!("max={max_ms:.2}ms ({down_ms:.1}/{up_ms:.1}, idr={idr_ok})"),
            threshold: "<= 500.00 ms",
            passed: idr_ok && max_ms > 0.0 && max_ms <= 500.0,
        },
        CheckRow {
            suite: "7. Dynamic Resolution",
            metric: "Post-Resize Quality",
            measured: format!(
                "ssim={min_ssim:.4}, held={held_after_resize}/{held_before}, wsync={welcome_sync}"
            ),
            threshold: ">= 0.96 & safe",
            passed: min_ssim >= 0.96
                && held_before == 1
                && held_after_resize == 0
                && release_calls >= 1
                && welcome_sync,
        },
    ], max_ms))
}

fn checked_idr(pkt: &EncodedPacket) -> Result<bool> {
    let idr = annex_b_has_idr(pkt);
    if pkt.header.is_keyframe != idr {
        bail!(
            "Suite 8 seq={} header keyframe={} disagrees with Annex B IDR={idr}",
            pkt.header.seq,
            pkt.header.is_keyframe
        );
    }
    Ok(idr)
}

const SUITE8_HIGH_MAX_KBPS: f64 = 15_000.0;
const SUITE8_LOW_MAX_KBPS: f64 = 3_000.0;

fn suite8_dynamic_gate(
    high_kbps: f64,
    low_kbps: f64,
    reduction_pct: f64,
    rec_ssim: f64,
    extra_idrs: usize,
    trace: &CodecTrace,
) -> bool {
    high_kbps <= SUITE8_HIGH_MAX_KBPS
        && low_kbps <= SUITE8_LOW_MAX_KBPS
        && reduction_pct >= 30.0
        && rec_ssim >= 0.96
        && trace.encoder.passes_reconfig(extra_idrs)
}

async fn measure_congestion_and_abr(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
    require_hw: bool,
) -> Result<Vec<CheckRow>> {
    // 1. PLI Storm Throttling over a live serve_sessions host.
    let mut prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(SyntheticCapturer::new(width, height)),
        encoder,
        ChromaFormat::Yuv444,
        12_000,
        60,
        true,
    )?;
    let pli_trace = watch_encoder(&mut prepared);
    let vhost = VerifyHost::spawn(prepared, true)?;
    let (mut client, _) = vhost.connect("verify-pli-throttle").await?;
    // Drain the initial session IDR before issuing the burst.
    let init_deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_initial_idr = false;
    while Instant::now() < init_deadline {
        let remaining = init_deadline.saturating_duration_since(Instant::now());
        let pkt = tokio::time::timeout(
            remaining.min(Duration::from_secs(1)),
            client.video.recv_video_frame(),
        )
        .await
        .context("Suite 8 initial IDR timeout")??;
        if checked_idr(&pkt)? {
            saw_initial_idr = true;
            break;
        }
    }
    if !saw_initial_idr {
        bail!("Suite 8 never received the initial Annex B IDR before the PLI burst");
    }

    for i in 0..8usize {
        client
            .control_tx
            .send_control(&PliRequest::DecodeError.message())
            .await?;
        if i + 1 < 8 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    let mut burst_idrs = 0usize;
    let mut burst_frames = 0usize;
    let observe_deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < observe_deadline {
        let rem = observe_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, client.video.recv_video_frame()).await {
            Ok(Ok(pkt)) => {
                burst_frames += 1;
                burst_idrs += usize::from(checked_idr(&pkt)?);
            }
            Ok(Err(err)) => return Err(err).context("Suite 8 reading PLI burst"),
            Err(_) => break,
        }
    }

    client.close("verify suite 8 done");
    vhost.shutdown_checked("Suite 8").await?;
    let pli_trace = finish_encoder_trace(pli_trace, 1 + burst_frames)?;

    // 2. In-place dynamic bitrate reconfiguration + post-recovery SSIM check.
    let mut enc = DesktopEncoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width,
        height,
        fps: 60,
        bitrate_kbps: 12_000,
        preference: encoder,
        chroma: ChromaFormat::Yuv444,
    })?;
    let mut dec = FfmpegH264Decoder::new_for_codec(enc.codec())?;
    let mut trace = CodecTrace {
        encoder: BackendTrace::new(BackendSample::encoder(&enc)),
        decoder: BackendTrace::new(BackendSample::decoder(&dec)),
    };
    let mut fine = FineTextCapturer::new(width, height);
    let base = fine
        .next_frame()?
        .ok_or_else(|| anyhow!("FineTextCapturer returned None"))?;
    let stride = width * 4;
    let window_width = width / 2;
    let window_height = height / 2;
    let make_textured = |seq: u64| {
        let mut frame = base.clone();
        let x0 = width / 4;
        let y0 = height / 4;
        for y in 0..window_height as usize {
            let sy = y.wrapping_add((seq as usize) * 7);
            let by = sy >> 4;
            let row = (y0 as usize + y) * stride as usize;
            for x in 0..window_width as usize {
                let idx = row + (x0 as usize + x) * 4;
                let bx = x >> 4;
                let tile = ((bx.wrapping_mul(37) ^ by.wrapping_mul(73))
                    .wrapping_add((seq as usize) * 3))
                    & 0xff;
                // Keep entropy at the tile level. A solid 16x16 cell preserves
                // motion and color range while leaving HEVC usable block modes.
                let r = tile as u8;
                let g = (tile ^ 0x5a) as u8;
                let b = ((bx.wrapping_add(by)) * 29) as u8;
                frame.data[idx..idx + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
        frame.seq = seq;
        frame.capture_us = unix_now_us();
        frame
    };
    let mut high_bytes = 0usize;
    let mut extra_idrs = 0usize;
    for seq in 0..25u64 {
        let pkt = enc.encode(&make_textured(seq), false)?;
        trace.encoder.observe(BackendSample::encoder(&enc));
        let idr = checked_idr(&pkt)?;
        if seq > 0 {
            extra_idrs += usize::from(idr);
            high_bytes += pkt.payload.len();
        } else if !idr {
            bail!("Suite 8 expected an initial Annex B IDR");
        }
        let d = dec.decode(&pkt)?;
        trace.decoder.observe(BackendSample::decoder(&dec));
        dec.recycle_buffer(d.data);
    }
    let high_avg = (high_bytes / 24).max(1);

    enc.update_rate(1_500)?;
    trace.encoder.observe(BackendSample::encoder(&enc));
    let mut low_bytes = 0usize;
    for i in 0..35u64 {
        let pkt = enc.encode(&make_textured(25 + i), false)?;
        trace.encoder.observe(BackendSample::encoder(&enc));
        extra_idrs += usize::from(checked_idr(&pkt)?);
        if i >= 10 {
            low_bytes += pkt.payload.len();
        }
        let d = dec.decode(&pkt)?;
        trace.decoder.observe(BackendSample::decoder(&dec));
        dec.recycle_buffer(d.data);
    }
    let low_avg = low_bytes / 25;
    let reduction_pct = (1.0 - (low_avg as f64 / high_avg as f64)) * 100.0;
    let high_kbps = high_avg as f64 * 60.0 * 8.0 / 1000.0;
    let low_kbps = low_avg as f64 * 60.0 * 8.0 / 1000.0;

    enc.update_rate(12_000)?;
    trace.encoder.observe(BackendSample::encoder(&enc));
    let mut fine = FineTextCapturer::new(width, height);
    let mut rec_ssim = 0.0;
    for i in 0..6u64 {
        let raw = fine
            .next_frame()?
            .ok_or_else(|| anyhow!("FineTextCapturer returned None"))?;
        let pkt = enc.encode(&raw, i == 0)?;
        trace.encoder.observe(BackendSample::encoder(&enc));
        let idr = checked_idr(&pkt)?;
        if i == 0 && !idr {
            bail!("Suite 8 missing requested recovery IDR");
        }
        extra_idrs += usize::from(i != 0 && idr);
        let decoded = dec.decode(&pkt)?;
        trace.decoder.observe(BackendSample::decoder(&dec));
        if i == 5 {
            let bgra = raw_frame_to_bgra(&decoded)?;
            rec_ssim = evaluate_bgra_quality(&raw.data, &bgra, width, height).ssim_luma;
        }
        dec.recycle_buffer(decoded.data);
    }

    Ok(vec![
        CheckRow {
            suite: "8. Congestion & ABR",
            metric: "PLI Storm Throttling",
            measured: format!(
                "initial_idr={saw_initial_idr}, idrs={burst_idrs}/8 bursts ({burst_frames}f), {}",
                pli_trace.describe()
            ),
            threshold: "1..=3 IDRs, >=4 frames",
            passed: (1..=3).contains(&burst_idrs) && burst_frames >= 4
                && !pli_trace.fell_back() && (!require_hw || pli_trace.all_hw()),
        },
        CheckRow {
            suite: "8. Congestion & ABR",
            metric: "Dynamic Bitrate Reconfig",
            measured: format!(
                "high={high_avg} B/{high_kbps:.0} kbps, low={low_avg} B/{low_kbps:.0} kbps (-{reduction_pct:.1}%), rec_ssim={rec_ssim:.4}, extra_idrs={extra_idrs}, {}",
                trace.describe(),
            ),
            threshold: "high<=15000kbps, low<=3000kbps, drop>=30%, SSIM>=0.96, no fallback/extra IDR for IDR-free RC",
            passed: suite8_dynamic_gate(
                high_kbps,
                low_kbps,
                reduction_pct,
                rec_ssim,
                extra_idrs,
                &trace,
            ) && (!require_hw || trace.passes_hw()),
        },
    ])
}

struct MultiMonitorCapturer {
    monitors: Vec<CaptureMonitor>,
    sources: Vec<FineTextCapturer>,
    active: usize,
    recorded: RecordedMonitorMap,
    seq: u64,
}

impl MultiMonitorCapturer {
    fn new(
        width: u32,
        height: u32,
        alt_width: u32,
        alt_height: u32,
    ) -> (Self, RecordedMonitorMap) {
        let recorded = Arc::new(Mutex::new(HashMap::new()));
        let monitors = vec![
            CaptureMonitor {
                index: 0,
                name: "Mon-1".to_string(),
                width,
                height,
                is_primary: true,
            },
            CaptureMonitor {
                index: 1,
                name: "Mon-2".to_string(),
                width,
                height,
                is_primary: false,
            },
            CaptureMonitor {
                index: 2,
                name: "Mon-3".to_string(),
                width: alt_width,
                height: alt_height,
                is_primary: false,
            },
        ];
        let sources = vec![
            FineTextCapturer::new(width, height),
            FineTextCapturer::new(width, height),
            FineTextCapturer::new(alt_width, alt_height),
        ];
        (
            Self {
                monitors,
                sources,
                active: 0,
                recorded: Arc::clone(&recorded),
                seq: 0,
            },
            recorded,
        )
    }
}

impl ScreenCapturer for MultiMonitorCapturer {
    fn resolution(&self) -> (u32, u32) {
        let m = &self.monitors[self.active];
        (m.width, m.height)
    }

    fn monitors(&self) -> (Vec<CaptureMonitor>, usize) {
        (self.monitors.clone(), self.active)
    }

    fn switch_monitor(&mut self, index: usize) -> Result<bool> {
        if index >= self.monitors.len() {
            bail!(
                "MultiMonitorCapturer index {index} out of range (count={})",
                self.monitors.len()
            );
        }
        if index == self.active {
            return Ok(false);
        }
        self.active = index;
        Ok(true)
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        let idx = self.active;
        let Some(mut frame) = self.sources[idx].next_frame()? else {
            return Ok(None);
        };
        if idx == 1 {
            // Visually distinguish Monitor 1 from same-resolution Monitor 0 so SSIM
            // proves Monitor 1's actual buffer was encoded and received after SwitchMonitor.
            let banner_bytes = (frame.stride as usize)
                .saturating_mul((frame.height as usize).min(180))
                .min(frame.data.len());
            for px in frame.data[..banner_bytes].as_chunks_mut::<4>().0 {
                px[0] ^= 0xff;
                px[1] ^= 0x55;
                px[2] ^= 0xff;
            }
        }
        frame.seq = self.seq;
        self.seq += 1;
        if let Ok(mut map) = self.recorded.lock() {
            if map.len() > 32 {
                if let Some(&oldest) = map.keys().min() {
                    map.remove(&oldest);
                }
            }
            map.insert(frame.seq, (idx, frame.width, frame.height, frame.data.clone()));
        }
        Ok(Some(frame))
    }
}

async fn await_monitor_switch_result(
    video: &localdesk_transport::VideoReceiver,
    ctrl_rx: &mut tokio::sync::mpsc::UnboundedReceiver<ControlMsg>,
    decoder: &mut FfmpegH264Decoder,
    recorded: &RecordedMonitorMap,
    last_seq: &mut Option<u64>,
    (target_idx, expected_w, expected_h): (usize, u32, u32),
    label: &str,
) -> Result<(f64, f64, bool)> {
    let started = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_list = false;
    let mut saw_idr = false;
    let mut ssim = 0.0;

    while Instant::now() < deadline && !(saw_list && saw_idr) {
        while let Ok(msg) = ctrl_rx.try_recv() {
            if matches!(
                msg,
                ControlMsg::MonitorList { active_index, .. } if active_index as usize == target_idx
            ) {
                saw_list = true;
            }
        }
        if saw_list && saw_idr {
            break;
        }
        let pkt = tokio::time::timeout(Duration::from_secs(2), video.recv_video_frame())
            .await
            .with_context(|| format!("Suite 9 {label} video timeout"))??;
        let seq = pkt.header.seq;
        if let Some(prev) = *last_seq {
            if seq <= prev {
                bail!("Suite 9 {label} non-monotonic seq: got {seq} after {prev}");
            }
        }
        *last_seq = Some(seq);
        let is_key = pkt.header.is_keyframe;
        let decoded = decoder.decode(&pkt)?;
        let rec_entry = recorded
            .lock()
            .map_err(|_| anyhow!("Suite 9 recorded mutex poisoned"))?
            .get(&seq)
            .cloned();
        if !saw_idr
            && is_key
            && decoded.width == expected_w
            && decoded.height == expected_h
            && matches!(&rec_entry, Some((mon_idx, rw, rh, _)) if *mon_idx == target_idx && *rw == expected_w && *rh == expected_h)
        {
            let cand_bgra = raw_frame_to_bgra(&decoded)?;
            if let Some((_, _, _, ref_bgra)) = rec_entry {
                ssim = evaluate_bgra_quality(&ref_bgra, &cand_bgra, expected_w, expected_h)
                    .ssim_luma;
            }
            saw_idr = true;
        }
        decoder.recycle_buffer(decoded.data);
    }

    while !saw_list && Instant::now() < deadline {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(200), ctrl_rx.recv()).await
        {
            if matches!(
                msg,
                ControlMsg::MonitorList { active_index, .. } if active_index as usize == target_idx
            ) {
                saw_list = true;
            }
        }
    }

    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok((elapsed_ms, ssim, saw_list && saw_idr))
}

async fn measure_multi_monitor_switch(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<(Vec<CheckRow>, f64)> {
    let (alt_w, alt_h) = if width > 1920 {
        (1920u32, 1080u32)
    } else {
        (1280u32, 720u32)
    };
    let (capturer, recorded) = MultiMonitorCapturer::new(width, height, alt_w, alt_h);
    let (inj, inj_state) = RecordingInjector::new();

    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        ChromaFormat::Yuv444,
        12_000,
        60,
        true,
    )?
    .with_injector(Some(Box::new(inj)));
    let vhost = VerifyHost::spawn(prepared, true)?;

    let (mut client, welcome) = vhost.connect("verify-multimon").await?;
    let mut decoder = decoder_for_welcome(&welcome)?;
    let session_handle = client.handle();

    let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut raw_ctrl_rx = client.control_rx;
    let ctrl_fwd = tokio::spawn(async move {
        while let Ok(msg) = raw_ctrl_rx.recv_control().await {
            if ctrl_tx.send(msg).is_err() {
                break;
            }
        }
    });

    let mut saw_init_list = false;
    let list_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < list_deadline && !saw_init_list {
        if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(250), ctrl_rx.recv()).await
        {
            if matches!(
                msg,
                ControlMsg::MonitorList { ref monitors, active_index: 0 } if monitors.len() == 3
            ) {
                saw_init_list = true;
            }
        }
    }
    let mut init_frame_ok = false;
    let mut last_seq: Option<u64> = None;
    for _ in 0..8 {
        let pkt = tokio::time::timeout(Duration::from_secs(3), client.video.recv_video_frame())
            .await
            .context("Suite 9 initial frame timeout")??;
        if let Some(prev) = last_seq {
            if pkt.header.seq <= prev {
                bail!("Suite 9 initial non-monotonic seq: got {} after {prev}", pkt.header.seq);
            }
        }
        last_seq = Some(pkt.header.seq);
        let decoded = decoder.decode(&pkt)?;
        decoder.recycle_buffer(decoded.data);
        if decoded.width == width && decoded.height == height {
            init_frame_ok = true;
            break;
        }
    }
    if !saw_init_list || !init_frame_ok {
        bail!("Suite 9 did not observe initial 3-monitor list and frame");
    }

    // Hold a modifier key before switching to confirm anti-stuck-key ReleaseAll fires.
    client
        .control_tx
        .send_control(&ControlMsg::Input(InputEvent::Key {
            scancode: HID_KEY_LEFT_CTRL,
            pressed: true,
        }))
        .await?;
    let held_deadline = Instant::now() + Duration::from_secs(1);
    let mut held_before = 0usize;
    while Instant::now() < held_deadline {
        held_before = inj_state
            .lock()
            .map_err(|_| anyhow!("RecordingInjector mutex poisoned"))?
            .tracker
            .active_count();
        if held_before == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    client
        .control_tx
        .send_control(&ControlMsg::SwitchMonitor { index: 1 })
        .await?;
    let (s1_ms, s1_ssim, s1_ok) = await_monitor_switch_result(
        &client.video,
        &mut ctrl_rx,
        &mut decoder,
        &recorded,
        &mut last_seq,
        (1, width, height),
        "0->1",
    )
    .await?;

    let (held_after, release_calls) = {
        let guard = inj_state
            .lock()
            .map_err(|_| anyhow!("RecordingInjector mutex poisoned"))?;
        (guard.tracker.active_count(), guard.release_all_calls)
    };

    client
        .control_tx
        .send_control(&ControlMsg::SwitchMonitor { index: 2 })
        .await?;
    let (s2_ms, s2_ssim, s2_ok) = await_monitor_switch_result(
        &client.video,
        &mut ctrl_rx,
        &mut decoder,
        &recorded,
        &mut last_seq,
        (2, alt_w, alt_h),
        "1->2",
    )
    .await?;

    client
        .control_tx
        .send_control(&ControlMsg::SwitchMonitor { index: 0 })
        .await?;
    let (s0_ms, s0_ssim, s0_ok) = await_monitor_switch_result(
        &client.video,
        &mut ctrl_rx,
        &mut decoder,
        &recorded,
        &mut last_seq,
        (0, width, height),
        "2->0",
    )
    .await?;

    ctrl_fwd.abort();
    let _ = ctrl_fwd.await;
    drop(client.control_tx);
    drop(client.video);
    session_handle.close(0, b"verify suite 9 done");
    vhost.shutdown_checked("Suite 9 persistent host").await?;

    let max_ms = s1_ms.max(s2_ms).max(s0_ms);
    let min_ssim = s1_ssim.min(s2_ssim).min(s0_ssim);
    let all_synced = s1_ok && s2_ok && s0_ok;

    Ok((vec![
        CheckRow {
            suite: "9. Multi-Monitor Switch",
            metric: "Same/Cross-Res Switch",
            measured: format!(
                "max={max_ms:.1}ms ({s1_ms:.0}/{s2_ms:.0}/{s0_ms:.0}), ssim={min_ssim:.4}, ok={all_synced}"
            ),
            threshold: "<=500ms & >=0.96",
            passed: all_synced && max_ms > 0.0 && max_ms <= 500.0 && min_ssim >= 0.96,
        },
        CheckRow {
            suite: "9. Multi-Monitor Switch",
            metric: "Switch Key Release Safety",
            measured: format!("held={held_after}/{held_before}, release_all={release_calls}"),
            threshold: "0 stuck keys",
            passed: held_before == 1 && held_after == 0 && release_calls >= 1,
        },
    ], max_ms))
}

struct IdleSuspendVerifyCapturer {
    source: FineTextCapturer,
    transitions: Arc<Mutex<Vec<bool>>>,
    frames_while_paused: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
    emitted: u64,
}

impl ScreenCapturer for IdleSuspendVerifyCapturer {
    fn resolution(&self) -> (u32, u32) {
        self.source.resolution()
    }

    fn set_capture_active(&mut self, active: bool) -> Result<()> {
        self.paused.store(!active, Ordering::Release);
        if let Ok(mut guard) = self.transitions.lock() {
            guard.push(active);
        }
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        if self.paused.load(Ordering::Acquire) {
            self.frames_while_paused.fetch_add(1, Ordering::Relaxed);
        }
        if self.emitted > 0 {
            std::thread::sleep(Duration::from_millis(15));
            return Ok(None);
        }
        let frame = self.source.next_frame()?;
        if frame.is_some() {
            self.emitted += 1;
        }
        Ok(frame)
    }
}

async fn measure_idle_suspend_and_image_clipboard(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<(Vec<CheckRow>, f64)> {
    // Part A: Idle & minimized capture suspension + static-desktop resume IDR TTFF <= 200ms.
    let transitions = Arc::new(Mutex::new(Vec::new()));
    let frames_while_paused = Arc::new(AtomicU64::new(0));
    let paused_flag = Arc::new(AtomicBool::new(false));
    let capturer = IdleSuspendVerifyCapturer {
        source: FineTextCapturer::new(width, height),
        transitions: Arc::clone(&transitions),
        frames_while_paused: Arc::clone(&frames_while_paused),
        paused: Arc::clone(&paused_flag),
        emitted: 0,
    };
    let prepared_a = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        ChromaFormat::Yuv444,
        12_000,
        60,
        true,
    )?;
    let vhost_a = VerifyHost::spawn(prepared_a, true)?;

    tokio::time::sleep(Duration::from_millis(80)).await;
    let idle_suspended = transitions.lock().ok().is_some_and(|g| g.as_slice() == [false]);

    let (mut client_a, _) = vhost_a.connect("verify-suspend").await?;
    let init_pkt = tokio::time::timeout(Duration::from_secs(3), client_a.video.recv_video_frame())
        .await
        .context("Suite 10 initial frame timeout")??;
    let init_seq = init_pkt.header.seq;
    let connect_resumed = transitions
        .lock()
        .ok()
        .is_some_and(|g| g.as_slice() == [false, true]);

    client_a
        .control_tx
        .send_control(&ControlMsg::SetStreaming { paused: true })
        .await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    while tokio::time::timeout(Duration::from_millis(30), client_a.video.recv_video_frame())
        .await
        .is_ok()
    {}
    let pause_suspended = transitions
        .lock()
        .ok()
        .is_some_and(|g| g.as_slice() == [false, true, false]);
    let zero_during_pause =
        tokio::time::timeout(Duration::from_millis(120), client_a.video.recv_video_frame())
            .await
            .is_err();

    let resume_started = Instant::now();
    client_a
        .control_tx
        .send_control(&ControlMsg::SetStreaming { paused: false })
        .await?;
    let resume_pkt = tokio::time::timeout(Duration::from_secs(2), client_a.video.recv_video_frame())
        .await
        .context("Suite 10 resume IDR timeout")??;
    let resume_ttff_ms = resume_started.elapsed().as_secs_f64() * 1000.0;
    let resume_idr_ok = resume_pkt.header.is_keyframe && resume_pkt.header.seq > init_seq;

    let session_a = client_a.handle();
    drop(client_a);
    session_a.close(0, b"suite 10 part a done");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let disconnect_suspended = transitions
        .lock()
        .ok()
        .is_some_and(|g| g.as_slice() == [false, true, false, true, false]);
    let paused_cap_frames = frames_while_paused.load(Ordering::Relaxed);
    vhost_a.shutdown_checked("Suite 10 Part A host").await?;

    let suspend_ok = idle_suspended
        && connect_resumed
        && pause_suspended
        && zero_during_pause
        && resume_idr_ok
        && disconnect_suspended
        && paused_cap_frames == 0
        && resume_ttff_ms <= 200.0;

    // Part B: 1920x1080 PNG bidirectional QUIC bulk clipboard + anti-loop + concurrent Ping RTT.
    let mut img_cap = FineTextCapturer::new(1920, 1080);
    let mut ref_a = img_cap
        .next_frame()?
        .ok_or_else(|| anyhow!("FineTextCapturer 1080p returned None"))?
        .data;
    // Ensure non-empty alternating alpha variation doesn't affect 24/32-bit exactness check.
    for px in ref_a.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    let png_v2h = encode_bgra_to_png(1920, 1080, &ref_a)?;

    let mut ref_b = ref_a.clone();
    for (i, b) in ref_b.iter_mut().step_by(4).enumerate() {
        *b = b.wrapping_add((i & 0x3f) as u8).wrapping_add(17);
    }
    let png_h2v = encode_bgra_to_png(1920, 1080, &ref_b)?;

    let (mem_clip, clip_state) = MemoryClipboard::new();
    let prepared_b = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(SyntheticCapturer::new(width, height)),
        encoder,
        ChromaFormat::Yuv444,
        12_000,
        60,
        true,
    )?
    .with_clipboard(Some(Box::new(mem_clip)));
    let vhost_b = VerifyHost::spawn(prepared_b, true)?;

    let (mut client_b, _) = vhost_b.connect("verify-img-clip").await?;
    let _ = tokio::time::timeout(Duration::from_secs(3), client_b.video.recv_video_frame())
        .await
        .context("Suite 10 Part B warmup frame timeout")??;
    let bulk_tx = client_b.bulk_sender();
    let bulk_rx = client_b.bulk_receiver();

    let msg_v2h = BulkMessage::ClipboardImagePng(png_v2h.clone());
    let (send_res, ping_v2h_ms) = tokio::join!(
        bulk_tx.send_bulk(&msg_v2h),
        ping_barrier(&mut client_b, "bulk-v2h"),
    );
    send_res?;
    let ping_v2h_ms = ping_v2h_ms?;

    let v2h_deadline = Instant::now() + Duration::from_secs(2);
    let mut v2h_applied = None;
    while Instant::now() < v2h_deadline {
        if let Some(got) = clip_state
            .lock()
            .map_err(|_| anyhow!("MemoryClipboard mutex poisoned"))?
            .remote_applied_images
            .first()
            .cloned()
        {
            v2h_applied = Some(got);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let v2h_exact = match v2h_applied {
        Some(got) => {
            let (dw, dh, dec_bgra) = decode_png_to_bgra(&got)?;
            dw == 1920 && dh == 1080 && dec_bgra == ref_a
        }
        None => false,
    };

    {
        let mut st = clip_state
            .lock()
            .map_err(|_| anyhow!("MemoryClipboard mutex poisoned"))?;
        st.pending_local_images.push_back(png_h2v.clone());
    }
    let (recv_res, ping_h2v_ms) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(3), bulk_rx.recv_bulk()),
        ping_barrier(&mut client_b, "bulk-h2v"),
    );
    let ping_h2v_ms = ping_h2v_ms?;
    let h2v_msg = recv_res.context("Suite 10 Host->Viewer PNG timeout")??;
    let h2v_exact = match h2v_msg {
        BulkMessage::ClipboardImagePng(got) => {
            let (dw, dh, dec_bgra) = decode_png_to_bgra(&got)?;
            dw == 1920 && dh == 1080 && dec_bgra == ref_b
        }
    };

    // 5 alternating exchanges through ClipboardImageGuard -> 0 echo loops.
    let mut host_guard = ClipboardImageGuard::new();
    let mut viewer_guard = ClipboardImageGuard::new();
    let mut echo_loops = 0usize;
    let mut alt_ok = true;
    for step in 0..5u8 {
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&[step, step.wrapping_add(1), 0x55, 0xAA]);
        if step % 2 == 0 {
            if !viewer_guard.should_send_local(&png) || !host_guard.accept_remote(&png) {
                alt_ok = false;
            }
            if host_guard.should_send_local(&png) || viewer_guard.should_send_local(&png) {
                echo_loops += 1;
            }
        } else {
            if !host_guard.should_send_local(&png) || !viewer_guard.accept_remote(&png) {
                alt_ok = false;
            }
            if viewer_guard.should_send_local(&png) || host_guard.should_send_local(&png) {
                echo_loops += 1;
            }
        }
    }

    let mut oversized = PNG_SIGNATURE.to_vec();
    oversized.resize(MAX_CLIPBOARD_IMAGE_BYTES + 1, 0);
    let invalid_rejected = bulk_tx
        .send_bulk(&BulkMessage::ClipboardImagePng(oversized.clone()))
        .await
        .is_err()
        && bulk_tx
            .send_bulk(&BulkMessage::ClipboardImagePng(b"not-a-png".to_vec()))
            .await
            .is_err()
        && !host_guard.should_send_local(&oversized)
        && !host_guard.accept_remote(b"not-a-png");

    let max_ping_rtt_ms = ping_v2h_ms.max(ping_h2v_ms);

    let session_b = client_b.handle();
    drop(client_b);
    session_b.close(0, b"suite 10 part b done");
    vhost_b.shutdown_checked("Suite 10 Part B host").await?;

    Ok((vec![
        CheckRow {
            suite: "10. Idle & ImgClip",
            metric: "Idle/Paused Suspend & TTFF",
            measured: format!(
                "ttff={resume_ttff_ms:.1}ms, paused_frames={paused_cap_frames}, ok={suspend_ok}"
            ),
            threshold: "<=200ms & 0 frames",
            passed: suspend_ok,
        },
        CheckRow {
            suite: "10. Idle & ImgClip",
            metric: "1080p PNG Sync & Ping RTT",
            measured: format!(
                "px={}/{}, echo={echo_loops}, rej={invalid_rejected}, rtt={max_ping_rtt_ms:.2}ms",
                v2h_exact && h2v_exact,
                alt_ok
            ),
            threshold: "exact,0 echo,<=25ms",
            passed: v2h_exact
                && h2v_exact
                && alt_ok
                && echo_loops == 0
                && invalid_rejected
                && max_ping_rtt_ms <= 25.0,
        },
    ], resume_ttff_ms))
}

fn print_summary_table(width: u32, height: u32, rows: &[VerifyCheckItem], codec_notes: &[String]) {
    println!();
    println!("=== LocalDesk Automated Verification ({width}x{height} over 127.0.0.1 QUIC) ===");
    for note in codec_notes {
        println!("{note}");
    }
    println!(
        "{:<24} | {:<24} | {:<36} | {:<12} | Status",
        "Suite", "Metric", "Measured", "Threshold"
    );
    println!("{}", "-".repeat(113));
    for r in rows {
        println!(
            "{:<24} | {:<24} | {:<36} | {:<12} | {}",
            r.suite,
            r.metric,
            r.measured,
            r.threshold,
            if r.passed { "PASS" } else { "FAIL" }
        );
    }
    println!("{}", "-".repeat(113));
    let total = rows.len();
    let passed = rows.iter().filter(|r| r.passed).count();
    println!("SUMMARY: {passed}/{total} checks PASSED");
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    fn test_host(host_task: tokio::task::JoinHandle<Result<()>>) -> VerifyHost {
        VerifyHost {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            fp: "0".repeat(64),
            token: "000000".into(),
            stop: Arc::new(AtomicBool::new(false)),
            host_task,
        }
    }

    #[test]
    fn wrong_token_always_differs_including_boundaries() -> Result<()> {
        for token in ["000000", "000001", "123456", "999998", "999999"] {
            let wrong = VerifyHost::wrong_token(token)?;
            assert_ne!(wrong, token);
            assert_eq!(wrong.len(), 6);
            assert!(wrong.bytes().all(|b| b.is_ascii_digit()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn handshake_timeout_is_not_a_pairing_rejection() -> Result<()> {
        // A bound, silent UDP socket cannot send a Reject or be reused by another test.
        let silent = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut host = test_host(tokio::spawn(async { Ok(()) }));
        host.addr = silent.local_addr()?;
        let err = host.connect_rejected("no-reply").await.unwrap_err();
        assert!(err.is::<tokio::time::error::Elapsed>(), "{err:#}");
        assert!(!err.is::<PairingRejectedError>());
        host.shutdown_checked("silent endpoint").await
    }

    #[tokio::test]
    async fn shutdown_propagates_host_error() {
        let host = test_host(tokio::spawn(async { bail!("injected host failure") }));
        let err = host.shutdown_checked("test").await.unwrap_err();
        assert_eq!(err.root_cause().to_string(), "injected host failure");
    }

    #[tokio::test]
    async fn shutdown_propagates_host_panic() {
        let host = test_host(tokio::spawn(async { panic!("injected host panic") }));
        let err = host.shutdown_checked("test").await.unwrap_err();
        assert!(err
            .downcast_ref::<tokio::task::JoinError>()
            .is_some_and(|e| e.is_panic()));
    }

    const NATIVE: BackendSample = BackendSample {
        name: "native_hevc_nvenc",
        backend: CodecBackend::NativeNvenc,
        idr_free: Some(true),
    };
    const CUDA: BackendSample = BackendSample {
        name: "hevc-cuda",
        backend: CodecBackend::FfmpegHardware,
        idr_free: None,
    };
    const FFMPEG: BackendSample = BackendSample {
        name: "hevc_nvenc",
        backend: CodecBackend::FfmpegHardware,
        idr_free: Some(false),
    };

    fn hardware_trace() -> CodecTrace {
        let mut trace = CodecTrace {
            encoder: BackendTrace::new(NATIVE),
            decoder: BackendTrace::new(CUDA),
        };
        assert!(!trace.passes_hw());
        trace.encoder.observe(NATIVE);
        trace.decoder.observe(CUDA);
        assert!(trace.passes_hw());
        trace
    }

    #[test]
    fn suite2_requires_encoder_observations_for_every_frame() {
        let trace = Arc::new(Mutex::new(hardware_trace().encoder));
        assert!(finish_encoder_trace(trace, 2).is_err());
    }

    #[test]
    fn suite2_detects_transient_software_encode_and_decode() {
        let mut trace = hardware_trace();
        trace.encoder.observe(BackendSample {
            name: "libx264",
            backend: CodecBackend::Software,
            idr_free: Some(false),
        });
        trace.encoder.observe(NATIVE);
        assert!(!trace.passes_hw());
        assert!(!trace.encoder.passes_reconfig(0));

        let mut trace = hardware_trace();
        trace.decoder.observe(BackendSample {
            name: "hevc-sw",
            backend: CodecBackend::Software,
            idr_free: None,
        });
        trace.decoder.observe(CUDA);
        assert!(!trace.passes_hw());
        assert_eq!(trace.decoder.names(), "hevc-cuda->hevc-sw->hevc-cuda");
    }

    #[test]
    fn native_to_ffmpeg_is_a_fallback_even_on_hardware() {
        let mut trace = hardware_trace();
        trace.encoder.observe(FFMPEG);
        assert!(trace.all_hw());
        assert!(!trace.encoder.all_native());
        assert!(trace.encoder.fell_back());
        assert!(!trace.passes_hw());
        assert!(!trace.encoder.passes_reconfig(0));
        assert!(!trace.encoder.passes_reconfig(1));
        trace.encoder.observe(NATIVE);
        assert!(!trace.passes_hw());
        assert!(!trace.encoder.passes_reconfig(0));
    }

    #[test]
    fn suite8_retains_idr_free_requirement_across_rate_changes() {
        let mut trace = hardware_trace().encoder;
        assert!(trace.passes_reconfig(0));
        assert!(!trace.passes_reconfig(1));
        trace.observe(BackendSample {
            idr_free: Some(false),
            ..NATIVE
        });
        assert!(!trace.passes_reconfig(0));
        let mut ffmpeg = BackendTrace::new(FFMPEG);
        ffmpeg.observe(FFMPEG);
        assert!(ffmpeg.passes_reconfig(1));
        ffmpeg.observe(NATIVE);
        assert!(!ffmpeg.passes_reconfig(1));
    }

    #[test]
    fn suite8_gate_checks_each_condition_independently() {
        let hw_trace = hardware_trace();
        let (high, low, reduction, ssim) = (11_500.0, 2_300.0, 80.0, 0.99);
        assert!(suite8_dynamic_gate(high, low, reduction, ssim, 0, &hw_trace));
        assert!(!suite8_dynamic_gate(15_001.0, low, reduction, ssim, 0, &hw_trace));
        assert!(!suite8_dynamic_gate(high, 3_001.0, reduction, ssim, 0, &hw_trace));
        assert!(!suite8_dynamic_gate(high, low, 29.9, ssim, 0, &hw_trace));
        assert!(!suite8_dynamic_gate(high, low, reduction, 0.959, 0, &hw_trace));
        assert!(!suite8_dynamic_gate(high, low, reduction, ssim, 1, &hw_trace));
    }

    #[test]
    fn suite8_gate_allows_extra_idr_for_ffmpeg() {
        let mut encoder = BackendTrace::new(FFMPEG);
        encoder.observe(FFMPEG);
        let trace = CodecTrace {
            encoder,
            ..hardware_trace()
        };
        assert!(trace.passes_hw());
        assert!(suite8_dynamic_gate(11_500.0, 2_300.0, 80.0, 0.99, 1, &trace));
    }

    #[test]
    fn suite8_rejects_header_and_annex_b_mismatch() {
        use localdesk_proto::VideoFrameHeader;
        for (codec, p, idr) in [
            (VideoCodec::H264, 0x41, 0x65),
            (VideoCodec::Hevc, 0x02, 0x26),
        ] {
            let mut pkt = EncodedPacket {
                header: VideoFrameHeader {
                    seq: 7,
                    width: 320,
                    height: 240,
                    codec,
                    chroma: ChromaFormat::Yuv420,
                    is_keyframe: true,
                    timestamps: Default::default(),
                    payload_len: 6,
                },
                payload: vec![0, 0, 0, 1, p, 1].into(),
            };
            assert!(checked_idr(&pkt).is_err());
            pkt.header.is_keyframe = false;
            assert!(!checked_idr(&pkt).unwrap());
            pkt.payload = vec![0, 0, 0, 1, idr, 1].into();
            assert!(checked_idr(&pkt).is_err());
            pkt.header.is_keyframe = true;
            assert!(checked_idr(&pkt).unwrap());
        }
    }
}

#[cfg(test)]
#[test]
fn pbt_verify_order_idle() {
    crate::pbt::check(|c| {
        let expected = verification_inputs();
        let mut events = expected.clone();
        let mut idle = IdleFrames {
            in_flight: (0..8).collect(),
            unexpected: 0,
        };
        let mut seen = [false; 8];
        let mut extras = 0;
        for &v in &c.0 {
            let idx = (v % 16) as usize;
            if idx >= 8 || seen[idx] {
                extras += 1;
            } else {
                seen[idx] = true;
            }
            idle.observe(idx as u64);
            assert_eq!(idle.unexpected, extras);
            events.swap(v as usize % expected.len(), idx);
        }
        assert_eq!(
            input_order_check(&expected, &events).passed,
            events == expected
        );
        events.pop();
        assert!(!input_order_check(&expected, &events).passed);
    });
}
