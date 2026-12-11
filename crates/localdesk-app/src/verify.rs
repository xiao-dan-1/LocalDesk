use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::{
    evaluate_bgra_quality, FineTextCapturer, LatencyStats, QualityMetrics, RawFrame,
    ScreenCapturer, SyntheticCapturer, VideoDecoder,
};
use localdesk_media::{raw_frame_to_bgra, EncoderPreference, FfmpegH264Decoder};
use localdesk_proto::{unix_now_us, ChromaFormat, ControlMsg};
use localdesk_transport::QuicClient;

use crate::host::{prepare_host_with_capturer, serve_single_session};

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
}

impl RecordingCapturer {
    fn new(width: u32, height: u32) -> (Self, Arc<Mutex<HashMap<u64, Vec<u8>>>>, Arc<AtomicBool>) {
        let inner = FineTextCapturer::new(width, height);
        let static_flag = inner.static_flag();
        let recorded = Arc::new(Mutex::new(HashMap::new()));
        (
            Self {
                inner,
                recorded: Arc::clone(&recorded),
            },
            recorded,
            static_flag,
        )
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

pub async fn run_verify(encoder: EncoderPreference, width: u32, height: u32) -> Result<()> {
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

    // Suite 2: 1080p60 steady-state latency & FPS
    for (label, chroma) in [
        ("2. Latency (4:2:0)", ChromaFormat::Yuv420),
        ("2. Latency (4:4:4)", ChromaFormat::Yuv444),
    ] {
        let rep = measure_latency_60fps(encoder, chroma, width, height)
            .await
            .with_context(|| format!("{label} benchmark"))?;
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
    }

    // Suite 3: Simulated packet loss + PLI keyframe recovery
    let (pli_ms, recovered_ssim) = measure_pli_recovery(encoder, width, height)
        .await
        .context("Suite 3 (PLI recovery)")?;
    rows.push(CheckRow {
        suite: "3. Loss & PLI",
        metric: "Keyframe Recovery Time",
        measured: format!("{pli_ms:.2} ms"),
        threshold: "<= 200.00 ms",
        passed: pli_ms <= 200.0,
    });
    rows.push(CheckRow {
        suite: "3. Loss & PLI",
        metric: "Recovered Frame SSIM",
        measured: format!("{recovered_ssim:.4}"),
        threshold: ">= 0.9500",
        passed: recovered_ssim >= 0.95,
    });

    // Suite 4: Static idle zero-encode check
    let idle_frames = measure_static_idle_frames(encoder, width, height)
        .await
        .context("Suite 4 (static idle)")?;
    rows.push(CheckRow {
        suite: "4. Static Idle",
        metric: "Frames Sent While Idle",
        measured: format!("{idle_frames}"),
        threshold: "== 0",
        passed: idle_frames == 0,
    });

    print_summary_table(width, height, &rows);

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

    let (client, _) = QuicClient::connect(addr, &fp, &token, "verify-quality").await?;
    let mut decoder = FfmpegH264Decoder::new()?;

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
) -> Result<localdesk_core::LatencyReport> {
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

    let (client, _) = QuicClient::connect(addr, &fp, &token, "verify-latency").await?;
    let video_rx = client.video.clone();
    let (pkt_tx, mut pkt_rx) = tokio::sync::mpsc::channel(4);
    let recv_task = tokio::spawn(async move {
        for _ in 0..65 {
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

    let mut decoder = FfmpegH264Decoder::new()?;
    let mut stats = LatencyStats::new(60);

    for idx in 0..65 {
        let pkt = pkt_rx
            .recv()
            .await
            .ok_or_else(|| anyhow!("video channel closed at frame {idx}/65 in Suite 2"))?;
        let (_raw, mut ts) = decoder.decode_with_timestamps(&pkt)?;
        ts.present_us = unix_now_us();
        if idx >= 5 {
            stats.push_timestamps(ts);
        }
    }

    stop.store(true, Ordering::Release);
    client.close("verify done");
    let _ = recv_task.await;
    let _ = host_task.await;

    stats
        .report()
        .ok_or_else(|| anyhow!("no latency samples recorded"))
}

async fn measure_pli_recovery(
    encoder: EncoderPreference,
    width: u32,
    height: u32,
) -> Result<(f64, f64)> {
    let (capturer, recorded, _static_flag) = RecordingCapturer::new(width, height);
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

    let (mut client, _) = QuicClient::connect(addr, &fp, &token, "verify-pli").await?;
    let mut decoder = FfmpegH264Decoder::new()?;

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
) -> Result<usize> {
    let (capturer, _recorded, static_flag) = RecordingCapturer::new(width, height);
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

    let (client, _) = QuicClient::connect(addr, &fp, &token, "verify-idle").await?;

    // Receive 3 active frames first, then switch capturer into static/idle mode.
    for _ in 0..3 {
        let _ = tokio::time::timeout(Duration::from_secs(5), client.video.recv_video_frame())
            .await
            .context("timed out waiting for initial frames in Suite 4")??;
    }
    static_flag.store(true, Ordering::Release);

    // Allow any 1 already-in-flight frame to drain over the first 200ms, then
    // observe the next 400ms strict idle window.
    let drain_deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < drain_deadline {
        match tokio::time::timeout(Duration::from_millis(20), client.video.recv_video_frame()).await {
            Ok(Ok(_)) => {}
            _ => break,
        }
    }

    let mut idle_count = 0usize;
    let idle_deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < idle_deadline {
        if let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_millis(40), client.video.recv_video_frame()).await
        {
            idle_count += 1;
        }
    }

    stop.store(true, Ordering::Release);
    client.close("verify done");
    let _ = host_task.await;

    Ok(idle_count)
}

fn print_summary_table(width: u32, height: u32, rows: &[CheckRow]) {
    println!();
    println!("=== LocalDesk Automated Verification ({width}x{height} over 127.0.0.1 QUIC) ===");
    println!(
        "{:<24} | {:<23} | {:<32} | {:<12} | {}",
        "Suite", "Metric", "Measured", "Threshold", "Status"
    );
    println!("{}", "-".repeat(108));
    for r in rows {
        println!(
            "{:<24} | {:<23} | {:<32} | {:<12} | {}",
            r.suite,
            r.metric,
            r.measured,
            r.threshold,
            if r.passed { "PASS" } else { "FAIL" }
        );
    }
    println!("{}", "-".repeat(108));
    let total = rows.len();
    let passed = rows.iter().filter(|r| r.passed).count();
    println!("SUMMARY: {passed}/{total} checks PASSED");
}
