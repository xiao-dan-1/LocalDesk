use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{
    evaluate_bgra_quality, ClipboardBackend, CursorBitmap, CursorUpdate, FineTextCapturer,
    InputInjector, LatencyStats, QualityMetrics, RawFrame, ScreenCapturer, SyntheticCapturer,
    VideoDecoder, VideoEncoder,
};
use localdesk_media::{
    raw_frame_to_bgra, EncoderConfig, EncoderPreference, FfmpegH264Decoder, FfmpegH264Encoder,
};
use localdesk_proto::keymap::HID_KEY_LEFT_CTRL;
use localdesk_proto::{
    cursor_shape_hash, unix_now_us, ChromaFormat, ControlMsg, InputEvent, InputStateTracker,
    MouseButton, PixelFormat, VideoCodec, MAX_CLIPBOARD_TEXT_BYTES,
};

fn decoder_for_welcome(welcome: &ControlMsg) -> Result<FfmpegH264Decoder> {
    let codec = match welcome {
        ControlMsg::Welcome { codec, .. } => *codec,
        _ => VideoCodec::H264,
    };
    FfmpegH264Decoder::new_for_codec(codec)
}

fn welcome_encoder_name(welcome: &ControlMsg) -> String {
    match welcome {
        ControlMsg::Welcome { encoder_name, .. } if !encoder_name.is_empty() => encoder_name.clone(),
        _ => "unknown".to_string(),
    }
}
use localdesk_transport::QuicClient;

use crate::host::{prepare_host_with_capturer, serve_sessions, serve_single_session};
use crate::observability::{is_hardware_decoder, is_hardware_encoder};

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
}

struct MemoryClipboard {
    state: Arc<Mutex<MemoryClipboardState>>,
}

impl MemoryClipboard {
    fn new() -> (Self, Arc<Mutex<MemoryClipboardState>>) {
        let state = Arc::new(Mutex::new(MemoryClipboardState {
            remote_applied: Vec::new(),
            pending_local: VecDeque::new(),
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
}

struct CheckRow {
    suite: &'static str,
    metric: &'static str,
    measured: String,
    threshold: &'static str,
    passed: bool,
}

struct RecordingCapturer {
    inner: FineTextCapturer,
    recorded: Arc<Mutex<HashMap<u64, Vec<u8>>>>,
    pending_cursors: Arc<Mutex<VecDeque<CursorUpdate>>>,
}

impl RecordingCapturer {
    fn new(width: u32, height: u32) -> (Self, Arc<Mutex<HashMap<u64, Vec<u8>>>>, Arc<AtomicBool>) {
        let inner = FineTextCapturer::new(width, height);
        let static_flag = inner.static_flag();
        let recorded = Arc::new(Mutex::new(HashMap::new()));
        let pending_cursors = Arc::new(Mutex::new(VecDeque::new()));
        (
            Self {
                inner,
                recorded: Arc::clone(&recorded),
                pending_cursors,
            },
            recorded,
            static_flag,
        )
    }

    fn cursor_queue(&self) -> Arc<Mutex<VecDeque<CursorUpdate>>> {
        Arc::clone(&self.pending_cursors)
    }
}

impl ScreenCapturer for RecordingCapturer {
    fn resolution(&self) -> (u32, u32) {
        self.inner.resolution()
    }

    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        self.pending_cursors.lock().ok().and_then(|mut q| q.pop_front())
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
    if cfg!(debug_assertions) {
        eprintln!(
            "WARNING: localdesk verify is running in debug mode; run with --release for accurate latency numbers."
        );
    }

    let mut rows = Vec::new();

    // Suite 1: Objective text & chroma quality (4:2:0 vs 4:4:4)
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

    // Suite 2: 1080p60/1440p60 steady-state latency, jitter, & FPS (180 frames / ~3s)
    let mut codec_notes = Vec::new();
    for (label, chroma_tag, chroma) in [
        ("2. Latency (4:2:0)", "4:2:0", ChromaFormat::Yuv420),
        ("2. Latency (4:4:4)", "4:4:4", ChromaFormat::Yuv444),
    ] {
        let (rep, enc_name, dec_name) = measure_latency_60fps(encoder, chroma, width, height)
            .await
            .with_context(|| format!("{label} benchmark"))?;
        let enc_hw = is_hardware_encoder(&enc_name);
        let dec_hw = is_hardware_decoder(dec_name);
        let hw_ok = enc_hw && dec_hw;
        if !hw_ok {
            tracing::warn!(
                chroma = chroma_tag,
                encoder = %enc_name,
                decoder = dec_name,
                "verify Suite 2 detected software codec fallback"
            );
        }
        let hw_tag = if hw_ok { "[HW]" } else { "[WARN: SW fallback]" };
        codec_notes.push(format!(
            "{chroma_tag} [{enc_name} -> {dec_name}] {hw_tag}: dec P50/P95={:.2}/{:.2}ms, enc P50/P95={:.2}/{:.2}ms, jitter P95={:.2}ms",
            rep.decode.p50_ms,
            rep.decode.p95_ms,
            rep.encode.p50_ms,
            rep.encode.p95_ms,
            rep.jitter.p95_ms,
        ));
        if require_hw {
            rows.push(CheckRow {
                suite: label,
                metric: "Codec HW Accel",
                measured: format!("{enc_name} -> {dec_name}"),
                threshold: "HW enc & dec",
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

    // Suite 3: Simulated packet loss + PLI keyframe recovery (4:2:0 and 4:4:4)
    for (suite_label, chroma) in [
        ("3. Loss & PLI (4:2:0)", ChromaFormat::Yuv420),
        ("3. Loss & PLI (4:4:4)", ChromaFormat::Yuv444),
    ] {
        let (pli_ms, recovered_ssim) = measure_pli_recovery(encoder, chroma, width, height)
            .await
            .with_context(|| format!("{suite_label} recovery"))?;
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

    // Suite 4: Static idle zero-encode check + out-of-band cursor-only delivery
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

    // Suite 5: Input ordering/delivery, Control RTT, & hard-disconnect anti-stuck-key
    let mut input_rows = measure_input_and_safety(encoder, width, height)
        .await
        .context("Suite 5 (input & safety)")?;
    rows.append(&mut input_rows);

    // Suite 6: Persistent multi-session lifecycle, bad-token resilience, Takeover, & static TTFF
    let mut lifecycle_rows = measure_session_lifecycle(encoder, width, height)
        .await
        .context("Suite 6 (session lifecycle)")?;
    rows.append(&mut lifecycle_rows);

    // Suite 7: Mid-session dynamic resolution change (< 500ms, IDR, SSIM, zero stuck keys, Welcome sync)
    let mut dynamic_res_rows = measure_dynamic_resolution(encoder, width, height)
        .await
        .context("Suite 7 (dynamic resolution)")?;
    rows.append(&mut dynamic_res_rows);

    // Suite 8: PLI burst throttling & in-place dynamic bitrate reconfiguration
    let mut abr_rows = measure_congestion_and_abr(encoder, width, height)
        .await
        .context("Suite 8 (congestion & ABR)")?;
    rows.append(&mut abr_rows);

    print_summary_table(width, height, &rows, &codec_notes);

    let failed = rows.iter().filter(|r| !r.passed).count();
    if failed > 0 {
        bail!("localdesk verify failed: {failed} check(s) did not meet thresholds");
    }
    Ok(())
}

async fn measure_text_quality(
    encoder: EncoderPreference,
    chroma: ChromaFormat,
    width: u32,
    height: u32,
) -> Result<QualityMetrics> {
    let (capturer, recorded, _static_flag) = RecordingCapturer::new(width, height);
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        chroma,
        12000,
        60,
        true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_string();
    let token = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_single_session(prepared, stop_host).await });

    let (client, welcome) = QuicClient::connect(addr, &fp, &token, "verify-quality").await?;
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

    stop.store(true, Ordering::Release);
    client.close("verify done");
    let _ = host_task.await;

    target_metrics.ok_or_else(|| anyhow!("never decoded target frame seq 4"))
}

async fn measure_latency_60fps(
    encoder: EncoderPreference,
    chroma: ChromaFormat,
    width: u32,
    height: u32,
) -> Result<(localdesk_core::LatencyReport, String, &'static str)> {
    let capturer = Box::new(SyntheticCapturer::new(width, height));
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        capturer,
        encoder,
        chroma,
        12000,
        60,
        true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_string();
    let token = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_single_session(prepared, stop_host).await });

    let (client, welcome) = QuicClient::connect(addr, &fp, &token, "verify-latency").await?;
    let enc_name = welcome_encoder_name(&welcome);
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
    let mut stats = LatencyStats::new(SAMPLE_FRAMES);

    for idx in 0..TOTAL_FRAMES {
        let pkt = pkt_rx
            .recv()
            .await
            .ok_or_else(|| anyhow!("video channel closed at frame {idx}/{TOTAL_FRAMES} in Suite 2"))?;
        let (raw, mut ts) = decoder.decode_with_timestamps(&pkt)?;
        ts.present_us = unix_now_us();
        decoder.recycle_buffer(raw.data);
        if idx >= WARMUP_FRAMES {
            stats.push_timestamps(ts);
        }
    }

    let dec_name = decoder.name();
    stop.store(true, Ordering::Release);
    client.close("verify done");
    let _ = recv_task.await;
    let _ = host_task.await;

    let report = stats
        .report()
        .ok_or_else(|| anyhow!("no latency samples recorded"))?;
    Ok((report, enc_name, dec_name))
}

async fn measure_pli_recovery(
    encoder: EncoderPreference,
    chroma: ChromaFormat,
    width: u32,
    height: u32,
) -> Result<(f64, f64)> {
    let (capturer, recorded, _static_flag) = RecordingCapturer::new(width, height);
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        chroma,
        12000,
        60,
        true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_string();
    let token = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_single_session(prepared, stop_host).await });

    let (mut client, welcome) = QuicClient::connect(addr, &fp, &token, "verify-pli").await?;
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
                .send_control(&ControlMsg::RequestKeyframe {
                    reason: "simulated packet loss".to_string(),
                })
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

    stop.store(true, Ordering::Release);
    client.close("verify done");
    let _ = host_task.await;

    recovery_result.ok_or_else(|| anyhow!("did not receive recovery keyframe after PLI"))
}

async fn measure_static_idle_frames(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<(usize, usize, usize, bool)> {
    let (capturer, _recorded, static_flag) = RecordingCapturer::new(width, height);
    let cursor_q = capturer.cursor_queue();
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(capturer),
        encoder,
        ChromaFormat::Yuv420,
        12000,
        60,
        true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_string();
    let token = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_single_session(prepared, stop_host).await });

    let (mut client, _) = QuicClient::connect(addr, &fp, &token, "verify-idle").await?;

    // Receive 3 active frames first, then switch capturer into static/idle mode.
    for _ in 0..3 {
        let _ = tokio::time::timeout(Duration::from_secs(5), client.video.recv_video_frame())
            .await
            .context("timed out waiting for initial frames in Suite 4")??;
    }
    static_flag.store(true, Ordering::Release);

    // Allow any 1 already-in-flight frame to drain over the first 200ms, then push
    // out-of-band cursor shape + 20 cursor moves across a 500ms strict video-idle window.
    let drain_deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < drain_deadline {
        match tokio::time::timeout(Duration::from_millis(20), client.video.recv_video_frame()).await {
            Ok(Ok(_)) => {}
            _ => break,
        }
    }

    let rgba = vec![0xffu8; 4 * 4 * 4];
    let expected_hash = cursor_shape_hash(4, 4, 1, 1, &rgba);
    if let Ok(mut q) = cursor_q.lock() {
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
    }

    let mut idle_count = 0usize;
    let mut cursor_shapes = 0usize;
    let mut cursor_pos = 0usize;
    let mut cursor_hash_ok = false;
    let idle_deadline = Instant::now() + Duration::from_millis(550);
    loop {
        let now = Instant::now();
        if now >= idle_deadline {
            break;
        }
        let rem = idle_deadline - now;
        tokio::select! {
            _ = tokio::time::sleep(rem) => break,
            v = client.video.recv_video_frame() => {
                if v.is_ok() {
                    idle_count += 1;
                }
            }
            c = client.control_rx.recv_control() => {
                if let Ok(msg) = c {
                    match msg {
                        ControlMsg::CursorShape { shape_hash, .. } => {
                            cursor_shapes += 1;
                            if shape_hash == expected_hash {
                                cursor_hash_ok = true;
                            }
                        }
                        ControlMsg::CursorPos { .. } => {
                            cursor_pos += 1;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    stop.store(true, Ordering::Release);
    client.close("verify done");
    let _ = host_task.await;

    Ok((idle_count, cursor_shapes, cursor_pos, cursor_hash_ok))
}

async fn measure_input_and_safety(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<Vec<CheckRow>> {
    // Phase A: 200 mouse moves interleaved with 50 discrete key/click/wheel events + 20 Ping/Pong RTTs.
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
    let addr_a = prepared_a.local_addr()?;
    let fp_a = prepared_a.fingerprint().to_string();
    let token_a = prepared_a.pairing_token().to_string();

    let stop_a = Arc::new(AtomicBool::new(false));
    let stop_host_a = Arc::clone(&stop_a);
    let host_task_a = tokio::spawn(async move { serve_single_session(prepared_a, stop_host_a).await });

    let (mut client_a, _) = QuicClient::connect(addr_a, &fp_a, &token_a, "verify-input-a").await?;

    let mut expected_discrete = Vec::with_capacity(50);
    for i in 0..20u32 {
        let sc = 0x04 + (i % 26);
        expected_discrete.push(InputEvent::Key {
            scancode: sc,
            pressed: true,
        });
        expected_discrete.push(InputEvent::Key {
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
        expected_discrete.push(InputEvent::MouseButton {
            button: btn,
            pressed: true,
        });
        expected_discrete.push(InputEvent::MouseButton {
            button: btn,
            pressed: false,
        });
    }
    expected_discrete.push(InputEvent::MouseWheel { dx: 0, dy: 1 });
    expected_discrete.push(InputEvent::MouseWheel { dx: -1, dy: -2 });
    assert_eq!(expected_discrete.len(), 50);

    for i in 0..200usize {
        let t = (i as f32) / 199.0;
        client_a
            .control_tx
            .send_control(&ControlMsg::Input(InputEvent::MouseMoveAbs {
                x: t,
                y: 1.0 - t,
            }))
            .await?;
        if i % 4 == 0 {
            let idx = i / 4;
            client_a
                .control_tx
                .send_control(&ControlMsg::Input(expected_discrete[idx].clone()))
                .await?;
        }
    }

    let mut rtts_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        client_a
            .control_tx
            .send_control(&ControlMsg::Ping {
                client_us: unix_now_us(),
            })
            .await?;
        loop {
            let msg = tokio::time::timeout(
                Duration::from_secs(2),
                client_a.control_rx.recv_control(),
            )
            .await
            .context("timed out waiting for Pong in Suite 5")??;
            if matches!(msg, ControlMsg::Pong { .. }) {
                rtts_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                break;
            }
        }
    }

    let (matched_discrete, received_moves) = {
        let guard = state_a
            .lock()
            .map_err(|_| anyhow!("Suite 5 state_a mutex poisoned"))?;
        let discrete: Vec<InputEvent> = guard
            .events
            .iter()
            .filter(|ev| !matches!(ev, InputEvent::MouseMoveAbs { .. }))
            .cloned()
            .collect();
        let moves = guard
            .events
            .iter()
            .filter(|ev| matches!(ev, InputEvent::MouseMoveAbs { .. }))
            .count();
        let matched = expected_discrete
            .iter()
            .zip(discrete.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let exact_match = discrete == expected_discrete;
        let count = if exact_match { 50 } else { matched };
        (count, moves)
    };

    stop_a.store(true, Ordering::Release);
    client_a.close("verify input phase A done");
    let _ = host_task_a.await;

    rtts_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_idx = (((rtts_ms.len().saturating_sub(1)) as f64) * 0.95).round() as usize;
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
    let addr_b = prepared_b.local_addr()?;
    let fp_b = prepared_b.fingerprint().to_string();
    let token_b = prepared_b.pairing_token().to_string();

    let stop_b = Arc::new(AtomicBool::new(false));
    let stop_host_b = Arc::clone(&stop_b);
    let host_task_b = tokio::spawn(async move { serve_single_session(prepared_b, stop_host_b).await });

    let (mut client_b, _) = QuicClient::connect(addr_b, &fp_b, &token_b, "verify-input-b").await?;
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
    client_b
        .control_tx
        .send_control(&ControlMsg::Ping {
            client_us: unix_now_us(),
        })
        .await?;
    loop {
        let msg = tokio::time::timeout(
            Duration::from_secs(2),
            client_b.control_rx.recv_control(),
        )
        .await
        .context("timed out waiting for Pong barrier in Suite 5 Phase B")??;
        if matches!(msg, ControlMsg::Pong { .. }) {
            break;
        }
    }

    let held_before = state_b
        .lock()
        .map_err(|_| anyhow!("Suite 5 state_b mutex poisoned"))?
        .tracker
        .active_count();

    // Simulate hard disconnect without sending ReleaseAll or key-up events.
    client_b.close("simulated viewer crash");
    tokio::time::timeout(Duration::from_secs(5), host_task_b)
        .await
        .context("host session did not exit after client disconnect in Suite 5 Phase B")?
        .context("host task join error in Suite 5 Phase B")??;

    let (residual_held, release_calls) = {
        let guard = state_b
            .lock()
            .map_err(|_| anyhow!("Suite 5 state_b mutex poisoned"))?;
        (guard.tracker.active_count(), guard.release_all_calls)
    };

    Ok(vec![
        CheckRow {
            suite: "5. Input & Safety",
            metric: "Key/Click Order & Drop",
            measured: format!("{matched_discrete}/50 (+{received_moves} moves)"),
            threshold: "== 50/50",
            passed: matched_discrete == 50 && received_moves == 200,
        },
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
    ])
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

    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_string();
    let token = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    let mut bad_rejected = 0usize;
    if QuicClient::connect(addr, &fp, "000000", "verify-bad-idle")
        .await
        .is_err()
    {
        bad_rejected += 1;
    }

    let mut reconnect_ok = 0usize;
    for cycle in 0..5usize {
        let (client, welcome) =
            QuicClient::connect(addr, &fp, &token, &format!("verify-reconn-{cycle}")).await?;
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
                if QuicClient::connect(addr, &fp, "999999", "verify-bad-active")
                    .await
                    .is_err()
                {
                    bad_rejected += 1;
                }
            }
        }
        if decoded == 2 {
            reconnect_ok += 1;
        }
        client.close("verify lifecycle cycle done");
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    // Takeover while LCtrl + A + MouseLeft are held on Viewer A.
    let (mut client_a, _) = QuicClient::connect(addr, &fp, &token, "verify-takeover-a").await?;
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
    client_a
        .control_tx
        .send_control(&ControlMsg::Ping {
            client_us: unix_now_us(),
        })
        .await?;
    loop {
        let msg =
            tokio::time::timeout(Duration::from_secs(2), client_a.control_rx.recv_control())
                .await
                .context("Suite 6 Viewer A Pong barrier timeout")??;
        if matches!(msg, ControlMsg::Pong { .. }) {
            break;
        }
    }
    let held_before = rec_state
        .lock()
        .map_err(|_| anyhow!("Suite 6 rec_state mutex poisoned"))?
        .tracker
        .active_count();

    let (client_b, welcome_b) = QuicClient::connect(addr, &fp, &token, "verify-takeover-b").await?;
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
    let (mut client_c, welcome_c) = QuicClient::connect(addr, &fp, &token, "verify-static-c").await?;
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

    stop.store(true, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(5), host_task)
        .await
        .context("Suite 6 persistent host did not shut down cleanly")?
        .context("Suite 6 host task join error")??;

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

struct DynamicResolutionCapturer {
    primary: FineTextCapturer,
    alternate: FineTextCapturer,
    use_alt: Arc<AtomicBool>,
    recorded: Arc<Mutex<HashMap<u64, (u32, u32, Vec<u8>)>>>,
    seq: u64,
}

impl DynamicResolutionCapturer {
    #[allow(clippy::type_complexity)]
    fn new(
        width: u32,
        height: u32,
        alt_width: u32,
        alt_height: u32,
    ) -> (
        Self,
        Arc<AtomicBool>,
        Arc<Mutex<HashMap<u64, (u32, u32, Vec<u8>)>>>,
    ) {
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
) -> Result<Vec<CheckRow>> {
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
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_string();
    let token = prepared.pairing_token().to_string();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    let (mut client, welcome) = QuicClient::connect(addr, &fp, &token, "verify-dynres-1").await?;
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

    // Switch to alternate resolution.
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

    // Switch back to original resolution within the same active session.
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

    let (client2, welcome2) = QuicClient::connect(addr, &fp, &token, "verify-dynres-2").await?;
    let welcome_sync = matches!(
        welcome2,
        ControlMsg::Welcome { width: w2, height: h2, .. } if w2 == alt_w && h2 == alt_h
    );
    client2.close("verify suite 7 done");

    stop.store(true, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(5), host_task)
        .await
        .context("Suite 7 persistent host did not shut down cleanly")?
        .context("Suite 7 host task join error")??;

    let max_ms = down_ms.max(up_ms);
    let idr_ok = down_idr && up_idr;
    let min_ssim = down_ssim.min(up_ssim);

    Ok(vec![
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
    ])
}

async fn measure_congestion_and_abr(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<Vec<CheckRow>> {
    // 1. PLI Storm Throttling over a live serve_sessions host.
    let prepared = prepare_host_with_capturer(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Box::new(SyntheticCapturer::new(width, height)),
        encoder,
        ChromaFormat::Yuv444,
        12_000,
        60,
        true,
    )?;
    let addr = prepared.local_addr()?;
    let fp = prepared.fingerprint().to_string();
    let tok = prepared.pairing_token().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_host = Arc::clone(&stop);
    let host_task = tokio::spawn(async move { serve_sessions(prepared, stop_host).await });

    let (mut client, _) = QuicClient::connect(addr, &fp, &tok, "verify-pli-throttle").await?;
    // Drain the initial session IDR before issuing the burst.
    let init_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < init_deadline {
        let pkt = tokio::time::timeout(Duration::from_secs(1), client.video.recv_video_frame())
            .await
            .context("Suite 8 initial IDR timeout")??;
        if pkt.header.is_keyframe {
            break;
        }
    }

    for i in 0..8usize {
        client
            .control_tx
            .send_control(&ControlMsg::RequestKeyframe {
                reason: "decode error".to_string(),
            })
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
                if pkt.header.is_keyframe {
                    burst_idrs += 1;
                }
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }

    client.close("verify suite 8 done");
    stop.store(true, Ordering::Release);
    let _ = tokio::time::timeout(Duration::from_secs(5), host_task).await;

    // 2. In-place dynamic bitrate reconfiguration + post-recovery SSIM check.
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        width,
        height,
        fps: 60,
        bitrate_kbps: 12_000,
        preference: encoder,
        chroma: ChromaFormat::Yuv444,
    })?;
    let mut dec = FfmpegH264Decoder::new_for_codec(enc.codec())?;
    let stride = width * 4;
    let make_textured = |seq: u64| {
        let mut data = vec![0u8; (stride * height) as usize];
        for y in 0..height as usize {
            let sy = y.wrapping_add((seq as usize) * 7);
            let by = sy >> 4;
            for x in 0..width as usize {
                let idx = y * (stride as usize) + x * 4;
                let sx = x.wrapping_add((seq as usize) * 11);
                let bx = sx >> 4;
                let tile = ((bx.wrapping_mul(37) ^ by.wrapping_mul(73))
                    .wrapping_add((seq as usize) * 3))
                    & 0xff;
                let r = (tile.wrapping_add((sx & 15) * 6)) as u8;
                let g = ((tile ^ 0x5a).wrapping_add((sy & 15) * 6)) as u8;
                let b = (((bx.wrapping_add(by)) * 29).wrapping_add((sx ^ sy) & 31)) as u8;
                data[idx] = b;
                data[idx + 1] = g;
                data[idx + 2] = r;
                data[idx + 3] = 255;
            }
        }
        RawFrame {
            seq,
            width,
            height,
            stride,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: Vec::new(),
            capture_us: unix_now_us(),
        }
    };

    let mut high_bytes = 0usize;
    for seq in 0..25u64 {
        let pkt = enc.encode(&make_textured(seq), false)?;
        if seq > 0 {
            high_bytes += pkt.payload.len();
        }
        let d = dec.decode(&pkt)?;
        dec.recycle_buffer(d.data);
    }
    let high_avg = (high_bytes / 24).max(1);

    enc.set_bitrate_kbps(1_500);
    let mut low_bytes = 0usize;
    for i in 0..35u64 {
        let pkt = enc.encode(&make_textured(25 + i), false)?;
        if i >= 10 {
            low_bytes += pkt.payload.len();
        }
        let d = dec.decode(&pkt)?;
        dec.recycle_buffer(d.data);
    }
    let low_avg = low_bytes / 25;
    let reduction_pct = (1.0 - (low_avg as f64 / high_avg as f64)) * 100.0;

    enc.set_bitrate_kbps(12_000);
    let mut fine = FineTextCapturer::new(width, height);
    let mut rec_ssim = 0.0;
    for i in 0..6u64 {
        let raw = fine
            .next_frame()?
            .ok_or_else(|| anyhow!("FineTextCapturer returned None"))?;
        let pkt = enc.encode(&raw, i == 0)?;
        let decoded = dec.decode(&pkt)?;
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
            measured: format!("idrs={burst_idrs}/8 bursts ({burst_frames}f)"),
            threshold: "1..=3 IDRs",
            passed: (1..=3).contains(&burst_idrs) && burst_frames >= 4,
        },
        CheckRow {
            suite: "8. Congestion & ABR",
            metric: "Dynamic Bitrate Reconfig",
            measured: format!(
                "{high_avg}->{low_avg} B (-{reduction_pct:.1}%), rec_ssim={rec_ssim:.4}"
            ),
            threshold: ">=30% & >=0.96",
            passed: low_avg * 100 <= high_avg * 70 && rec_ssim >= 0.96,
        },
    ])
}

fn print_summary_table(width: u32, height: u32, rows: &[CheckRow], codec_notes: &[String]) {
    println!();
    println!("=== LocalDesk Automated Verification ({width}x{height} over 127.0.0.1 QUIC) ===");
    for note in codec_notes {
        println!("{note}");
    }
    println!(
        "{:<24} | {:<24} | {:<36} | {:<12} | {}",
        "Suite", "Metric", "Measured", "Threshold", "Status"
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
