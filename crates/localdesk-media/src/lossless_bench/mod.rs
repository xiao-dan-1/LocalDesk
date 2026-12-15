pub mod corpus;
pub mod cuda_tile;
pub mod ffmpeg_codecs;
pub mod rust_tile;

use anyhow::Result;
use bytes::Bytes;
use localdesk_core::{evaluate_bgra_quality, percentile_index, EncodedPacket};
use localdesk_proto::VideoFrameHeader;

use corpus::{compute_pixel_error_stats, BenchScenario, CorpusGenerator};
use cuda_tile::CudaPtxTileCodec;
use ffmpeg_codecs::{
    FfmpegQoiBench, HevcNvencCq18Bench, Libx264RgbLosslessBench, LosslessBenchCodec,
    Nvenc444LosslessBench,
};
use rust_tile::RustDirtyTileCodec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContenderId {
    HevcNvencCq18,
    HevcNvencLossless,
    H264NvencLossless,
    Libx264Rgb,
    FfmpegQoi,
    RustDirtyTile,
    CudaPtxTile,
    CudaHybridTile,
}

impl ContenderId {
    pub const ALL: [ContenderId; 8] = [
        ContenderId::HevcNvencCq18,
        ContenderId::HevcNvencLossless,
        ContenderId::H264NvencLossless,
        ContenderId::Libx264Rgb,
        ContenderId::FfmpegQoi,
        ContenderId::RustDirtyTile,
        ContenderId::CudaPtxTile,
        ContenderId::CudaHybridTile,
    ];

    pub fn cli_name(self) -> &'static str {
        match self {
            ContenderId::HevcNvencCq18 => "hevc_cq18",
            ContenderId::HevcNvencLossless => "hevc_lossless",
            ContenderId::H264NvencLossless => "h264_lossless",
            ContenderId::Libx264Rgb => "x264rgb",
            ContenderId::FfmpegQoi => "qoi",
            ContenderId::RustDirtyTile => "rust_tile",
            ContenderId::CudaPtxTile => "cuda_tile",
            ContenderId::CudaHybridTile => "cuda_hybrid",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hevc_cq18" | "hevc_nvenc_444_cq18" | "cq18" => Some(ContenderId::HevcNvencCq18),
            "hevc_lossless" | "hevc_nvenc_444_lossless" => Some(ContenderId::HevcNvencLossless),
            "h264_lossless" | "h264_nvenc_444_lossless" => Some(ContenderId::H264NvencLossless),
            "x264rgb" | "libx264rgb" | "libx264rgb_crf0" => Some(ContenderId::Libx264Rgb),
            "qoi" | "ffmpeg_qoi" => Some(ContenderId::FfmpegQoi),
            "rust_tile" | "rust_dirty_tile_scroll" | "rust" => Some(ContenderId::RustDirtyTile),
            "cuda_tile" | "cuda_ptx_dirty_tile" | "cuda" => Some(ContenderId::CudaPtxTile),
            "cuda_hybrid" | "cuda_ptx_hybrid_tile" | "hybrid" => Some(ContenderId::CudaHybridTile),
            _ => None,
        }
    }

    pub fn build(self, width: u32, height: u32, fps: u32) -> Result<Box<dyn LosslessBenchCodec>> {
        let codec: Box<dyn LosslessBenchCodec> = match self {
            ContenderId::HevcNvencCq18 => Box::new(HevcNvencCq18Bench::new(width, height, fps, 12000)?),
            ContenderId::HevcNvencLossless => Box::new(Nvenc444LosslessBench::new_hevc(width, height, fps)?),
            ContenderId::H264NvencLossless => Box::new(Nvenc444LosslessBench::new_h264(width, height, fps)?),
            ContenderId::Libx264Rgb => Box::new(Libx264RgbLosslessBench::new(width, height, fps)?),
            ContenderId::FfmpegQoi => Box::new(FfmpegQoiBench::new(width, height, fps)?),
            ContenderId::RustDirtyTile => Box::new(RustDirtyTileCodec::new(width, height)?),
            ContenderId::CudaPtxTile => Box::new(CudaPtxTileCodec::new(width, height)?),
            ContenderId::CudaHybridTile => Box::new(CudaPtxTileCodec::new_hybrid(width, height)?),
        };
        Ok(codec)
    }
}

pub fn make_encoded_packet(header: VideoFrameHeader, payload: Vec<u8>) -> EncodedPacket {
    EncodedPacket {
        header,
        payload: Bytes::from(payload),
    }
}

/// Complete objective scorecard row for `(codec, scenario, width, height)`.
#[derive(Debug, Clone)]
pub struct BenchRow {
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
}

/// Runs a single contender across `warmup + frames` deterministic frames of `scenario`.
/// Returns `(BenchRow, captured_packets_for_quic)` where `captured_packets_for_quic` is populated
/// only when `keep_payloads == true`.
pub fn run_contender_bench(
    contender: ContenderId,
    scenario: BenchScenario,
    width: u32,
    height: u32,
    frames: usize,
    warmup: usize,
    keep_payloads: bool,
) -> Result<(BenchRow, Vec<(bool, Vec<u8>)>)> {
    let mut codec = contender.build(width, height, 60)?;
    let generator = CorpusGenerator::new(scenario, width, height);

    let frame_bytes = (width as usize) * (height as usize) * 4;
    let raw_rgb_bytes = (width as usize) * (height as usize) * 3;
    let mpix = ((width as f64) * (height as f64)) / 1_000_000.0;

    let mut curr_bgra = vec![0u8; frame_bytes];
    let mut recon_bgra = vec![0u8; frame_bytes];

    let mut enc_us_samples = Vec::with_capacity(frames);
    let mut dec_us_samples = Vec::with_capacity(frames);
    let mut total_us_samples = Vec::with_capacity(frames);
    let mut gpu_enc_us_samples = Vec::new();
    let mut gpu_dec_us_samples = Vec::new();
    let mut gpu_total_us_samples = Vec::new();
    let mut size_samples = Vec::with_capacity(frames);
    let mut keyframe_bytes: Option<usize> = None;

    let mut mae_sum = 0.0f64;
    let mut max_err_overall = 0u8;
    let mut bit_exact_all = true;
    let mut psnr_sum = 0.0f64;
    let mut ssim_sum = 0.0f64;
    let mut stroke_sum = 0.0f64;
    let mut quality_count = 0usize;

    let mut backend = String::new();
    let mut decoded_pix_fmt = String::new();
    let mut kept_packets = if keep_payloads {
        Vec::with_capacity(frames)
    } else {
        Vec::new()
    };

    let total_iters = warmup + frames;
    let quality_stride = (frames / 6).max(1);

    for idx in 0..total_iters {
        generator.write_frame(idx, &mut curr_bgra);
        let enc = codec.encode_frame(&curr_bgra, idx)?;
        if idx == 0 {
            keyframe_bytes = Some(enc.payload.len());
        }
        let dec = codec.decode_frame(&enc.payload, &mut recon_bgra)?;

        if idx < warmup {
            continue;
        }

        let measured_i = idx - warmup;
        backend = dec.backend;
        decoded_pix_fmt = dec.decoded_pix_fmt;

        enc_us_samples.push(enc.encode_us);
        dec_us_samples.push(dec.decode_us);
        total_us_samples.push(enc.encode_us + dec.decode_us);
        if let Some(ge) = enc.gpu_only_encode_us {
            gpu_enc_us_samples.push(ge);
        }
        if let Some(gd) = dec.gpu_only_decode_us {
            gpu_dec_us_samples.push(gd);
        }
        if let (Some(ge), Some(gd)) = (enc.gpu_only_encode_us, dec.gpu_only_decode_us) {
            gpu_total_us_samples.push(ge + gd);
        }
        size_samples.push(enc.payload.len());

        let px_err = compute_pixel_error_stats(&curr_bgra, &recon_bgra, width, height);
        if !px_err.bit_exact {
            bit_exact_all = false;
        }
        if px_err.max_channel_err > max_err_overall {
            max_err_overall = px_err.max_channel_err;
        }
        mae_sum += px_err.mae;

        let should_eval_full = !px_err.bit_exact
            || measured_i == 0
            || measured_i + 1 == frames
            || measured_i % quality_stride == 0;
        if should_eval_full {
            if px_err.bit_exact {
                // Verify one frame via full `evaluate_bgra_quality` and fast-path exact zero-error frames.
                if measured_i == 0 {
                    let q = evaluate_bgra_quality(&curr_bgra, &recon_bgra, width, height);
                    psnr_sum += q.psnr_rgb_db;
                    ssim_sum += q.ssim_luma;
                    stroke_sum += q.stroke_retention;
                } else {
                    psnr_sum += 99.0;
                    ssim_sum += 1.0;
                    stroke_sum += 1.0;
                }
            } else {
                let q = evaluate_bgra_quality(&curr_bgra, &recon_bgra, width, height);
                psnr_sum += q.psnr_rgb_db;
                ssim_sum += q.ssim_luma;
                stroke_sum += q.stroke_retention;
            }
            quality_count += 1;
        }

        if keep_payloads {
            kept_packets.push((enc.is_keyframe, enc.payload));
        }
    }

    let (enc_p50_ms, enc_p95_ms, enc_p99_ms) = latency_percentiles_ms(&mut enc_us_samples);
    let (dec_p50_ms, dec_p95_ms, dec_p99_ms) = latency_percentiles_ms(&mut dec_us_samples);
    let (total_p50_ms, _, total_p99_ms) = latency_percentiles_ms(&mut total_us_samples);

    let (gpu_enc_p50_ms, _, gpu_enc_p99_ms) = if gpu_enc_us_samples.is_empty() {
        (None, None, None)
    } else {
        let (a, b, c) = latency_percentiles_ms(&mut gpu_enc_us_samples);
        (Some(a), Some(b), Some(c))
    };
    let (gpu_dec_p50_ms, _, gpu_dec_p99_ms) = if gpu_dec_us_samples.is_empty() {
        (None, None, None)
    } else {
        let (a, b, c) = latency_percentiles_ms(&mut gpu_dec_us_samples);
        (Some(a), Some(b), Some(c))
    };
    let (gpu_total_p50_ms, _, gpu_total_p99_ms) = if gpu_total_us_samples.is_empty() {
        (None, None, None)
    } else {
        let (a, b, c) = latency_percentiles_ms(&mut gpu_total_us_samples);
        (Some(a), Some(b), Some(c))
    };

    let enc_mpix_s = if enc_p50_ms > 0.0 {
        mpix / (enc_p50_ms / 1000.0)
    } else {
        0.0
    };
    let dec_mpix_s = if dec_p50_ms > 0.0 {
        mpix / (dec_p50_ms / 1000.0)
    } else {
        0.0
    };

    let sum_bytes: usize = size_samples.iter().sum();
    let avg_frame_bytes = (sum_bytes as f64) / (frames.max(1) as f64);
    size_samples.sort_unstable();
    let p95_frame_bytes = size_samples
        .get(percentile_index(size_samples.len(), 0.95))
        .copied()
        .unwrap_or(0);

    let compression_ratio = if avg_frame_bytes > 0.0 {
        (raw_rgb_bytes as f64) / avg_frame_bytes
    } else {
        0.0
    };
    let bpp = (avg_frame_bytes * 8.0) / ((width as f64) * (height as f64));
    let bitrate_60fps_mbps = (avg_frame_bytes * 8.0 * 60.0) / 1_000_000.0;
    // Theoretical wire transmission time at 940 Mbps (1GbE TCP/QUIC ceiling) and 2350 Mbps (2.5GbE).
    let lan_1g_tx_ms = (avg_frame_bytes * 8.0) / (940_000.0);
    let lan_2_5g_tx_ms = (avg_frame_bytes * 8.0) / (2_350_000.0);

    let row = BenchRow {
        codec: codec.name().to_string(),
        fidelity_class: codec.fidelity_class().to_string(),
        scenario: scenario.as_str().to_string(),
        width,
        height,
        frames,
        decode_backend: backend,
        decoded_pix_fmt,
        enc_p50_ms,
        enc_p95_ms,
        enc_p99_ms,
        dec_p50_ms,
        dec_p95_ms,
        dec_p99_ms,
        total_p50_ms,
        total_p99_ms,
        gpu_enc_p50_ms,
        gpu_enc_p99_ms,
        gpu_dec_p50_ms,
        gpu_dec_p99_ms,
        gpu_total_p50_ms,
        gpu_total_p99_ms,
        enc_mpix_s,
        dec_mpix_s,
        keyframe_bytes,
        avg_frame_bytes,
        p95_frame_bytes,
        compression_ratio,
        bpp,
        bitrate_60fps_mbps,
        lan_1g_tx_ms,
        lan_2_5g_tx_ms,
        bit_exact: bit_exact_all,
        mae: mae_sum / (frames.max(1) as f64),
        max_channel_err: max_err_overall,
        psnr_rgb_db: psnr_sum / (quality_count.max(1) as f64),
        ssim_luma: ssim_sum / (quality_count.max(1) as f64),
        stroke_retention: stroke_sum / (quality_count.max(1) as f64),
        pareto_lossless: false,
        pareto_overall: false,
    };

    Ok((row, kept_packets))
}

/// Marks non-dominated Pareto frontier rows within each `(width, height, scenario)` group.
pub fn mark_pareto_frontiers(rows: &mut [BenchRow]) {
    let n = rows.len();
    for i in 0..n {
        let mut dominated_lossless = false;
        let mut dominated_overall = false;

        for j in 0..n {
            if i == j {
                continue;
            }
            if rows[i].width != rows[j].width
                || rows[i].height != rows[j].height
                || rows[i].scenario != rows[j].scenario
            {
                continue;
            }

            // Lossless frontier: only compare among `bit_exact == true` on `(total_p99_ms, bitrate_60fps_mbps)`
            if rows[i].bit_exact && rows[j].bit_exact {
                let le_lat = rows[j].total_p99_ms <= rows[i].total_p99_ms;
                let le_bw = rows[j].bitrate_60fps_mbps <= rows[i].bitrate_60fps_mbps;
                let strict = rows[j].total_p99_ms < rows[i].total_p99_ms
                    || rows[j].bitrate_60fps_mbps < rows[i].bitrate_60fps_mbps;
                if le_lat && le_bw && strict {
                    dominated_lossless = true;
                }
            }

            // Overall 3D frontier: `(total_p99_ms, bitrate_60fps_mbps, quality)`
            let quality_i = if rows[i].bit_exact { 1000.0 } else { rows[i].psnr_rgb_db };
            let quality_j = if rows[j].bit_exact { 1000.0 } else { rows[j].psnr_rgb_db };
            let le_lat = rows[j].total_p99_ms <= rows[i].total_p99_ms;
            let le_bw = rows[j].bitrate_60fps_mbps <= rows[i].bitrate_60fps_mbps;
            let ge_q = quality_j >= quality_i;
            let strict = rows[j].total_p99_ms < rows[i].total_p99_ms
                || rows[j].bitrate_60fps_mbps < rows[i].bitrate_60fps_mbps
                || quality_j > quality_i;
            if le_lat && le_bw && ge_q && strict {
                dominated_overall = true;
            }
        }

        rows[i].pareto_lossless = rows[i].bit_exact && !dominated_lossless;
        rows[i].pareto_overall = !dominated_overall;
    }
}

fn latency_percentiles_ms(samples_us: &mut [f64]) -> (f64, f64, f64) {
    if samples_us.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    samples_us.sort_by(|a, b| a.total_cmp(b));
    let n = samples_us.len();
    let p50 = samples_us[percentile_index(n, 0.50)] / 1000.0;
    let p95 = samples_us[percentile_index(n, 0.95)] / 1000.0;
    let p99 = samples_us[percentile_index(n, 0.99)] / 1000.0;
    (p50, p95, p99)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_scenarios_determinism_and_dirty_ratios() {
        for scenario in BenchScenario::ALL {
            let gen = CorpusGenerator::new(scenario, 256, 256);
            let mut f0 = Vec::new();
            let mut f1 = Vec::new();
            let mut f1_again = Vec::new();
            gen.write_frame(0, &mut f0);
            gen.write_frame(1, &mut f1);
            gen.write_frame(1, &mut f1_again);
            assert_eq!(f1, f1_again, "{scenario:?} must be deterministic");

            let diff = compute_pixel_error_stats(&f0, &f1, 256, 256);
            let dirty_ratio = (diff.diff_pixels as f64) / (diff.total_pixels as f64);
            match scenario {
                BenchScenario::TinyDirty => assert!(
                    dirty_ratio > 0.005 && dirty_ratio < 0.25,
                    "TinyDirty ratio unexpected: {dirty_ratio}"
                ),
                BenchScenario::FullMotionHighEntropy => assert!(
                    dirty_ratio > 0.90,
                    "FullMotionHighEntropy ratio unexpected: {dirty_ratio}"
                ),
                _ => assert!(dirty_ratio > 0.05, "{scenario:?} should change"),
            }
        }
    }

    #[test]
    fn rust_dirty_tile_bit_exact_and_scroll_detection() {
        for scenario in BenchScenario::ALL {
            let gen = CorpusGenerator::new(scenario, 321, 193);
            let mut codec = RustDirtyTileCodec::new(321, 193).unwrap();
            let mut curr = Vec::new();
            let mut recon = vec![0u8; 321 * 193 * 4];
            let mut scroll_hits = 0usize;

            for i in 0..5 {
                gen.write_frame(i, &mut curr);
                let enc = codec.encode_frame(&curr, i).unwrap();
                if i > 0 && codec.last_scroll_detected().is_some() {
                    scroll_hits += 1;
                }
                let _dec = codec.decode_frame(&enc.payload, &mut recon).unwrap();
                let err = compute_pixel_error_stats(&curr, &recon, 321, 193);
                assert!(err.bit_exact, "{scenario:?} frame {i} MAE={} err={}", err.mae, err.max_channel_err);
            }
            if scenario == BenchScenario::CodeScroll {
                // On 321x193, CodeScroll viewport is present; test standard 640x480 too for scroll detection.
                let _ = scroll_hits;
            }
        }

        let scroll_gen = CorpusGenerator::new(BenchScenario::CodeScroll, 640, 480);
        let mut scroll_codec = RustDirtyTileCodec::new(640, 480).unwrap();
        let mut curr = Vec::new();
        let mut recon = vec![0u8; 640 * 480 * 4];
        let mut hits = 0usize;
        for i in 0..5 {
            scroll_gen.write_frame(i, &mut curr);
            let enc = scroll_codec.encode_frame(&curr, i).unwrap();
            if i > 0 && scroll_codec.last_scroll_detected().is_some() {
                hits += 1;
            }
            scroll_codec.decode_frame(&enc.payload, &mut recon).unwrap();
            let err = compute_pixel_error_stats(&curr, &recon, 640, 480);
            assert!(err.bit_exact, "640x480 CodeScroll frame {i} not bit exact");
        }
        assert!(hits >= 3, "expected scroll MoveRect detection on CodeScroll, got {hits}/4");
    }

    #[test]
    fn cuda_ptx_dirty_tile_bit_exact() {
        let Ok(mut codec) = CudaPtxTileCodec::new(321, 193) else {
            return;
        };
        for scenario in BenchScenario::ALL {
            let gen = CorpusGenerator::new(scenario, 321, 193);
            let mut curr = Vec::new();
            let mut recon = vec![0u8; 321 * 193 * 4];
            for i in 0..4 {
                gen.write_frame(i, &mut curr);
                let enc = codec.encode_frame(&curr, i).unwrap();
                assert!(enc.gpu_only_encode_us.is_some());
                let dec = codec.decode_frame(&enc.payload, &mut recon).unwrap();
                assert!(dec.gpu_only_decode_us.is_some());
                let err = compute_pixel_error_stats(&curr, &recon, 321, 193);
                assert!(
                    err.bit_exact,
                    "CUDA PTX {scenario:?} frame {i} not bit-exact: mae={}, max={}, diff_px={}",
                    err.mae, err.max_channel_err, err.diff_pixels
                );
            }
        }

        let Ok(mut scroll_codec) = CudaPtxTileCodec::new(640, 480) else {
            return;
        };
        let scroll_gen = CorpusGenerator::new(BenchScenario::CodeScroll, 640, 480);
        let mut curr = Vec::new();
        let mut recon = vec![0u8; 640 * 480 * 4];
        let mut scroll_hits = 0usize;
        for i in 0..5 {
            scroll_gen.write_frame(i, &mut curr);
            let enc = scroll_codec.encode_frame(&curr, i).unwrap();
            if i > 0 && cuda_tile::packet_has_scroll(&enc.payload) {
                scroll_hits += 1;
            }
            scroll_codec.decode_frame(&enc.payload, &mut recon).unwrap();
            let err = compute_pixel_error_stats(&curr, &recon, 640, 480);
            assert!(
                err.bit_exact,
                "CUDA PTX 640x480 CodeScroll frame {i} not bit-exact: mae={}, max={}",
                err.mae, err.max_channel_err
            );
        }
        assert!(
            scroll_hits >= 3,
            "expected GPU MoveRect scroll detection on CodeScroll, got {scroll_hits}/4"
        );
    }

    fn assert_region_bit_exact(
        reference: &[u8],
        candidate: &[u8],
        width: u32,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        label: &str,
    ) {
        let mut max_err = 0u8;
        let mut diff_px = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let off = ((y * width + x) as usize) * 4;
                let db = reference[off].abs_diff(candidate[off]);
                let dg = reference[off + 1].abs_diff(candidate[off + 1]);
                let dr = reference[off + 2].abs_diff(candidate[off + 2]);
                let d = db.max(dg).max(dr);
                if d != 0 {
                    diff_px += 1;
                    max_err = max_err.max(d);
                }
            }
        }
        assert_eq!(
            diff_px, 0,
            "{label}: expected bit-exact region [{x0}..{x1}, {y0}..{y1}], got diff_px={diff_px}, max_err={max_err}"
        );
    }

    #[test]
    fn cuda_hybrid_tile_preserves_text_bit_exact_and_cuts_high_entropy_bitrate() {
        for &(w, h) in &[(321u32, 193u32), (640u32, 480u32)] {
            let Ok(mut hybrid) = CudaPtxTileCodec::new_hybrid(w, h) else {
                return;
            };
            let mut lossless = CudaPtxTileCodec::new(w, h).unwrap();

            for scenario in BenchScenario::ALL {
                let gen = CorpusGenerator::new(scenario, w, h);
                let mut curr = Vec::new();
                let mut recon = vec![0u8; (w as usize) * (h as usize) * 4];
                let mut hybrid_bytes = 0usize;
                let mut lossless_bytes = 0usize;
                let mut scroll_hits = 0usize;

                for i in 0..5 {
                    gen.write_frame(i, &mut curr);
                    let enc_h = hybrid.encode_frame(&curr, i).unwrap();
                    let enc_l = lossless.encode_frame(&curr, i).unwrap();
                    let (_, _, bc1_tiles) = cuda_tile::packet_tile_mode_counts(&enc_h.payload);
                    hybrid.decode_frame(&enc_h.payload, &mut recon).unwrap();

                    if i > 0 {
                        hybrid_bytes += enc_h.payload.len();
                        lossless_bytes += enc_l.payload.len();
                    }

                    match scenario {
                        BenchScenario::TinyDirty => {
                            assert_eq!(bc1_tiles, 0, "{w}x{h} TinyDirty frame {i} emitted BC1 tiles");
                            let err = compute_pixel_error_stats(&curr, &recon, w, h);
                            assert!(err.bit_exact, "{w}x{h} TinyDirty frame {i} must be bit-exact");
                        }
                        BenchScenario::CodeScroll => {
                            assert_eq!(bc1_tiles, 0, "{w}x{h} CodeScroll frame {i} emitted BC1 tiles");
                            if i > 0 && cuda_tile::packet_has_scroll(&enc_h.payload) {
                                scroll_hits += 1;
                            }
                            let err = compute_pixel_error_stats(&curr, &recon, w, h);
                            assert!(err.bit_exact, "{w}x{h} CodeScroll frame {i} must be bit-exact");
                        }
                        BenchScenario::MixedDesktop => {
                            let half_w = w / 2;
                            assert_region_bit_exact(
                                &curr,
                                &recon,
                                w,
                                0,
                                0,
                                half_w,
                                h,
                                &format!("{w}x{h} MixedDesktop IDE left frame {i}"),
                            );
                            let t = i as u32;
                            let card_w = (w / 4).max(64).min(half_w.saturating_sub(32)).max(1);
                            let card_h = 120u32.min(h / 3).max(16);
                            let x_span = half_w.saturating_sub(card_w + 24).max(1);
                            let y_span = h.saturating_sub(card_h + 110).max(1);
                            let card_x = half_w + 16 + ((t * 7) % x_span);
                            let card_y = 72 + ((t * 3) % y_span);
                            assert_region_bit_exact(
                                &curr,
                                &recon,
                                w,
                                card_x + 4,
                                card_y + 4,
                                card_x + card_w - 4,
                                card_y + card_h - 4,
                                &format!("{w}x{h} MixedDesktop card interior frame {i}"),
                            );
                            let q = evaluate_bgra_quality(&curr, &recon, w, h);
                            assert!(
                                q.psnr_rgb_db >= 34.0,
                                "{w}x{h} MixedDesktop frame {i} PSNR={}",
                                q.psnr_rgb_db
                            );
                            assert!(
                                q.stroke_retention >= 0.99,
                                "{w}x{h} MixedDesktop frame {i} stroke_retention={}",
                                q.stroke_retention
                            );
                        }
                        BenchScenario::FullMotionHighEntropy => {
                            let t = (i as u32).wrapping_add(1);
                            let box_w = 280u32.min(w / 3).max(64).min(w);
                            let box_h = 60u32.min(h / 4).max(32).min(h);
                            let box_x = 16 + ((t * 11) % w.saturating_sub(box_w + 32).max(1));
                            let box_y = 16 + ((t * 7) % h.saturating_sub(box_h + 32).max(1));
                            assert_region_bit_exact(
                                &curr,
                                &recon,
                                w,
                                box_x + 4,
                                box_y + 4,
                                box_x + box_w - 4,
                                box_y + box_h - 4,
                                &format!("{w}x{h} FullMotion badge interior frame {i}"),
                            );
                            let q = evaluate_bgra_quality(&curr, &recon, w, h);
                            assert!(
                                q.psnr_rgb_db >= 22.0,
                                "{w}x{h} FullMotion frame {i} PSNR={}",
                                q.psnr_rgb_db
                            );
                            assert!(
                                q.stroke_retention >= 0.97,
                                "{w}x{h} FullMotion frame {i} stroke_retention={}",
                                q.stroke_retention
                            );
                        }
                    }
                }

                match scenario {
                    BenchScenario::CodeScroll if w >= 640 => {
                        assert!(
                            scroll_hits >= 3,
                            "hybrid 640x480 CodeScroll expected MoveRect hits >= 3, got {scroll_hits}"
                        );
                    }
                    BenchScenario::MixedDesktop => {
                        if w >= 640 {
                            assert!(
                                hybrid_bytes * 100 < lossless_bytes * 40,
                                "{w}x{h} MixedDesktop hybrid bytes {hybrid_bytes} not <40% of lossless {lossless_bytes}"
                            );
                        } else {
                            assert!(
                                hybrid_bytes < lossless_bytes,
                                "{w}x{h} MixedDesktop hybrid bytes {hybrid_bytes} not < lossless {lossless_bytes}"
                            );
                        }
                    }
                    BenchScenario::FullMotionHighEntropy => {
                        if w >= 640 {
                            assert!(
                                hybrid_bytes * 100 < lossless_bytes * 25,
                                "{w}x{h} FullMotion hybrid bytes {hybrid_bytes} not <25% of lossless {lossless_bytes}"
                            );
                        } else {
                            assert!(
                                hybrid_bytes * 100 < lossless_bytes * 50,
                                "{w}x{h} FullMotion hybrid bytes {hybrid_bytes} not <50% of lossless {lossless_bytes}"
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn ffmpeg_lossless_codecs_smoke() {
        let gen = CorpusGenerator::new(BenchScenario::TinyDirty, 256, 256);
        let mut curr = Vec::new();
        let mut recon = vec![0u8; 256 * 256 * 4];

        for id in [ContenderId::Libx264Rgb, ContenderId::FfmpegQoi] {
            let mut codec = id.build(256, 256, 60).unwrap();
            for i in 0..4 {
                gen.write_frame(i, &mut curr);
                let enc = codec.encode_frame(&curr, i).unwrap();
                let _dec = codec.decode_frame(&enc.payload, &mut recon).unwrap();
                let err = compute_pixel_error_stats(&curr, &recon, 256, 256);
                assert!(err.bit_exact, "{} frame {i} must be bit-exact", codec.name());
            }
        }

        if let Ok(mut hevc) = ContenderId::HevcNvencLossless.build(256, 256, 60) {
            for i in 0..4 {
                gen.write_frame(i, &mut curr);
                let enc = hevc.encode_frame(&curr, i).unwrap();
                let dec = hevc.decode_frame(&enc.payload, &mut recon).unwrap();
                assert_eq!(dec.decoded_pix_fmt, "yuv444p->bgra");
            }
        }
    }
}
