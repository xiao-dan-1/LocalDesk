use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{percentile_f64, LatencyStats, RawFrame, StageSummary};
use localdesk_media::{DecodedFrame, FfmpegH264Decoder};
use localdesk_proto::{unix_now_us, FrameTimestamps, PixelFormat};
use sdl2::event::Event;

use super::{
    connect_client_session, fit_window_size, parse_welcome_info, present_frame,
    push_recycled_frame_buf, spawn_session_workers, WorkerMode, viewer_sdl_hints, RemoteCursorState,
    SdlTexTarget, ViewerDisplay, ViewerLatest, ViewerTelemetryRecorder, ViewerUiShared,
};
use crate::observability::chroma_tag;
use crate::sys_metrics::{ProcessResourceMonitor, ResourceSampleSummary};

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

impl PatchColor {
    // After a timeout the patch may still show the previous color.
    fn next_stimulus(self) -> Option<(f32, Self)> {
        match self {
            Self::Green => Some((0.65, Self::Magenta)),
            Self::Magenta => Some((0.35, Self::Green)),
            Self::Other => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CaptureTiming {
    BeforeRequest,
    Uncertain,
    AfterRequest,
}

struct CaptureBoundary {
    host_request_us: i128,
    uncertainty_us: i128,
}

impl CaptureBoundary {
    fn new(sent_us: u64, offset_us: i64, rtt_us: u64) -> Self {
        Self {
            host_request_us: i128::from(sent_us) + i128::from(offset_us),
            // A midpoint clock estimate can be off by half the round trip.
            uncertainty_us: i128::from(rtt_us.div_ceil(2)),
        }
    }

    fn classify(&self, capture_us: u64) -> CaptureTiming {
        let delta = i128::from(capture_us) - self.host_request_us;
        if capture_us == 0 || delta.abs() <= self.uncertainty_us {
            CaptureTiming::Uncertain
        } else if delta < 0 {
            CaptureTiming::BeforeRequest
        } else {
            CaptureTiming::AfterRequest
        }
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct MtpObservations {
    pub no_followup: usize,
    pub unchanged: usize,
    pub changed: usize,
    pub uncertain_timeouts: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum PatchResponse {
    #[default]
    Waiting,
    Uncertain,
    Hit { capture_us: u64 },
    Unchanged { capture_us: u64 },
    Changed,
}

impl PatchResponse {
    fn observe(&mut self, boundary: &CaptureBoundary, capture_us: u64, matches: bool) -> bool {
        match self {
            Self::Waiting | Self::Uncertain if matches => match boundary.classify(capture_us) {
                CaptureTiming::BeforeRequest => {}
                CaptureTiming::Uncertain => *self = Self::Uncertain,
                CaptureTiming::AfterRequest => {
                    *self = Self::Hit { capture_us };
                    return true;
                }
            },
            Self::Hit { capture_us: last } | Self::Unchanged { capture_us: last }
                if capture_us > *last =>
            {
                *self = if matches { Self::Unchanged { capture_us } } else { Self::Changed };
            }
            _ => {}
        }
        false
    }

    fn record(self, totals: &mut MtpObservations) {
        match self {
            Self::Waiting => {}
            Self::Uncertain => totals.uncertain_timeouts += 1,
            Self::Hit { .. } => totals.no_followup += 1,
            Self::Unchanged { .. } => totals.unchanged += 1,
            Self::Changed => totals.changed += 1,
        }
    }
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

pub(crate) fn classify_center_patch(frame: &RawFrame) -> Result<PatchColor> {
    let (w, h, stride) = (frame.width as usize, frame.height as usize, frame.stride as usize);
    anyhow::ensure!(w >= 16 && h >= 16, "patch frame too small: {w}x{h}");
    let data = &frame.data;
    let average = |pixel: &dyn Fn(usize, usize) -> [u8; 3]| {
        let mut sums = [0u64; 3];
        let mut count = 0;
        for y in ((h / 2).saturating_sub(32)..(h / 2 + 32).min(h)).step_by(4) {
            for x in ((w / 2).saturating_sub(32)..(w / 2 + 32).min(w)).step_by(4) {
                for (sum, value) in sums.iter_mut().zip(pixel(x, y)) {
                    *sum += u64::from(value);
                }
                count += 1;
            }
        }
        sums.map(|s| s / count)
    };
    match frame.format {
        PixelFormat::Bgra => {
            anyhow::ensure!(
                stride / 4 >= w && data.len() / stride >= h,
                "invalid BGRA patch layout"
            );
            let [r, g, b] = average(&|x, y| {
                let i = y * stride + x * 4;
                [data[i + 2], data[i + 1], data[i]]
            });
            Ok(classify_rgb_patch(r, g, b))
        }
        PixelFormat::I420 | PixelFormat::Nv12 => {
            anyhow::ensure!(
                stride == w && w.is_multiple_of(2) && h.is_multiple_of(2)
                    && data.len() / w >= h + h / 2,
                "expected a complete, tightly packed 4:2:0 patch frame"
            );
            let (luma, chroma) = data.split_at(w * h);
            let [y, u, v] = average(&|x, y| {
                let i = (y / 2) * (w / 2) + x / 2;
                let (u, v) = if frame.format == PixelFormat::I420 {
                    (i, i + luma.len() / 4)
                } else {
                    (2 * i, 2 * i + 1)
                };
                [luma[y * w + x], chroma[u], chroma[v]]
            });
            Ok(classify_yuv_patch(y, u, v))
        }
        PixelFormat::I444 => bail!("unsupported I444 patch layout"),
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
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
            p50_ms: percentile_f64(&sorted, 0.50),
            p95_ms: percentile_f64(&sorted, 0.95),
            p99_ms: percentile_f64(&sorted, 0.99),
            max_ms: *sorted.last().unwrap_or(&0.0),
        })
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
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
    let dt_p50 = percentile_f64(&sorted_dt, 0.50);
    let dt_p95 = percentile_f64(&sorted_dt, 0.95);
    let dt_p99 = percentile_f64(&sorted_dt, 0.99);
    let dt_max = *sorted_dt.last().unwrap_or(&0.0);

    let mut jitters: Vec<f64> = dt_ms.windows(2).map(|w| (w[1] - w[0]).abs()).collect();
    jitters.sort_by(|a, b| a.total_cmp(b));
    let jit_p50 = percentile_f64(&jitters, 0.50);
    let jit_p95 = percentile_f64(&jitters, 0.95);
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

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct StagePercentilesReport {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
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

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct MtpStageBreakdown {
    pub input_to_cap: Option<LatencyPercentiles>,
    pub cap_to_enc: Option<LatencyPercentiles>,
    pub enc_to_send: Option<LatencyPercentiles>,
    pub net: Option<LatencyPercentiles>,
    pub dec: Option<LatencyPercentiles>,
    pub prs: Option<LatencyPercentiles>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct BenchRemoteReport {
    pub host_name: String,
    pub peer: String,
    pub resolution: String,
    pub chroma: String,
    pub encoder: String,
    pub decoder: String,
    pub datagrams_enabled: bool,
    pub mode: String,
    pub video_driver: String,
    pub renderer: String,
    pub cursor_rtt: Option<LatencyPercentiles>,
    pub cursor_timeouts: usize,
    pub motion_to_photon: Option<LatencyPercentiles>,
    pub mtp_breakdown: Option<MtpStageBreakdown>,
    pub mtp_timeouts: usize,
    pub mtp_observations: Option<MtpObservations>,
    pub mtp_skipped_reason: Option<String>,
    pub smoothness: SmoothnessSummary,
    pub encode_ms: Option<StagePercentilesReport>,
    pub net_ms: Option<StagePercentilesReport>,
    pub decode_ms: Option<StagePercentilesReport>,
    pub decode_queue_ms: Option<StagePercentilesReport>,
    pub decode_exec_ms: Option<StagePercentilesReport>,
    pub present_ms: Option<StagePercentilesReport>,
    pub total_ms: Option<StagePercentilesReport>,
    pub active_jitter_ms: Option<StagePercentilesReport>,
    pub frames_received: u64,
    pub queue_overwrites: u64,
    pub seq_gap_dropped: u64,
    pub decode_errors: u64,
    pub video_bitrate_kbps: f64,
    pub quic_rtt_ms: f64,
    pub quic_min_rtt_ms: f64,
    pub quic_loss_pct: f64,
    pub quic_congestion_events: u64,
    pub ping_min_rtt_ms: Option<f64>,
    pub clock_offset_us: i64,
    pub viewer_resources: ResourceSampleSummary,
}

fn pop_bench_frame(
    latest: &ViewerLatest,
    closed: &AtomicBool,
    wait: Duration,
) -> Result<Option<(DecodedFrame, FrameTimestamps, u64)>> {
    Ok(latest.wait_and_take_frame(closed, wait)?
        .map(|(frame, ts, start, _)| (frame, ts, start)))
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

fn cursor_at_target(pos: Option<(f32, f32)>, target: (f32, f32)) -> bool {
    const TOLERANCE: f32 = 0.05;
    pos.is_some_and(|(x, y)| (x - target.0).abs() < TOLERANCE && (y - target.1).abs() < TOLERANCE)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn classify_decoded_patch(
    gl: &crate::cuda_gl::CudaGlPresenter,
    frame: &DecodedFrame,
) -> Result<PatchColor> {
    match frame {
        DecodedFrame::Cpu(raw) => classify_center_patch(raw),
        DecodedFrame::Cuda(cuda) => gl.sample_cuda_center_rgb(cuda)
            .map(|(r, g, b)| classify_rgb_patch(u64::from(r), u64::from(g), u64::from(b)))
            .context("sample CUDA center pixel"),
    }
}

pub async fn run_bench_remote(opts: BenchRemoteOptions) -> Result<()> {
    let json = opts.json;
    let report = run_bench_remote_report(opts).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_bench_remote_report(&report);
    }
    Ok(())
}

async fn run_bench_remote_report(opts: BenchRemoteOptions) -> Result<BenchRemoteReport> {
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
    let workers = spawn_session_workers(session, &info, decoder, opts.addr, &shared, WorkerMode::Standalone);
    let ctrl_tx = workers.ctrl_out_tx.clone();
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

            let (video_driver, mut renderer_name) = sdl_state
                .as_ref()
                .map(|(_, _, _, _, vd, rn)| (vd.clone(), rn.clone()))
                .unwrap_or_else(|| ("headless".to_string(), "none".to_string()));

            let (mut display_opt, mut event_pump_opt) = match sdl_state {
                Some((_sdl, _video, d, ep, _, _)) => (Some(d), Some(ep)),
                None => (None, None),
            };
            let texture_creator = super::SdlCreator::new();
            let mut tex_w = info.stream_w.max(16);
            let mut tex_h = info.stream_h.max(16);
            let mut tex_format = PixelFormat::I420;
            let mut texture_opt = match display_opt.as_ref() {
                Some(display) => display.sdl_texture(&texture_creator, tex_w, tex_h)?,
                None => None,
            };
            let mut stream_w = info.stream_w;
            let mut stream_h = info.stream_h;
            let mut patch = (opts_run.mtp_probes > 0).then_some(PatchColor::Other);

            let mut handle_frame = |mut frame: DecodedFrame,
                                    mut ts: FrameTimestamps,
                                    mut sample: Option<&mut PatchColor>| -> Result<_> {
                stream_w = frame.width();
                stream_h = frame.height();
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                if let Some(display) = display_opt.as_mut() {
                    if let Some(name) = display.present_gl_or_fallback(
                        &mut frame,
                        &shared_run.prefer_cuda_zero_copy,
                        |gl, frame| {
                            if let Some(color) = sample.as_deref_mut() {
                                *color = classify_decoded_patch(gl, frame)?;
                            }
                            match frame {
                                DecodedFrame::Cuda(cuda) => gl.present_cuda(cuda, None, None, None),
                                DecodedFrame::Cpu(raw) => gl.present_cpu(raw, None, None, None),
                            }
                        },
                    )? {
                        renderer_name = name;
                        tex_w = stream_w;
                        tex_h = stream_h;
                        tex_format = PixelFormat::I420;
                        texture_opt = display.sdl_texture(&texture_creator, tex_w, tex_h)?;
                    }
                }
                if let DecodedFrame::Cpu(raw) = &frame {
                    if !display_opt.as_ref().is_some_and(ViewerDisplay::is_cuda_gl) {
                        if let Some(color) = sample {
                            *color = classify_center_patch(raw)?;
                        }
                    }
                    if let (Some(ViewerDisplay::Sdl(c)), Some(tc), Some(tex)) =
                        (display_opt.as_mut(), texture_creator.get(), texture_opt.as_mut())
                    {
                        let _ = present_frame(
                            c,
                            &mut SdlTexTarget {
                                creator: tc,
                                texture: tex,
                                tex_w: &mut tex_w,
                                tex_h: &mut tex_h,
                                tex_format: &mut tex_format,
                            },
                            raw,
                            None,
                            None,
                        )?;
                    }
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
                if shared_run.is_closed() {
                    bail!("session closed during warmup");
                }
                drain_bench_frames_until(
                    Instant::now() + Duration::from_millis(20),
                    Duration::from_millis(20),
                    &shared_run.latest,
                    shared_run.close_flag(),
                    &mut event_pump_opt,
                    |frame, ts, _| {
                        let _ = handle_frame(frame, ts, patch.as_mut())?;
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
                shared_run.close_flag(),
                &mut event_pump_opt,
                |frame, ts, _| {
                    let _ = handle_frame(frame, ts, patch.as_mut())?;
                    Ok(())
                },
            )?;

            // Phase A: Cursor-RTT (single-machine monotonic clock).
            let mut cursor_rtts = Vec::with_capacity(opts_run.cursor_probes);
            let mut cursor_timeouts = 0usize;
            for i in 0..opts_run.cursor_probes {
                if i == 0 {
                    ctrl_tx.send_motion(0.25, 0.70)?;
                    drain_bench_frames_until(
                        Instant::now() + Duration::from_millis(120),
                        Duration::from_millis(5),
                        &shared_run.latest,
                        shared_run.close_flag(),
                        &mut event_pump_opt,
                        |frame, ts, _| {
                            let _ = handle_frame(frame, ts, patch.as_mut())?;
                            Ok(())
                        },
                    )?;
                }
                let target = (if i % 2 == 0 { 0.35 } else { 0.45 }, 0.70);
                let (before_ver, _) = bench_cursor_snapshot(&shared_run.remote_cursor);
                let t_send = Instant::now();
                ctrl_tx.send_motion(target.0, target.1)?;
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
                        shared_run.close_flag(),
                        Duration::from_millis(1),
                    )? {
                        let _ = handle_frame(frame, ts, patch.as_mut())?;
                    }
                    let (ver, pos) = bench_cursor_snapshot(&shared_run.remote_cursor);
                    if ver > before_ver && cursor_at_target(pos, target) {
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
                    shared_run.close_flag(),
                    &mut event_pump_opt,
                    |frame, ts, _| {
                        let _ = handle_frame(frame, ts, patch.as_mut())?;
                        Ok(())
                    },
                )?;
            }

            // Phase B: Motion-to-Photon via center Green/Magenta patch detection.
            let mut mtp_samples = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_in_to_cap = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_cap_to_enc = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_enc_to_send = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_net = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_dec = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_prs = Vec::with_capacity(opts_run.mtp_probes);
            let mut mtp_timeouts = 0usize;
            let mut observations = MtpObservations::default();
            let mut mtp_skipped_reason = None;
            for _ in 0..opts_run.mtp_probes {
                while let Some((frame, ts, _)) =
                    pop_bench_frame(&shared_run.latest, shared_run.close_flag(), Duration::ZERO)?
                {
                    let _ = handle_frame(frame, ts, patch.as_mut())?;
                }
                if patch == Some(PatchColor::Other) {
                    ctrl_tx.send_motion(0.35, 0.50)?;
                    let detect_deadline = Instant::now() + Duration::from_millis(1500);
                    while Instant::now() < detect_deadline
                        && patch == Some(PatchColor::Other)
                    {
                        drain_bench_frames_until(
                            Instant::now() + Duration::from_millis(15),
                            Duration::from_millis(10),
                            &shared_run.latest,
                            shared_run.close_flag(),
                            &mut event_pump_opt,
                            |frame, ts, _| {
                                let _ = handle_frame(frame, ts, patch.as_mut())?;
                                Ok(())
                            },
                        )?;
                    }
                }
                let Some((target_x, expected)) = patch.and_then(PatchColor::next_stimulus) else {
                    mtp_skipped_reason =
                        Some("Windows stimulus patch not detected at screen center".to_string());
                    break;
                };
                let Some((off_us, rtt_us)) = counters.probe_clock() else {
                    mtp_skipped_reason = Some("No clock sample for the capture boundary".into());
                    break;
                };
                let t_send = Instant::now();
                let t_send_us = unix_now_us();
                let boundary = CaptureBoundary::new(t_send_us, off_us, rtt_us);
                ctrl_tx.send_motion(target_x, 0.50)?;
                let mtp_deadline = t_send + Duration::from_millis(600);
                let mut response = PatchResponse::default();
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
                        shared_run.close_flag(),
                        Duration::from_millis(1),
                    )? {
                        let ts_done = handle_frame(frame, ts, patch.as_mut())?;
                        if response.observe(&boundary, ts_done.capture_us, patch == Some(expected)) {
                            mtp_samples.push(t_send.elapsed().as_secs_f64() * 1000.0);
                            let cap_in_client = (ts_done.capture_us as i128) - (off_us as i128);
                            let send_in_client = (ts_done.send_us as i128) - (off_us as i128);
                            mtp_in_to_cap.push(
                                ((cap_in_client - (t_send_us as i128)) as f64 / 1000.0)
                                    .clamp(-50.0, 500.0),
                            );
                            mtp_cap_to_enc.push(
                                ts_done.encode_done_us.saturating_sub(ts_done.capture_us) as f64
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
                            break;
                        }
                    }
                }
                if matches!(response, PatchResponse::Waiting | PatchResponse::Uncertain) {
                    mtp_timeouts += 1;
                }
                drain_bench_frames_until(
                    t_send + Duration::from_millis(120),
                    Duration::from_millis(2),
                    &shared_run.latest,
                    shared_run.close_flag(),
                    &mut event_pump_opt,
                    |frame, ts, _| {
                        let presented = handle_frame(frame, ts, patch.as_mut())?;
                        response.observe(&boundary, presented.capture_us, patch == Some(expected));
                        Ok(())
                    },
                )?;
                response.record(&mut observations);
            }

            // Phase C: Sustained 60 Hz animation smoothness.
            ctrl_tx.send_motion(0.50, 0.20)?;
            drain_bench_frames_until(
                Instant::now() + Duration::from_millis(600),
                Duration::from_millis(4),
                &shared_run.latest,
                shared_run.close_flag(),
                &mut event_pump_opt,
                |frame, ts, _| {
                    let _ = handle_frame(frame, ts, None)?;
                    Ok(())
                },
            )?;

            let c0 = counters.snapshot();
            let q0 = conn_handle.stats();
            let phase_c_start = Instant::now();
            let phase_c_end = phase_c_start + Duration::from_secs(opts_run.duration_secs.max(1));
            let res_monitor = ProcessResourceMonitor::start();
            let mut stats = LatencyStats::new(4096);
            let mut dt_ms = Vec::with_capacity((opts_run.duration_secs as usize) * 65);
            let mut last_present_at: Option<Instant> = None;

            drain_bench_frames_until(
                phase_c_end,
                Duration::from_millis(2),
                &shared_run.latest,
                shared_run.close_flag(),
                &mut event_pump_opt,
                |frame, ts, decode_start_us| {
                    let ts_done = handle_frame(frame, ts, None)?;
                    let now_inst = Instant::now();
                    if let Some(prev) = last_present_at.replace(now_inst) {
                        dt_ms.push(now_inst.duration_since(prev).as_secs_f64() * 1000.0);
                    }
                    let offset = shared_run.clock_offset_us.load(Ordering::Acquire);
                    stats.push_timestamps_with_decode_start(ts_done, offset, decode_start_us);
                    recorder.record_presented(ts_done, offset, decode_start_us);
                    recorder.maybe_emit_interval();
                    if shared_run.is_closed() {
                        return Ok(());
                    }
                    Ok(())
                },
            )?;

            let phase_c_elapsed = phase_c_start.elapsed().as_secs_f64();
            let c1 = counters.snapshot();
            let q1 = conn_handle.stats();
            let viewer_resources = res_monitor.finish();
            let video_bitrate_kbps =
                (c1.video_bytes.saturating_sub(c0.video_bytes) as f64) * 8.0 / 1000.0
                    / phase_c_elapsed.max(1e-6);
            let stage_report = stats.report();

            let sent_delta = q1.sent_packets.saturating_sub(q0.sent_packets);
            let lost_delta = q1.lost_packets.saturating_sub(q0.lost_packets);
            let quic_loss_pct = if sent_delta > 0 {
                lost_delta as f64 * 100.0 / sent_delta as f64
            } else {
                0.0
            };
            let clock = counters.probe_clock();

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
                mtp_observations: (opts_run.mtp_probes > 0).then_some(observations),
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
                video_bitrate_kbps,
                quic_rtt_ms: q1.rtt_us as f64 / 1000.0,
                quic_min_rtt_ms: q1.min_rtt_us as f64 / 1000.0,
                quic_loss_pct,
                quic_congestion_events: q1.congestion_events.saturating_sub(q0.congestion_events),
                ping_min_rtt_ms: clock.map(|(_, rtt)| rtt as f64 / 1000.0),
                clock_offset_us: clock.map_or(0, |(offset, _)| offset),
                viewer_resources,
            })
        })();

        recorder.emit_session_end();
        res
    })
    .await
    .context("join bench-remote task")?;

    shared.mark_closed();
    workers.abort_and_close(b"bench-remote complete").await;
    report
}

fn print_bench_remote_report(r: &BenchRemoteReport) {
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
    if let Some(obs) = &r.mtp_observations {
        println!(
            "        | MTP follow-up frames: unchanged={} changed={} unobserved={} uncertain timeouts={}",
            obs.unchanged, obs.changed, obs.no_followup, obs.uncertain_timeouts
        );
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
    let fmt_opt = |opt: Option<f64>, unit: &str| -> String {
        opt.map(|v| format!("{v:.1}{unit}"))
            .unwrap_or_else(|| "n/a".to_string())
    };
    let vr = &r.viewer_resources;
    println!(
        "        | Resources & Bitrate                 : bitrate={:.2}Mbps  cpu={}/{}  rss={}  gpu={}  dec={}  vram={}",
        r.video_bitrate_kbps / 1000.0,
        fmt_opt(vr.cpu_avg_pct, "%"),
        fmt_opt(vr.cpu_peak_pct, "%"),
        fmt_opt(vr.rss_peak_mib, "MiB"),
        fmt_opt(vr.gpu_util_avg_pct, "%"),
        fmt_opt(vr.gpu_dec_avg_pct, "%"),
        fmt_opt(vr.vram_peak_mib, "MiB"),
    );
    println!("--------------------------------------------------------------------------------------\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_needs_a_color_transition_or_both_target_coordinates() {
        use PatchColor::*;
        assert_eq!(Green.next_stimulus(), Some((0.65, Magenta)));
        assert_eq!(Magenta.next_stimulus(), Some((0.35, Green)));
        assert_eq!(Other.next_stimulus(), None);

        let target = (0.35, 0.70);
        assert!(cursor_at_target(Some((0.351, 0.699)), target));
        assert!(!cursor_at_target(Some((0.35, 0.02)), target));
        assert!(!cursor_at_target(Some((0.45, 0.70)), target));
        assert!(!cursor_at_target(None, target));
    }

    #[test]
    fn patch_match_requires_a_new_capture_outside_clock_uncertainty() {
        use CaptureTiming::*;
        for offset in [-279_320, 0, 279_320] {
            let boundary = CaptureBoundary::new(1_000_000, offset, 3_001);
            let host_send = (1_000_000 + offset) as u64;
            assert_eq!(boundary.classify(host_send - 9_935), BeforeRequest);
            assert_eq!(boundary.classify(0), Uncertain);
            assert_eq!(boundary.classify(host_send - 1_501), Uncertain);
            assert_eq!(boundary.classify(host_send + 1_501), Uncertain);
            assert_eq!(boundary.classify(host_send + 23_960), AfterRequest);
        }
    }

    #[test]
    fn patch_response_distinguishes_missing_followup_and_late_color_change() {
        let boundary = CaptureBoundary::new(10_000, 0, 2_000);
        let mut totals = MtpObservations::default();
        let mut response = PatchResponse::default();
        assert!(!response.observe(&boundary, 9_999, true));
        response.record(&mut totals);
        for later in [false, true] {
            let mut response = PatchResponse::default();
            assert!(!response.observe(&boundary, 65, true));
            assert!(response.observe(&boundary, 33_960, true));
            assert!(!response.observe(&boundary, 33_960, false));
            if later {
                assert!(!response.observe(&boundary, 50_000, true));
                response.observe(&boundary, 50_000, false);
                response.observe(&boundary, 40_000, false);
                assert_eq!(response, PatchResponse::Unchanged { capture_us: 50_000 });
                response.observe(&boundary, 1_870_075, false);
                response.observe(&boundary, 1_890_000, true);
            }
            response.record(&mut totals);
        }
        assert_eq!(totals.uncertain_timeouts, 1);
        assert_eq!(totals.no_followup, 1);
        assert_eq!(totals.changed, 1);
        assert_eq!(totals.unchanged, 0);
    }

    #[test]
    fn unreadable_pixels_are_not_a_real_color() {
        let mut frame = RawFrame {
            seq: 1, width: 32, height: 32, stride: 128,
            format: PixelFormat::Bgra, data: vec![64; 32 * 128],
            dirty_rects: Vec::new(), capture_us: 0,
        };
        assert_eq!(classify_center_patch(&frame).unwrap(), PatchColor::Other);
        frame.data.clear();
        assert!(classify_center_patch(&frame).is_err());
        frame.data.resize(32 * 128, 0);
        frame.stride = 0;
        assert!(classify_center_patch(&frame).is_err());
    }

    #[test]
    fn classify_center_patch_detects_bgra_and_i420_colors() {
        let mk_bgra = |b: u8, g: u8, r: u8| -> RawFrame {
            let mut data = vec![0u8; 128 * 128 * 4];
            for px in data.as_chunks_mut::<4>().0 {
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
        assert_eq!(classify_center_patch(&mk_bgra(0, 255, 0)).unwrap(), PatchColor::Green);
        assert_eq!(
            classify_center_patch(&mk_bgra(255, 0, 255)).unwrap(),
            PatchColor::Magenta
        );
        assert_eq!(
            classify_center_patch(&mk_bgra(64, 64, 64)).unwrap(),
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
            classify_center_patch(&mk_i420(180, 40, 40)).unwrap(),
            PatchColor::Green
        );
        assert_eq!(
            classify_center_patch(&mk_i420(110, 200, 200)).unwrap(),
            PatchColor::Magenta
        );
        assert_eq!(
            classify_center_patch(&mk_i420(128, 128, 128)).unwrap(),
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
                assert_eq!(classify_center_patch(&f_i420).unwrap(), expected);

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
                assert_eq!(classify_center_patch(&f_nv12).unwrap(), expected);

                #[cfg(any(target_os = "linux", target_os = "windows"))]
                {
                    let (r, g, b) = crate::cuda_gl::yuv_pixel_to_rgb(y_val, u_val, v_val, false);
                    assert_eq!(classify_rgb_patch(r as u64, g as u64, b as u64), expected);
                }
            }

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
            assert!(classify_center_patch(&bad_nv12).is_err());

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
}
