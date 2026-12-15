use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use localdesk_core::percentile_index;
use localdesk_media::lossless_bench::corpus::{compute_pixel_error_stats, BenchScenario, CorpusGenerator};
use localdesk_media::lossless_bench::cuda_tile::CudaPtxTileCodec;
use localdesk_media::lossless_bench::ffmpeg_codecs::LosslessBenchCodec;
use localdesk_media::lossless_bench::{
    make_encoded_packet, mark_pareto_frontiers, run_contender_bench, BenchRow, ContenderId,
};
use localdesk_proto::{
    unix_now_us, ChromaFormat, FrameTimestamps, VideoCodec, VideoFrameHeader, MAX_VIDEO_PAYLOAD_LEN,
};
use localdesk_transport::{HostIdentity, HostInfo, QuicClient, QuicHost};
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct BenchLosslessOptions {
    pub resolutions: Vec<(u32, u32)>,
    pub scenarios: Vec<BenchScenario>,
    pub codecs: Vec<ContenderId>,
    pub frames: usize,
    pub warmup: usize,
    pub quic_loopback: bool,
    pub zero_copy_gpu: bool,
    pub json_stdout: bool,
    pub json_out: Option<PathBuf>,
    pub md_out: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuicLoopbackMetrics {
    pub status: String,
    pub frames_sent: usize,
    pub tx_p50_ms: f64,
    pub tx_p99_ms: f64,
    pub effective_mbps: f64,
    pub loss_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchLosslessEntry {
    pub codec: String,
    pub fidelity_class: String,
    pub scenario: String,
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    pub decode_backend: String,
    pub decoded_pix_fmt: String,
    pub enc_p50_ms: f64,
    pub enc_p95_ms: f64,
    pub enc_p99_ms: f64,
    pub dec_p50_ms: f64,
    pub dec_p95_ms: f64,
    pub dec_p99_ms: f64,
    pub total_p50_ms: f64,
    pub total_p99_ms: f64,
    pub gpu_enc_p50_ms: Option<f64>,
    pub gpu_enc_p99_ms: Option<f64>,
    pub gpu_dec_p50_ms: Option<f64>,
    pub gpu_dec_p99_ms: Option<f64>,
    pub gpu_total_p50_ms: Option<f64>,
    pub gpu_total_p99_ms: Option<f64>,
    pub enc_mpix_s: f64,
    pub dec_mpix_s: f64,
    pub keyframe_bytes: Option<usize>,
    pub avg_frame_bytes: f64,
    pub p95_frame_bytes: usize,
    pub compression_ratio: f64,
    pub bpp: f64,
    pub bitrate_60fps_mbps: f64,
    pub lan_1g_tx_ms: f64,
    pub lan_2_5g_tx_ms: f64,
    pub bit_exact: bool,
    pub mae: f64,
    pub max_channel_err: u8,
    pub psnr_rgb_db: f64,
    pub ssim_luma: f64,
    pub stroke_retention: f64,
    pub pareto_lossless: bool,
    pub pareto_overall: bool,
    pub quic_loopback: Option<QuicLoopbackMetrics>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkippedEntry {
    pub codec: String,
    pub scenario: String,
    pub width: u32,
    pub height: u32,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchLosslessReport {
    pub version: String,
    pub frames_per_case: usize,
    pub warmup_frames: usize,
    pub quic_loopback_enabled: bool,
    pub results: Vec<BenchLosslessEntry>,
    pub skipped: Vec<SkippedEntry>,
}

impl BenchLosslessEntry {
    fn from_row(row: BenchRow, quic_loopback: Option<QuicLoopbackMetrics>) -> Self {
        Self {
            codec: row.codec,
            fidelity_class: row.fidelity_class,
            scenario: row.scenario,
            width: row.width,
            height: row.height,
            frames: row.frames,
            decode_backend: row.decode_backend,
            decoded_pix_fmt: row.decoded_pix_fmt,
            enc_p50_ms: row.enc_p50_ms,
            enc_p95_ms: row.enc_p95_ms,
            enc_p99_ms: row.enc_p99_ms,
            dec_p50_ms: row.dec_p50_ms,
            dec_p95_ms: row.dec_p95_ms,
            dec_p99_ms: row.dec_p99_ms,
            total_p50_ms: row.total_p50_ms,
            total_p99_ms: row.total_p99_ms,
            gpu_enc_p50_ms: row.gpu_enc_p50_ms,
            gpu_enc_p99_ms: row.gpu_enc_p99_ms,
            gpu_dec_p50_ms: row.gpu_dec_p50_ms,
            gpu_dec_p99_ms: row.gpu_dec_p99_ms,
            gpu_total_p50_ms: row.gpu_total_p50_ms,
            gpu_total_p99_ms: row.gpu_total_p99_ms,
            enc_mpix_s: row.enc_mpix_s,
            dec_mpix_s: row.dec_mpix_s,
            keyframe_bytes: row.keyframe_bytes,
            avg_frame_bytes: row.avg_frame_bytes,
            p95_frame_bytes: row.p95_frame_bytes,
            compression_ratio: row.compression_ratio,
            bpp: row.bpp,
            bitrate_60fps_mbps: row.bitrate_60fps_mbps,
            lan_1g_tx_ms: row.lan_1g_tx_ms,
            lan_2_5g_tx_ms: row.lan_2_5g_tx_ms,
            bit_exact: row.bit_exact,
            mae: row.mae,
            max_channel_err: row.max_channel_err,
            psnr_rgb_db: row.psnr_rgb_db,
            ssim_luma: row.ssim_luma,
            stroke_retention: row.stroke_retention,
            pareto_lossless: row.pareto_lossless,
            pareto_overall: row.pareto_overall,
            quic_loopback,
        }
    }
}

pub fn parse_resolutions_arg(spec: &str) -> Result<Vec<(u32, u32)>> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let p = part.trim().to_ascii_lowercase();
        if p.is_empty() {
            continue;
        }
        let dim = match p.as_str() {
            "1080p" | "fhd" => (1920, 1080),
            "1440p" | "qhd" => (2560, 1440),
            "720p" | "hd" => (1280, 720),
            "4k" | "2160p" => (3840, 2160),
            _ => {
                let (w_s, h_s) = p
                    .split_once('x')
                    .ok_or_else(|| anyhow!("invalid resolution '{part}', expected 1080p|1440p|WxH"))?;
                let w: u32 = w_s.parse().with_context(|| format!("invalid width '{w_s}'"))?;
                let h: u32 = h_s.parse().with_context(|| format!("invalid height '{h_s}'"))?;
                if w < 144 || h < 144 {
                    bail!("resolution {w}x{h} must be >= 144x144");
                }
                (w, h)
            }
        };
        if !out.contains(&dim) {
            out.push(dim);
        }
    }
    if out.is_empty() {
        bail!("no valid resolutions specified");
    }
    Ok(out)
}

pub fn parse_scenarios_arg(spec: &str) -> Result<Vec<BenchScenario>> {
    if spec.trim().eq_ignore_ascii_case("all") {
        return Ok(BenchScenario::ALL.to_vec());
    }
    let mut out = Vec::new();
    for part in spec.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let s = BenchScenario::from_str(p)
            .ok_or_else(|| anyhow!("unknown scenario '{p}' (expected tiny_dirty, code_scroll, mixed_desktop, full_motion_high_entropy)"))?;
        if !out.contains(&s) {
            out.push(s);
        }
    }
    if out.is_empty() {
        bail!("no valid scenarios specified");
    }
    Ok(out)
}

pub fn parse_codecs_arg(spec: &str) -> Result<Vec<ContenderId>> {
    if spec.trim().eq_ignore_ascii_case("all") {
        return Ok(ContenderId::ALL.to_vec());
    }
    let mut out = Vec::new();
    for part in spec.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let c = ContenderId::from_str(p).ok_or_else(|| {
            anyhow!("unknown codec '{p}' (expected hevc_cq18, hevc_lossless, h264_lossless, x264rgb, qoi, rust_tile, cuda_tile, cuda_hybrid)")
        })?;
        if !out.contains(&c) {
            out.push(c);
        }
    }
    if out.is_empty() {
        bail!("no valid codecs specified");
    }
    Ok(out)
}

pub async fn run_bench_lossless(opts: BenchLosslessOptions) -> Result<()> {
    if opts.zero_copy_gpu {
        return run_zero_copy_gpu_bench(opts).await;
    }

    let mut raw_rows: Vec<(BenchRow, Option<QuicLoopbackMetrics>)> = Vec::new();
    let mut skipped: Vec<SkippedEntry> = Vec::new();

    for &(width, height) in &opts.resolutions {
        for &scenario in &opts.scenarios {
            for &contender in &opts.codecs {
                let keep_payloads = opts.quic_loopback;
                let frames = opts.frames;
                let warmup = opts.warmup;
                if !opts.json_stdout {
                    eprintln!(
                        "[bench-lossless] running {}x{} | {} | {} ({warmup}+{frames} frames)...",
                        width,
                        height,
                        scenario.as_str(),
                        contender.cli_name()
                    );
                }

                let join_res = tokio::task::spawn_blocking(move || {
                    run_contender_bench(contender, scenario, width, height, frames, warmup, keep_payloads)
                })
                .await
                .context("bench-lossless worker panicked")?;

                match join_res {
                    Ok((row, packets)) => {
                        let quic_metrics = if opts.quic_loopback {
                            let codec_kind = match contender {
                                ContenderId::HevcNvencCq18 | ContenderId::HevcNvencLossless => {
                                    VideoCodec::Hevc
                                }
                                _ => VideoCodec::H264,
                            };
                            match measure_quic_loopback(&packets, width, height, codec_kind).await {
                                Ok(q) => Some(q),
                                Err(err) => Some(QuicLoopbackMetrics {
                                    status: format!("error: {err}"),
                                    frames_sent: 0,
                                    tx_p50_ms: 0.0,
                                    tx_p99_ms: 0.0,
                                    effective_mbps: 0.0,
                                    loss_pct: 0.0,
                                }),
                            }
                        } else {
                            None
                        };
                        raw_rows.push((row, quic_metrics));
                    }
                    Err(err) => {
                        if !opts.json_stdout {
                            eprintln!(
                                "[bench-lossless] skipped {} @ {}x{} ({}): {err}",
                                contender.cli_name(),
                                width,
                                height,
                                scenario.as_str()
                            );
                        }
                        skipped.push(SkippedEntry {
                            codec: contender.cli_name().to_string(),
                            scenario: scenario.as_str().to_string(),
                            width,
                            height,
                            reason: err.to_string(),
                        });
                    }
                }
            }
        }
    }

    let mut rows_only: Vec<BenchRow> = raw_rows.iter().map(|(r, _)| r.clone()).collect();
    mark_pareto_frontiers(&mut rows_only);

    let results: Vec<BenchLosslessEntry> = rows_only
        .into_iter()
        .zip(raw_rows.into_iter().map(|(_, q)| q))
        .map(|(row, q)| BenchLosslessEntry::from_row(row, q))
        .collect();

    let report = BenchLosslessReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        frames_per_case: opts.frames,
        warmup_frames: opts.warmup,
        quic_loopback_enabled: opts.quic_loopback,
        results,
        skipped,
    };

    if let Some(json_path) = &opts.json_out {
        if let Some(parent) = json_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json_str = serde_json::to_string_pretty(&report)?;
        std::fs::write(json_path, json_str)?;
    }

    let md_report = render_markdown_report(&report);
    if let Some(md_path) = &opts.md_out {
        if let Some(parent) = md_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(md_path, &md_report)?;
    }

    if opts.json_stdout {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", render_terminal_summary(&report));
        if let Some(p) = &opts.json_out {
            println!("Saved JSON report: {}", p.display());
        }
        if let Some(p) = &opts.md_out {
            println!("Saved Markdown report: {}", p.display());
        }
    }

    Ok(())
}

async fn measure_quic_loopback(
    packets: &[(bool, Vec<u8>)],
    width: u32,
    height: u32,
    codec: VideoCodec,
) -> Result<QuicLoopbackMetrics> {
    if packets.is_empty() {
        return Ok(QuicLoopbackMetrics {
            status: "no_packets".to_string(),
            frames_sent: 0,
            tx_p50_ms: 0.0,
            tx_p99_ms: 0.0,
            effective_mbps: 0.0,
            loss_pct: 0.0,
        });
    }
    let max_len = packets.iter().map(|(_, p)| p.len()).max().unwrap_or(0);
    if max_len > MAX_VIDEO_PAYLOAD_LEN {
        return Ok(QuicLoopbackMetrics {
            status: format!("exceeds_16mib_cap(max={max_len})"),
            frames_sent: 0,
            tx_p50_ms: 0.0,
            tx_p99_ms: 0.0,
            effective_mbps: 0.0,
            loss_pct: 0.0,
        });
    }

    let identity = HostIdentity::generate()?;
    let fp = identity.fingerprint_sha256.clone();
    let token = identity.pairing_token.clone();
    let host_info = HostInfo {
        host_name: "bench-lossless-loopback".to_string(),
        width,
        height,
        codec,
        encoder_name: "bench-lossless".to_string(),
        chroma: ChromaFormat::Yuv444,
    };
    let host = QuicHost::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), identity, host_info)?;
    let addr = host.local_addr()?;

    let accept_task = tokio::spawn(async move { host.accept().await });
    let (client_sess, _) = QuicClient::connect(addr, &fp, &token, "bench-viewer").await?;
    let host_sess = accept_task.await??;

    let pre_stats = host_sess.stats();
    let count = packets.len();
    let total_bytes: usize = packets.iter().map(|(_, p)| p.len()).sum();

    let video_rx = client_sess.video.clone();
    let recv_task = tokio::spawn(async move {
        let mut tx_ms = Vec::with_capacity(count);
        for _ in 0..count {
            let pkt = video_rx.recv_video_frame().await?;
            let recv_us = pkt.header.timestamps.recv_us;
            let send_us = pkt.header.timestamps.send_us;
            let delta_us = recv_us.saturating_sub(send_us) as f64;
            tx_ms.push(delta_us / 1000.0);
        }
        Ok::<Vec<f64>, anyhow::Error>(tx_ms)
    });

    let t_start = Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_micros(16_667));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    for (seq, (is_keyframe, payload)) in packets.iter().enumerate() {
        ticker.tick().await;
        let pkt = make_encoded_packet(
            VideoFrameHeader {
                seq: seq as u64,
                width,
                height,
                codec,
                chroma: ChromaFormat::Yuv444,
                is_keyframe: *is_keyframe,
                timestamps: FrameTimestamps {
                    capture_us: unix_now_us(),
                    ..Default::default()
                },
                payload_len: u32::try_from(payload.len())?,
            },
            payload.clone(),
        );
        host_sess.video.send_video_frame(&pkt).await?;
    }

    let mut tx_samples = tokio::time::timeout(Duration::from_secs(15), recv_task)
        .await
        .context("QUIC loopback receive timeout")??
        .context("QUIC loopback receive error")?;
    let wall_secs = t_start.elapsed().as_secs_f64().max(1e-6);

    let post_stats = host_sess.stats();
    let delta = post_stats.delta_since(&pre_stats);

    host_sess.close("bench done");
    client_sess.close("bench done");

    tx_samples.sort_by(|a, b| a.total_cmp(b));
    let tx_p50_ms = tx_samples
        .get(percentile_index(tx_samples.len(), 0.50))
        .copied()
        .unwrap_or(0.0);
    let tx_p99_ms = tx_samples
        .get(percentile_index(tx_samples.len(), 0.99))
        .copied()
        .unwrap_or(0.0);
    let effective_mbps = ((total_bytes as f64) * 8.0) / (wall_secs * 1_000_000.0);
    let loss_pct = if delta.sent_packets == 0 {
        0.0
    } else {
        (delta.lost_packets as f64) * 100.0 / (delta.sent_packets as f64)
    };

    Ok(QuicLoopbackMetrics {
        status: "ok".to_string(),
        frames_sent: count,
        tx_p50_ms,
        tx_p99_ms,
        effective_mbps,
        loss_pct,
    })
}

fn render_terminal_summary(report: &BenchLosslessReport) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "\n=== LocalDesk Lossless & Low-Latency Pareto Benchmark (v{}, {}+{}) ===",
        report.version, report.warmup_frames, report.frames_per_case
    );

    let mut keys: Vec<(u32, u32, String)> = Vec::new();
    for r in &report.results {
        let k = (r.width, r.height, r.scenario.clone());
        if !keys.contains(&k) {
            keys.push(k);
        }
    }

    for (w, h, sc) in keys {
        let _ = writeln!(s, "\n--- {w}x{h} | scenario: {sc} ---");
        let _ = writeln!(
            s,
            "{:<24} {:<15} {:>8} {:>8} {:>8} {:>9} {:>8} {:>9} {:>6} {:>7} {:>7} {:>8} {:>6}",
            "codec",
            "backend",
            "encP50",
            "decP50",
            "totP99",
            "Mbps@60",
            "kf0",
            "bpp",
            "ratio",
            "exact",
            "maxErr",
            "PSNR_RGB",
            "Pareto"
        );
        for r in report
            .results
            .iter()
            .filter(|r| r.width == w && r.height == h && r.scenario == sc)
        {
            let pareto = match (r.pareto_lossless, r.pareto_overall) {
                (true, true) => "L+O*",
                (true, false) => "L*",
                (false, true) => "O*",
                (false, false) => "-",
            };
            let kf0_col = r
                .keyframe_bytes
                .map(format_compact_bytes)
                .unwrap_or_else(|| "-".to_string());
            let _ = writeln!(
                s,
                "{:<24} {:<15} {:>7.2}m {:>7.2}m {:>7.2}m {:>9.1} {:>8} {:>9.3} {:>5.1}x {:>7} {:>7} {:>7.2}dB {:>6}",
                r.codec,
                truncate_str(&r.decode_backend, 15),
                r.enc_p50_ms,
                r.dec_p50_ms,
                r.total_p99_ms,
                r.bitrate_60fps_mbps,
                kf0_col,
                r.bpp,
                r.compression_ratio,
                if r.bit_exact { "YES" } else { "no" },
                r.max_channel_err,
                r.psnr_rgb_db,
                pareto
            );
            if let (Some(ge), Some(gd)) = (r.gpu_enc_p50_ms, r.gpu_dec_p50_ms) {
                let (gt50, gt99) = match (r.gpu_total_p50_ms, r.gpu_total_p99_ms) {
                    (Some(a), Some(b)) => (a, b),
                    _ => (ge + gd, r.gpu_enc_p99_ms.unwrap_or(0.0) + r.gpu_dec_p99_ms.unwrap_or(0.0)),
                };
                let _ = writeln!(
                    s,
                    "  └─ Kernel-only (excl. bitstream PCIe): encP50={:.3}ms (P99={:.3}ms), decP50={:.3}ms (P99={:.3}ms), totP50={:.3}ms (P99={:.3}ms)",
                    ge,
                    r.gpu_enc_p99_ms.unwrap_or(0.0),
                    gd,
                    r.gpu_dec_p99_ms.unwrap_or(0.0),
                    gt50,
                    gt99
                );
            }
            if let Some(q) = &r.quic_loopback {
                let _ = writeln!(
                    s,
                    "  └─ QUIC loopback: status={}, txP50={:.2}ms, txP99={:.2}ms, eff={:.1}Mbps, loss={:.2}%",
                    q.status, q.tx_p50_ms, q.tx_p99_ms, q.effective_mbps, q.loss_pct
                );
            }
        }
    }

    if !report.skipped.is_empty() {
        let _ = writeln!(s, "\nSkipped contenders:");
        for sk in &report.skipped {
            let _ = writeln!(
                s,
                "  - {} @ {}x{} ({}): {}",
                sk.codec, sk.width, sk.height, sk.scenario, sk.reason
            );
        }
    }
    s
}

fn render_markdown_report(report: &BenchLosslessReport) -> String {
    let mut md = String::new();
    let _ = writeln!(
        md,
        "# LocalDesk Round 1 Lossless & Low-Latency Pareto Benchmark Report\n"
    );
    let _ = writeln!(
        md,
        "- **Version**: `localdesk {}`\n- **Measured frames per case**: `{}` (+ `{}` warmup)\n- **QUIC loopback**: `{}`\n",
        report.version, report.frames_per_case, report.warmup_frames, report.quic_loopback_enabled
    );

    let mut keys: Vec<(u32, u32, String)> = Vec::new();
    for r in &report.results {
        let k = (r.width, r.height, r.scenario.clone());
        if !keys.contains(&k) {
            keys.push(k);
        }
    }

    for (w, h, sc) in keys {
        let _ = writeln!(md, "## {w}x{h} — `{sc}`\n");
        let _ = writeln!(
            md,
            "| Codec | Fidelity | Backend (PixFmt) | Enc P50/P99 (ms) | Dec P50/P99 (ms) | Tot P50/P99 (ms) | Enc/Dec MPix/s | Avg Bytes | Kf0 Bytes | Ratio | bpp | 60fps Mbps | 1G/2.5G Wire (ms) | Bit-Exact (MaxErr) | PSNR / SSIM / 1px | Pareto | QUIC Loopback |"
        );
        let _ = writeln!(
            md,
            "| :--- | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: | ---: | :---: | :--- |"
        );
        for r in report
            .results
            .iter()
            .filter(|r| r.width == w && r.height == h && r.scenario == sc)
        {
            let pareto = match (r.pareto_lossless, r.pareto_overall) {
                (true, true) => "**Lossless+Overall**",
                (true, false) => "**Lossless**",
                (false, true) => "**Overall**",
                (false, false) => "-",
            };
            let exact_col = if r.bit_exact {
                "YES (0)".to_string()
            } else {
                format!("no ({})", r.max_channel_err)
            };
            let kf0_col = r
                .keyframe_bytes
                .map(|b| b.to_string())
                .unwrap_or_else(|| "-".to_string());
            let quic_col = match &r.quic_loopback {
                Some(q) if q.status == "ok" => format!(
                    "P50={:.2}ms P99={:.2}ms ({:.1}Mbps, loss={:.2}%)",
                    q.tx_p50_ms, q.tx_p99_ms, q.effective_mbps, q.loss_pct
                ),
                Some(q) => q.status.clone(),
                None => "-".to_string(),
            };
            let _ = writeln!(
                md,
                "| `{}` | `{}` | `{}` (`{}`) | {:.2} / {:.2} | {:.2} / {:.2} | {:.2} / {:.2} | {:.0} / {:.0} | {:.0} | {} | {:.1}x | {:.3} | {:.1} | {:.2} / {:.2} | {} | {:.2}dB / {:.4} / {:.1}% | {} | {} |",
                r.codec,
                r.fidelity_class,
                r.decode_backend,
                r.decoded_pix_fmt,
                r.enc_p50_ms,
                r.enc_p99_ms,
                r.dec_p50_ms,
                r.dec_p99_ms,
                r.total_p50_ms,
                r.total_p99_ms,
                r.enc_mpix_s,
                r.dec_mpix_s,
                r.avg_frame_bytes,
                kf0_col,
                r.compression_ratio,
                r.bpp,
                r.bitrate_60fps_mbps,
                r.lan_1g_tx_ms,
                r.lan_2_5g_tx_ms,
                exact_col,
                r.psnr_rgb_db,
                r.ssim_luma,
                r.stroke_retention * 100.0,
                pareto,
                quic_col
            );
            if let (Some(ge50), Some(ge99), Some(gd50), Some(gd99)) = (
                r.gpu_enc_p50_ms,
                r.gpu_enc_p99_ms,
                r.gpu_dec_p50_ms,
                r.gpu_dec_p99_ms,
            ) {
                let gt50 = r.gpu_total_p50_ms.unwrap_or(ge50 + gd50);
                let gt99 = r.gpu_total_p99_ms.unwrap_or(ge99 + gd99);
                let _ = writeln!(
                    md,
                    "| ↳ `cuda_ptx_vram_only` | `kernel_only (excl. bitstream PCIe)` | `VRAM->VRAM kernel` | {:.3} / {:.3} | {:.3} / {:.3} | {:.3} / {:.3} | - | - | - | - | - | - | - | {} | - | - | - |",
                    ge50, ge99, gd50, gd99, gt50, gt99, exact_col
                );
            }
        }
        let _ = writeln!(md);
    }

    if !report.skipped.is_empty() {
        let _ = writeln!(md, "## Skipped\n");
        for sk in &report.skipped {
            let _ = writeln!(
                md,
                "- `{}` @ `{}x{}` (`{}`): {}",
                sk.codec, sk.width, sk.height, sk.scenario, sk.reason
            );
        }
    }
    md
}

fn format_compact_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}K", (bytes as f64) / 1024.0)
    } else {
        format!("{:.1}M", (bytes as f64) / (1024.0 * 1024.0))
    }
}

fn select_zero_copy_codecs(codecs: &[ContenderId], include_hevc_linux: bool) -> Vec<ContenderId> {
    let mut selected = Vec::new();
    for &c in codecs {
        let supported = match c {
            ContenderId::HevcNvencCq18 => include_hevc_linux,
            ContenderId::CudaPtxTile | ContenderId::CudaHybridTile => true,
            _ => false,
        };
        if supported && !selected.contains(&c) {
            selected.push(c);
        }
    }
    if selected.is_empty() {
        if include_hevc_linux {
            vec![
                ContenderId::HevcNvencCq18,
                ContenderId::CudaPtxTile,
                ContenderId::CudaHybridTile,
            ]
        } else {
            vec![ContenderId::CudaPtxTile, ContenderId::CudaHybridTile]
        }
    } else {
        selected
    }
}

fn compute_zero_copy_speedup(pcie_p50_ms: f64, zc_total_p50_ms: f64) -> f64 {
    if zc_total_p50_ms > 0.0 {
        pcie_p50_ms / zc_total_p50_ms
    } else {
        0.0
    }
}

fn truncate_str(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        s.chars().take(max_len.saturating_sub(1)).collect::<String>() + "…"
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ZeroCopyBenchEntry {
    pub codec: String,
    pub platform: String,
    pub backend: String,
    pub scenario: String,
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    pub pcie_p50_ms: f64,
    pub pcie_p99_ms: f64,
    pub zc_stage_p50_ms: f64,
    pub zc_stage_p99_ms: f64,
    pub present_p50_ms: Option<f64>,
    pub present_p99_ms: Option<f64>,
    pub zc_total_p50_ms: f64,
    pub zc_total_p99_ms: f64,
    pub gpu_kernel_p50_ms: f64,
    pub gpu_kernel_p99_ms: f64,
    pub bitrate_60fps_mbps: f64,
    pub speedup_vs_pcie: f64,
    pub bit_exact: bool,
    pub max_channel_err: u8,
    pub gl_tex_bit_exact: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ZeroCopyBenchReport {
    pub version: String,
    pub frames_per_case: usize,
    pub warmup_frames: usize,
    pub results: Vec<ZeroCopyBenchEntry>,
}

fn pct_ms(samples_us: &mut [f64]) -> (f64, f64) {
    if samples_us.is_empty() {
        return (0.0, 0.0);
    }
    samples_us.sort_by(|a, b| a.total_cmp(b));
    let n = samples_us.len();
    (
        samples_us[percentile_index(n, 0.50)] / 1000.0,
        samples_us[percentile_index(n, 0.99)] / 1000.0,
    )
}

async fn run_zero_copy_gpu_bench(opts: BenchLosslessOptions) -> Result<()> {
    let report = tokio::task::spawn_blocking(move || run_zero_copy_blocking(&opts))
        .await
        .context("zero-copy GPU benchmark panicked")??;

    if let Some(json_path) = &report.1 {
        if let Some(parent) = json_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(json_path, serde_json::to_string_pretty(&report.0)?)?;
    }

    let md = render_zero_copy_markdown(&report.0);
    if let Some(md_path) = &report.2 {
        if let Some(parent) = md_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(md_path, &md)?;
    }

    if report.3 {
        println!("{}", serde_json::to_string_pretty(&report.0)?);
    } else {
        println!("{}", render_zero_copy_terminal(&report.0));
        if let Some(p) = &report.1 {
            println!("Saved JSON report: {}", p.display());
        }
        if let Some(p) = &report.2 {
            println!("Saved Markdown report: {}", p.display());
        }
    }
    Ok(())
}

fn run_zero_copy_blocking(
    opts: &BenchLosslessOptions,
) -> Result<(
    ZeroCopyBenchReport,
    Option<PathBuf>,
    Option<PathBuf>,
    bool,
)> {
    #[cfg(target_os = "windows")]
    let results = run_zero_copy_windows(opts)?;
    #[cfg(target_os = "linux")]
    let results = run_zero_copy_linux(opts)?;
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let results = {
        let _ = opts;
        bail!("--zero-copy-gpu is only supported on Linux (CUDA->GL) and Windows (D3D11->CUDA)");
    };

    Ok((
        ZeroCopyBenchReport {
            version: env!("CARGO_PKG_VERSION").to_string(),
            frames_per_case: opts.frames,
            warmup_frames: opts.warmup,
            results,
        },
        opts.json_out.clone(),
        opts.md_out.clone(),
        opts.json_stdout,
    ))
}

#[cfg(target_os = "windows")]
fn run_zero_copy_windows(opts: &BenchLosslessOptions) -> Result<Vec<ZeroCopyBenchEntry>> {
    use localdesk_capture_windows::D3D11ZeroCopyBenchSurface;

    let selected = select_zero_copy_codecs(&opts.codecs, false);
    let mut out = Vec::new();
    let total_iters = opts.warmup + opts.frames;

    for &(w, h) in &opts.resolutions {
        let frame_bytes = (w as usize) * (h as usize) * 4;
        let mut curr = vec![0u8; frame_bytes];
        let mut recon = vec![0u8; frame_bytes];

        for &scenario in &opts.scenarios {
            for &contender in &selected {
                let hybrid = contender == ContenderId::CudaHybridTile;
                if !opts.json_stdout {
                    eprintln!(
                        "[zero-copy-gpu] Win11 D3D11->{} ({}) {}x{} | {} ({}+{} frames)...",
                        if hybrid { "CUDA-Hybrid" } else { "CUDA" },
                        contender.cli_name(),
                        w,
                        h,
                        scenario.as_str(),
                        opts.warmup,
                        opts.frames
                    );
                }
                let gen = CorpusGenerator::new(scenario, w, h);

                // Phase 1: PCIe baseline encode (CPU -> H2D -> CUDA -> D2H bitstream)
                let mut pcie_enc_us = Vec::with_capacity(opts.frames);
                let mut pcie_warmup_payload: Option<Vec<u8>> = None;
                {
                    let mut pcie_codec = if hybrid {
                        CudaPtxTileCodec::new_hybrid(w, h)?
                    } else {
                        CudaPtxTileCodec::new(w, h)?
                    };
                    for i in 0..total_iters {
                        gen.write_frame(i, &mut curr);
                        let enc = pcie_codec.encode_frame(&curr, i)?;
                        if i + 1 == opts.warmup {
                            pcie_warmup_payload = Some(enc.payload);
                        } else if i >= opts.warmup {
                            pcie_enc_us.push(enc.encode_us);
                        }
                    }
                }

                // Phase 2: Real D3D11 GPU texture -> CUDA zero-copy encode
                let d3d_surface = D3D11ZeroCopyBenchSurface::new(w, h)?;
                let mut zc_codec = if hybrid {
                    CudaPtxTileCodec::new_hybrid_for_d3d11_adapter(w, h, d3d_surface.adapter_ptr())?
                } else {
                    CudaPtxTileCodec::new_for_d3d11_adapter(w, h, d3d_surface.adapter_ptr())?
                };
                zc_codec.register_d3d11_texture(d3d_surface.texture_ptr())?;
                let mut verifier = if hybrid {
                    CudaPtxTileCodec::new_hybrid(w, h)?
                } else {
                    CudaPtxTileCodec::new(w, h)?
                };

                let mut zc_enc_us = Vec::with_capacity(opts.frames);
                let mut gpu_enc_us = Vec::with_capacity(opts.frames);
                let mut bytes_sum = 0usize;
                let mut bit_exact_all = true;
                let mut max_err_all = 0u8;

                for i in 0..total_iters {
                    gen.write_frame(i, &mut curr);
                    // Stage input texture into D3D11 VRAM outside the encode timer (mirrors DXGI AcquireNextFrame).
                    d3d_surface.upload_bgra(&curr)?;
                    let enc = zc_codec.encode_registered_d3d11(i)?;

                    if i < opts.warmup {
                        if hybrid && i + 1 == opts.warmup {
                            if let Some(ref pcie_p) = pcie_warmup_payload {
                                if enc.payload != *pcie_p {
                                    bail!(
                                        "D3D11->CUDA hybrid bitstream diverged from PCIe baseline on frame {i} ({} != {} bytes)",
                                        enc.payload.len(),
                                        pcie_p.len()
                                    );
                                }
                            }
                        }
                        verifier.decode_to_vram(&enc.payload)?;
                        continue;
                    }

                    zc_enc_us.push(enc.encode_us);
                    if let Some(g) = enc.gpu_only_encode_us {
                        gpu_enc_us.push(g);
                    }
                    bytes_sum += enc.payload.len();

                    verifier.decode_frame(&enc.payload, &mut recon)?;
                    let err = compute_pixel_error_stats(&curr, &recon, w, h);
                    if !err.bit_exact {
                        bit_exact_all = false;
                    }
                    max_err_all = max_err_all.max(err.max_channel_err);
                }

                let (pcie_p50_ms, pcie_p99_ms) = pct_ms(&mut pcie_enc_us);
                let (zc_stage_p50_ms, zc_stage_p99_ms) = pct_ms(&mut zc_enc_us);
                let (gpu_kernel_p50_ms, gpu_kernel_p99_ms) = pct_ms(&mut gpu_enc_us);
                let avg_bytes = (bytes_sum as f64) / (opts.frames.max(1) as f64);
                let bitrate_60fps_mbps = (avg_bytes * 8.0 * 60.0) / 1_000_000.0;
                let speedup_vs_pcie = compute_zero_copy_speedup(pcie_p50_ms, zc_stage_p50_ms);

                out.push(ZeroCopyBenchEntry {
                    codec: contender.cli_name().to_string(),
                    platform: "windows-d3d11-cuda".to_string(),
                    backend: format!("{} -> {}", d3d_surface.adapter_name(), zc_codec.backend_label()),
                    scenario: scenario.as_str().to_string(),
                    width: w,
                    height: h,
                    frames: opts.frames,
                    pcie_p50_ms,
                    pcie_p99_ms,
                    zc_stage_p50_ms,
                    zc_stage_p99_ms,
                    present_p50_ms: None,
                    present_p99_ms: None,
                    zc_total_p50_ms: zc_stage_p50_ms,
                    zc_total_p99_ms: zc_stage_p99_ms,
                    gpu_kernel_p50_ms,
                    gpu_kernel_p99_ms,
                    bitrate_60fps_mbps,
                    speedup_vs_pcie,
                    bit_exact: bit_exact_all,
                    max_channel_err: max_err_all,
                    gl_tex_bit_exact: None,
                });
            }
        }
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
fn run_zero_copy_linux(opts: &BenchLosslessOptions) -> Result<Vec<ZeroCopyBenchEntry>> {
    use localdesk_core::RawFrame;
    use localdesk_media::lossless_bench::ffmpeg_codecs::HevcNvencCq18Bench;
    use localdesk_media::{raw_frame_to_bgra, DecodedFrame, FfmpegH264Decoder};
    use localdesk_proto::PixelFormat;

    use crate::cuda_gl::CudaGlPresenter;

    let selected = select_zero_copy_codecs(&opts.codecs, true);
    let sdl = sdl2::init().map_err(|e| anyhow!("sdl2 init failed: {e}"))?;
    let video = sdl.video().map_err(|e| anyhow!("sdl2 video init failed: {e}"))?;
    let mut presenter = match CudaGlPresenter::new_hidden(&video, "LocalDesk ZC Bench", 1280, 720) {
        Ok(p) => p,
        Err(_) => CudaGlPresenter::new(&video, "LocalDesk ZC Bench", 1280, 720, false)?,
    };

    let mut out = Vec::new();
    let total_iters = opts.warmup + opts.frames;

    for &(w, h) in &opts.resolutions {
        let frame_bytes = (w as usize) * (h as usize) * 4;
        let mut curr = vec![0u8; frame_bytes];
        let mut recon = vec![0u8; frame_bytes];

        for &scenario in &opts.scenarios {
            for &contender in &selected {
                if !opts.json_stdout {
                    eprintln!(
                        "[zero-copy-gpu] Linux {}->OpenGL {}x{} | {} ({}+{} frames)...",
                        contender.cli_name(),
                        w,
                        h,
                        scenario.as_str(),
                        opts.warmup,
                        opts.frames
                    );
                }
                let gen = CorpusGenerator::new(scenario, w, h);

                if contender == ContenderId::HevcNvencCq18 {
                    let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(total_iters);
                    let mut bytes_sum = 0usize;
                    {
                        let mut enc_codec = HevcNvencCq18Bench::new(w, h, 60, 12000)?;
                        for i in 0..total_iters {
                            gen.write_frame(i, &mut curr);
                            let enc = enc_codec.encode_frame(&curr, i)?;
                            if i >= opts.warmup {
                                bytes_sum += enc.payload.len();
                            }
                            payloads.push(enc.payload);
                        }
                    }

                    // Phase 1: PCIe CPU readback decode + CPU OpenGL upload & present baseline
                    let mut pcie_dec_us = Vec::with_capacity(opts.frames);
                    let mut bit_exact_all = true;
                    let mut max_err_all = 0u8;
                    {
                        let mut pcie_dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc)?;
                        for (i, payload) in payloads.iter().enumerate() {
                            let pkt = make_encoded_packet(
                                VideoFrameHeader {
                                    seq: i as u64,
                                    width: w,
                                    height: h,
                                    codec: VideoCodec::Hevc,
                                    chroma: ChromaFormat::Yuv444,
                                    is_keyframe: i == 0,
                                    timestamps: FrameTimestamps::default(),
                                    payload_len: u32::try_from(payload.len())?,
                                },
                                payload.clone(),
                            );
                            let t0 = Instant::now();
                            let (raw, _) = pcie_dec.decode_with_timestamps(&pkt)?;
                            let prs_res = presenter.present_cpu(&raw, None, None);
                            let dec_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
                            prs_res?;
                            if i >= opts.warmup {
                                pcie_dec_us.push(dec_us);
                                gen.write_frame(i, &mut curr);
                                let err = match raw.format {
                                    PixelFormat::Bgra => compute_pixel_error_stats(&curr, &raw.data, w, h),
                                    _ => {
                                        let bgra = raw_frame_to_bgra(&raw)?;
                                        compute_pixel_error_stats(&curr, &bgra, w, h)
                                    }
                                };
                                if !err.bit_exact {
                                    bit_exact_all = false;
                                }
                                max_err_all = max_err_all.max(err.max_channel_err);
                            }
                            pcie_dec.recycle_buffer(raw.data);
                        }
                    }

                    // Phase 2: Production CUDA-GL (0-copy) decode -> OpenGL YUV444 shader
                    let mut zc_dec = FfmpegH264Decoder::new_for_codec(VideoCodec::Hevc)?;
                    let mut zc_dec_us = Vec::with_capacity(opts.frames);
                    let mut gl_present_us = Vec::with_capacity(opts.frames);
                    let mut zc_total_us = Vec::with_capacity(opts.frames);

                    for (i, payload) in payloads.iter().enumerate() {
                        let pkt = make_encoded_packet(
                            VideoFrameHeader {
                                seq: i as u64,
                                width: w,
                                height: h,
                                codec: VideoCodec::Hevc,
                                chroma: ChromaFormat::Yuv444,
                                is_keyframe: i == 0,
                                timestamps: FrameTimestamps::default(),
                                payload_len: u32::try_from(payload.len())?,
                            },
                            payload.clone(),
                        );
                        let t_dec = Instant::now();
                        let (decoded, _) = zc_dec.decode_frame_with_timestamps(&pkt, true)?;
                        let dec_us = t_dec.elapsed().as_secs_f64() * 1_000_000.0;
                        let prs_us = match decoded {
                            DecodedFrame::Cuda(cuda_frame) => {
                                let t_gl = Instant::now();
                                presenter.present_cuda(&cuda_frame, None, None)?;
                                t_gl.elapsed().as_secs_f64() * 1_000_000.0
                            }
                            DecodedFrame::Cpu(_) => {
                                bail!(
                                    "hevc_cq18 --zero-copy-gpu fell back to CPU decoder (expected NVDEC CUDA surface)"
                                );
                            }
                        };

                        if i < opts.warmup {
                            continue;
                        }
                        zc_dec_us.push(dec_us);
                        gl_present_us.push(prs_us);
                        zc_total_us.push(dec_us + prs_us);
                    }

                    let (pcie_p50_ms, pcie_p99_ms) = pct_ms(&mut pcie_dec_us);
                    let (zc_stage_p50_ms, zc_stage_p99_ms) = pct_ms(&mut zc_dec_us);
                    let (prs_p50_ms, prs_p99_ms) = pct_ms(&mut gl_present_us);
                    let (zc_total_p50_ms, zc_total_p99_ms) = pct_ms(&mut zc_total_us);
                    let avg_bytes = (bytes_sum as f64) / (opts.frames.max(1) as f64);
                    let bitrate_60fps_mbps = (avg_bytes * 8.0 * 60.0) / 1_000_000.0;
                    let speedup_vs_pcie = compute_zero_copy_speedup(pcie_p50_ms, zc_total_p50_ms);

                    out.push(ZeroCopyBenchEntry {
                        codec: contender.cli_name().to_string(),
                        platform: "linux-cuda-opengl".to_string(),
                        backend: "hevc-cuda -> OpenGL (0-copy)".to_string(),
                        scenario: scenario.as_str().to_string(),
                        width: w,
                        height: h,
                        frames: opts.frames,
                        pcie_p50_ms,
                        pcie_p99_ms,
                        zc_stage_p50_ms,
                        zc_stage_p99_ms,
                        present_p50_ms: Some(prs_p50_ms),
                        present_p99_ms: Some(prs_p99_ms),
                        zc_total_p50_ms,
                        zc_total_p99_ms,
                        gpu_kernel_p50_ms: 0.0,
                        gpu_kernel_p99_ms: 0.0,
                        bitrate_60fps_mbps,
                        speedup_vs_pcie,
                        bit_exact: bit_exact_all,
                        max_channel_err: max_err_all,
                        gl_tex_bit_exact: None,
                    });
                    presenter.detach_cuda();
                    continue;
                }

                let hybrid = contender == ContenderId::CudaHybridTile;
                // Pre-encode deterministic payloads once outside decoder/presenter timers.
                let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(total_iters);
                let mut bytes_sum = 0usize;
                {
                    let mut enc_codec = if hybrid {
                        CudaPtxTileCodec::new_hybrid(w, h)?
                    } else {
                        CudaPtxTileCodec::new(w, h)?
                    };
                    for i in 0..total_iters {
                        gen.write_frame(i, &mut curr);
                        let enc = enc_codec.encode_frame(&curr, i)?;
                        if i >= opts.warmup {
                            bytes_sum += enc.payload.len();
                        }
                        payloads.push(enc.payload);
                    }
                }

                // Phase 1: PCIe D2H decode + CPU OpenGL upload & present baseline
                let mut pcie_dec_us = Vec::with_capacity(opts.frames);
                {
                    let mut pcie_dec = if hybrid {
                        CudaPtxTileCodec::new_hybrid(w, h)?
                    } else {
                        CudaPtxTileCodec::new(w, h)?
                    };
                    for (i, payload) in payloads.iter().enumerate() {
                        let dec = pcie_dec.decode_frame(payload, &mut recon)?;
                        let mut present_buf = Vec::new();
                        std::mem::swap(&mut present_buf, &mut recon);
                        let raw = RawFrame {
                            seq: i as u64,
                            width: w,
                            height: h,
                            stride: w * 4,
                            format: PixelFormat::Bgra,
                            data: present_buf,
                            dirty_rects: Vec::new(),
                            capture_us: 0,
                        };
                        let t_gl = Instant::now();
                        let prs_res = presenter.present_cpu(&raw, None, None);
                        let prs_us = t_gl.elapsed().as_secs_f64() * 1_000_000.0;
                        present_buf = raw.data;
                        std::mem::swap(&mut present_buf, &mut recon);
                        prs_res?;
                        if i >= opts.warmup {
                            pcie_dec_us.push(dec.decode_us + prs_us);
                        }
                    }
                }

                // Phase 2: Real CUDA decode_to_vram -> OpenGL interop + shader swap (no per-frame readback flush)
                let mut zc_dec_us = Vec::with_capacity(opts.frames);
                let mut gpu_dec_us = Vec::with_capacity(opts.frames);
                let mut gl_present_us = Vec::with_capacity(opts.frames);
                let mut zc_total_us = Vec::with_capacity(opts.frames);
                let backend_label = {
                    let mut zc_dec = if hybrid {
                        CudaPtxTileCodec::new_hybrid(w, h)?
                    } else {
                        CudaPtxTileCodec::new(w, h)?
                    };
                    for (i, payload) in payloads.iter().enumerate() {
                        let dec = zc_dec.decode_to_vram(payload)?;
                        let t_gl = Instant::now();
                        presenter.present_cuda_bgra(
                            w,
                            h,
                            zc_dec.cuda_context(),
                            zc_dec.cuda_stream(),
                            zc_dec.recon_device_ptr(),
                            (w as usize) * 4,
                            None,
                            None,
                        )?;
                        let prs_us = t_gl.elapsed().as_secs_f64() * 1_000_000.0;

                        if i < opts.warmup {
                            continue;
                        }

                        zc_dec_us.push(dec.decode_us);
                        if let Some(g) = dec.gpu_only_decode_us {
                            gpu_dec_us.push(g);
                        }
                        gl_present_us.push(prs_us);
                        zc_total_us.push(dec.decode_us + prs_us);
                    }
                    let label = zc_dec.backend_label().to_string();
                    presenter.detach_cuda();
                    label
                };

                // Phase 3: Dedicated untimed bit-exact & OpenGL texture readback verification
                let mut bit_exact_all = true;
                let mut max_err_all = 0u8;
                let mut gl_tex_exact = true;
                {
                    let mut verify_dec = if hybrid {
                        CudaPtxTileCodec::new_hybrid(w, h)?
                    } else {
                        CudaPtxTileCodec::new(w, h)?
                    };
                    for (i, payload) in payloads.iter().enumerate() {
                        verify_dec.decode_to_vram(payload)?;
                        presenter.present_cuda_bgra(
                            w,
                            h,
                            verify_dec.cuda_context(),
                            verify_dec.cuda_stream(),
                            verify_dec.recon_device_ptr(),
                            (w as usize) * 4,
                            None,
                            None,
                        )?;
                        if i < opts.warmup {
                            continue;
                        }
                        gen.write_frame(i, &mut curr);
                        verify_dec.download_recon_bgra(&mut recon)?;
                        let err = compute_pixel_error_stats(&curr, &recon, w, h);
                        if !err.bit_exact {
                            bit_exact_all = false;
                        }
                        max_err_all = max_err_all.max(err.max_channel_err);

                        let (tw, th, gl_bgra) = presenter.readback_plane0_bgra()?;
                        if tw != w || th != h {
                            gl_tex_exact = false;
                        } else {
                            let gl_err = compute_pixel_error_stats(&recon, &gl_bgra, w, h);
                            if !gl_err.bit_exact {
                                gl_tex_exact = false;
                            }
                        }
                    }
                    presenter.detach_cuda();
                }

                let (pcie_p50_ms, pcie_p99_ms) = pct_ms(&mut pcie_dec_us);
                let (zc_stage_p50_ms, zc_stage_p99_ms) = pct_ms(&mut zc_dec_us);
                let (prs_p50_ms, prs_p99_ms) = pct_ms(&mut gl_present_us);
                let (zc_total_p50_ms, zc_total_p99_ms) = pct_ms(&mut zc_total_us);
                let (gpu_kernel_p50_ms, gpu_kernel_p99_ms) = pct_ms(&mut gpu_dec_us);
                let avg_bytes = (bytes_sum as f64) / (opts.frames.max(1) as f64);
                let bitrate_60fps_mbps = (avg_bytes * 8.0 * 60.0) / 1_000_000.0;
                let speedup_vs_pcie = compute_zero_copy_speedup(pcie_p50_ms, zc_total_p50_ms);

                out.push(ZeroCopyBenchEntry {
                    codec: contender.cli_name().to_string(),
                    platform: "linux-cuda-opengl".to_string(),
                    backend: format!("{backend_label} -> OpenGL"),
                    scenario: scenario.as_str().to_string(),
                    width: w,
                    height: h,
                    frames: opts.frames,
                    pcie_p50_ms,
                    pcie_p99_ms,
                    zc_stage_p50_ms,
                    zc_stage_p99_ms,
                    present_p50_ms: Some(prs_p50_ms),
                    present_p99_ms: Some(prs_p99_ms),
                    zc_total_p50_ms,
                    zc_total_p99_ms,
                    gpu_kernel_p50_ms,
                    gpu_kernel_p99_ms,
                    bitrate_60fps_mbps,
                    speedup_vs_pcie,
                    bit_exact: bit_exact_all,
                    max_channel_err: max_err_all,
                    gl_tex_bit_exact: Some(gl_tex_exact),
                });
                presenter.detach_cuda();
            }
        }
    }
    Ok(out)
}

fn render_zero_copy_terminal(report: &ZeroCopyBenchReport) -> String {
    let mut s = String::new();
    let pcie_col = if report.results.iter().any(|r| r.present_p50_ms.is_some()) {
        "PCIe+GL P50/99"
    } else {
        "PCIe P50/P99"
    };
    let _ = writeln!(
        s,
        "\n=== LocalDesk Hardware GPU Zero-Copy Interop Benchmark (v{}, {}+{}) ===",
        report.version, report.warmup_frames, report.frames_per_case
    );
    let _ = writeln!(
        s,
        "{:<10} {:<12} {:<24} {:>14} {:>14} {:>14} {:>14} {:>8} {:>9} {:>8}",
        "res",
        "codec",
        "scenario",
        pcie_col,
        "ZC-Core P50/99",
        "GL-Prs P50/99",
        "ZC-Tot P50/99",
        "Speedup",
        "Mbps@60",
        "Exact"
    );
    for r in &report.results {
        let res = format!("{}x{}", r.width, r.height);
        let pcie = format!("{:.2}/{:.2}m", r.pcie_p50_ms, r.pcie_p99_ms);
        let zc = format!("{:.2}/{:.2}m", r.zc_stage_p50_ms, r.zc_stage_p99_ms);
        let prs = match (r.present_p50_ms, r.present_p99_ms) {
            (Some(a), Some(b)) => format!("{a:.2}/{b:.2}m"),
            _ => "-".to_string(),
        };
        let tot = format!("{:.2}/{:.2}m", r.zc_total_p50_ms, r.zc_total_p99_ms);
        let exact = match r.gl_tex_bit_exact {
            Some(gl) => format!(
                "{}/{}",
                if r.bit_exact { "Y" } else { "N" },
                if gl { "GL:Y" } else { "GL:N" }
            ),
            None => {
                if r.bit_exact {
                    "YES(0)".to_string()
                } else {
                    format!("NO({})", r.max_channel_err)
                }
            }
        };
        let _ = writeln!(
            s,
            "{:<10} {:<12} {:<24} {:>14} {:>14} {:>14} {:>14} {:>7.2}x {:>9.1} {:>8}",
            res, r.codec, r.scenario, pcie, zc, prs, tot, r.speedup_vs_pcie, r.bitrate_60fps_mbps, exact
        );
    }
    s
}

fn render_zero_copy_markdown(report: &ZeroCopyBenchReport) -> String {
    let mut md = String::new();
    let _ = writeln!(md, "# LocalDesk Hardware GPU Zero-Copy Interop Report\n");
    let _ = writeln!(
        md,
        "- **Version**: `localdesk {}`\n- **Measured frames per case**: `{}` (+ `{}` warmup)\n",
        report.version, report.frames_per_case, report.warmup_frames
    );
    let pcie_md_col = if report.results.iter().any(|r| r.present_p50_ms.is_some()) {
        "PCIe(+GL) P50/P99 (ms)"
    } else {
        "PCIe P50/P99 (ms)"
    };
    let _ = writeln!(
        md,
        "| Platform | Codec | Resolution | Scenario | Backend | {pcie_md_col} | Zero-Copy Core P50/P99 (ms) | GL Present P50/P99 (ms) | Zero-Copy Total P50/P99 (ms) | GPU Kernel P50/P99 (ms) | Speedup vs PCIe | 60fps Mbps | Bit-Exact |"
    );
    let _ = writeln!(
        md,
        "| :--- | :--- | :--- | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |"
    );
    for r in &report.results {
        let prs = match (r.present_p50_ms, r.present_p99_ms) {
            (Some(a), Some(b)) => format!("{a:.3} / {b:.3}"),
            _ => "-".to_string(),
        };
        let exact = match r.gl_tex_bit_exact {
            Some(gl) => format!(
                "VRAM={} / GL={}",
                if r.bit_exact { "YES" } else { "NO" },
                if gl { "YES" } else { "NO" }
            ),
            None => {
                if r.bit_exact {
                    "YES (0)".to_string()
                } else {
                    format!("NO ({})", r.max_channel_err)
                }
            }
        };
        let _ = writeln!(
            md,
            "| `{}` | `{}` | `{}x{}` | `{}` | `{}` | {:.3} / {:.3} | {:.3} / {:.3} | {} | {:.3} / {:.3} | {:.3} / {:.3} | {:.2}x | {:.1} | {} |",
            r.platform,
            r.codec,
            r.width,
            r.height,
            r.scenario,
            r.backend,
            r.pcie_p50_ms,
            r.pcie_p99_ms,
            r.zc_stage_p50_ms,
            r.zc_stage_p99_ms,
            prs,
            r.zc_total_p50_ms,
            r.zc_total_p99_ms,
            r.gpu_kernel_p50_ms,
            r.gpu_kernel_p99_ms,
            r.speedup_vs_pcie,
            r.bitrate_60fps_mbps,
            exact
        );
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_lossy_hybrid_entry() -> BenchLosslessEntry {
        BenchLosslessEntry {
            codec: "cuda_ptx_hybrid_tile".to_string(),
            fidelity_class: "hybrid_text_lossless".to_string(),
            scenario: "mixed_desktop".to_string(),
            width: 2560,
            height: 1440,
            frames: 60,
            decode_backend: "cuda-ptx-hybrid".to_string(),
            decoded_pix_fmt: "bgra32".to_string(),
            enc_p50_ms: 5.5,
            enc_p95_ms: 7.0,
            enc_p99_ms: 8.1,
            dec_p50_ms: 4.5,
            dec_p95_ms: 6.0,
            dec_p99_ms: 7.2,
            total_p50_ms: 10.2,
            total_p99_ms: 15.6,
            gpu_enc_p50_ms: Some(1.01),
            gpu_enc_p99_ms: Some(2.57),
            gpu_dec_p50_ms: Some(0.05),
            gpu_dec_p99_ms: Some(1.08),
            gpu_total_p50_ms: Some(1.06),
            gpu_total_p99_ms: Some(2.91),
            enc_mpix_s: 670.0,
            dec_mpix_s: 819.0,
            keyframe_bytes: Some(98_304),
            avg_frame_bytes: 958_958.0,
            p95_frame_bytes: 970_000,
            compression_ratio: 11.5,
            bpp: 2.081,
            bitrate_60fps_mbps: 460.3,
            lan_1g_tx_ms: 8.16,
            lan_2_5g_tx_ms: 3.26,
            bit_exact: false,
            mae: 4.12,
            max_channel_err: 170,
            psnr_rgb_db: 40.36,
            ssim_luma: 0.992,
            stroke_retention: 1.0,
            pareto_lossless: false,
            pareto_overall: true,
            quic_loopback: None,
        }
    }

    #[test]
    fn arg_parsers_handle_aliases_and_reject_invalid_inputs() {
        assert_eq!(
            parse_resolutions_arg("1080p, 1440p, 1920x1080").unwrap(),
            vec![(1920, 1080), (2560, 1440)]
        );
        assert!(parse_resolutions_arg("100x100").is_err());
        assert_eq!(parse_scenarios_arg("all").unwrap().len(), 4);
        assert!(parse_scenarios_arg("bogus").is_err());
        assert_eq!(parse_codecs_arg("all").unwrap().len(), 8);
        assert_eq!(
            parse_codecs_arg("cq18,cuda,hybrid").unwrap(),
            vec![
                ContenderId::HevcNvencCq18,
                ContenderId::CudaPtxTile,
                ContenderId::CudaHybridTile
            ]
        );
        assert!(parse_codecs_arg("unknown_codec").is_err());
    }

    #[test]
    fn zero_copy_selection_and_speedup_helpers_are_honest() {
        assert_eq!(
            select_zero_copy_codecs(&ContenderId::ALL, true),
            vec![
                ContenderId::HevcNvencCq18,
                ContenderId::CudaPtxTile,
                ContenderId::CudaHybridTile
            ]
        );
        assert_eq!(
            select_zero_copy_codecs(&ContenderId::ALL, false),
            vec![ContenderId::CudaPtxTile, ContenderId::CudaHybridTile]
        );
        assert_eq!(
            select_zero_copy_codecs(&[ContenderId::RustDirtyTile], true),
            vec![
                ContenderId::HevcNvencCq18,
                ContenderId::CudaPtxTile,
                ContenderId::CudaHybridTile
            ]
        );
        assert!((compute_zero_copy_speedup(5.0, 1.25) - 4.0).abs() < 1e-9);
        assert_eq!(compute_zero_copy_speedup(5.0, 0.0), 0.0);
    }

    #[test]
    fn markdown_report_preserves_parent_lossiness_and_kernel_only_boundaries() {
        let report = BenchLosslessReport {
            version: "1.7.0".to_string(),
            frames_per_case: 60,
            warmup_frames: 5,
            quic_loopback_enabled: false,
            results: vec![sample_lossy_hybrid_entry()],
            skipped: Vec::new(),
        };
        let md = render_markdown_report(&report);
        assert!(md.contains("`kernel_only (excl. bitstream PCIe)`"));
        assert!(!md.contains("`gpu_zero_copy`"));
        let sub_line = md
            .lines()
            .find(|l| l.contains("cuda_ptx_vram_only"))
            .expect("cuda_ptx_vram_only row present");
        assert!(sub_line.contains("no (170)"), "sub-row must inherit parent error: {sub_line}");
        assert!(!sub_line.contains("YES (0)"), "lossy sub-row must never print YES (0): {sub_line}");
        assert!(sub_line.contains("1.060 / 2.910"), "sub-row must use per-frame gpu_total_p50/p99: {sub_line}");
        assert!(md.contains("| 98304 |"), "main row must report Frame 0 keyframe bytes");
    }
}
