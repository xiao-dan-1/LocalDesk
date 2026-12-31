use super::backend::{BackendChoice, FfmpegEncoderKind};
use super::csc::{yuv444p_row_to_bgra_scalar, yuv444p_to_bgra_bt601, YuvPlane};
use super::decoder_fixture::{software, HardwareDecoders, TestDecoder};
use super::ffmpeg_encoder::{periodic_gop_frames, EncoderOpenSpec};
use super::ffmpeg_input::shared_bgra_frame;
use super::*;
use anyhow::{bail, Context, Result};
use bytes::{Bytes, BytesMut};
use localdesk_core::GpuRawFrame;
use localdesk_core::{CapturedFrame, EncodedPacket, RawFrame, VideoDecoder, VideoEncoder};
use localdesk_core::{ScreenCapturer, SyntheticCapturer};
use localdesk_proto::{
    is_valid_png_header, unix_now_us, ChromaFormat, FrameTimestamps, PixelFormat, VideoCodec,
    VideoFrameHeader,
};
use rsmpeg::avcodec::AVPacket;
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use std::slice;
use std::sync::Arc;
use std::time::Instant;

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run in isolation with CUDA_VISIBLE_DEVICES=-1"]
fn auto_without_cuda_uses_software() -> Result<()> {
    assert_eq!(std::env::var("CUDA_VISIBLE_DEVICES")?, "-1");
    let mut enc = DesktopEncoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 320,
        height: 180,
        fps: 60,
        bitrate_kbps: 2000,
        preference: EncoderPreference::Auto,
        chroma: ChromaFormat::Yuv444,
    })?;
    assert_eq!(enc.name(), "libx264");
    assert!(!enc.supports_idr_free_reconfig());
    let frame = RawFrame {
        width: 320,
        height: 180,
        stride: 1280,
        seq: 0,
        capture_us: 0,
        format: PixelFormat::Bgra,
        data: vec![0; 320 * 180 * 4],
        dirty_rects: Vec::new(),
    };
    assert!(enc.encode(&frame, false)?.header.is_keyframe);
    Ok(())
}

#[test]
fn backend_names_match_runtime_capabilities() {
    use FfmpegEncoderKind::{Nvenc, X264};
    for kind in [Nvenc(VideoCodec::H264), Nvenc(VideoCodec::Hevc), X264] {
        assert_eq!(kind.backend(), CodecBackend::from_encoder_name(kind.name()));
    }
    for codec in ["h264", "hevc"] {
        let native = CodecBackend::from_encoder_name(&format!("native_{codec}_nvenc"));
        assert!(native.is_native() && native.is_hardware());
        for api in ["nvenc", "vaapi", "amf", "qsv", "videotoolbox"] {
            let enc = CodecBackend::from_encoder_name(&format!("{codec}_{api}"));
            assert!(enc.is_hardware() && !enc.is_native());
        }
        for api in ["cuda", "d3d11va", "vaapi", "videotoolbox", "qsv"] {
            let dec = CodecBackend::from_decoder_name(&format!("{codec}-{api}"));
            assert!(dec.is_hardware() && !dec.is_native());
        }
        assert_eq!(
            CodecBackend::from_decoder_name(&format!("{codec}-sw")),
            CodecBackend::Software
        );
    }
    for sw in ["libx264", "libx265"] {
        assert_eq!(CodecBackend::from_encoder_name(sw), CodecBackend::Software);
    }
    for name in ["unknown", "", "not_nvenc", "libx265-cuda"] {
        assert_eq!(
            CodecBackend::from_encoder_name(name),
            CodecBackend::Unavailable
        );
        assert_eq!(
            CodecBackend::from_decoder_name(name),
            CodecBackend::Unavailable
        );
    }
}

#[test]
fn nvenc_backend_choices() {
    for (input, expected) in [
        ("", BackendChoice::Auto),
        ("auto", BackendChoice::Auto),
        (" Native ", BackendChoice::Native),
        ("FFMPEG", BackendChoice::Ffmpeg),
        ("unknown", BackendChoice::Auto),
    ] {
        assert_eq!(BackendChoice::parse(input), expected);
    }
}

#[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
#[test]
#[ignore = "requires HEVC 4:4:4 NVENC/NVDEC, checks VFR 30fps and idle-to-60fps burst bounds"]
fn native_vfr_idle_burst_bounded() -> Result<()> {
    let fixture = HardwareDecoders::acquire();
    // Separate sessions: neither cold burst inherits rate-control history.
    vfr_trace(&fixture, false)?;
    vfr_trace(&fixture, true)
}

#[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
fn vfr_trace(fixture: &HardwareDecoders, dynamic_idr: bool) -> Result<()> {
    use localdesk_core::evaluate_bgra_quality;
    use std::time::Duration;

    fn draw_window(frame: &mut RawFrame, seq: usize) {
        // A 1280x720 window of Suite 8's moving tiles over the text desktop.
        let rows = frame.data.chunks_exact_mut(frame.stride as usize);
        for (y, row) in rows.take(720).enumerate() {
            let sy = y + seq * 7;
            let by = sy >> 4;
            for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().take(1280).enumerate() {
                let sx = x + seq * 11;
                let bx = sx >> 4;
                let tile = ((bx * 37) ^ (by * 73)) + seq * 3;
                pixel[0] = ((bx + by) * 29 + ((sx ^ sy) & 31)) as u8;
                pixel[1] = ((tile ^ 0x5a) + (sy & 15) * 6) as u8;
                pixel[2] = (tile + (sx & 15) * 6) as u8;
            }
        }
    }

    // Stack the three stationary quadrants, preserving every 8x8 SSIM block.
    fn static_text(bgra: &[u8]) -> Vec<u8> {
        let (rows, remainder) = bgra.as_chunks::<{ 2560 * 4 }>();
        assert!(remainder.is_empty());
        assert_eq!(rows.len(), 1440);
        let mut text = Vec::with_capacity(1280 * 2160 * 4);
        for (x, y) in [(1280, 0), (0, 720), (1280, 720)] {
            for row in &rows[y..y + 720] {
                text.extend_from_slice(&row[x * 4..(x + 1280) * 4]);
            }
        }
        text
    }

    let cfg = EncoderConfig {
        allow_intra_refresh: true,
        width: 2560,
        height: 1440,
        fps: 60,
        bitrate_kbps: 12_000,
        preference: EncoderPreference::HevcNvenc,
        chroma: ChromaFormat::Yuv444,
    };
    let mut enc = DesktopEncoder::open(cfg, BackendChoice::Native, None)?;
    assert_eq!(enc.codec(), VideoCodec::Hevc);
    assert!(enc.supports_idr_free_reconfig());
    let mut src = localdesk_core::FineTextCapturer::new(cfg.width, cfg.height);
    let mut frame = src.next_frame()?.context("missing FineText frame")?;
    let mut reference = frame.clone();
    let mut packets = Vec::new();
    let mut send = |enc: &mut DesktopEncoder, moving: bool| -> Result<usize> {
        let seq = packets.len();
        if moving {
            draw_window(&mut frame, seq);
        }
        frame.seq = seq as u64;
        frame.capture_us = unix_now_us();
        let pkt = enc.encode(&frame, false)?;
        assert_eq!(enc.backend(), CodecBackend::NativeNvenc);
        assert_eq!(pkt.header.seq, frame.seq);
        assert_eq!(annex_b_has_idr(&pkt), seq == 0, "IDR mismatch at {seq}");
        assert_eq!(pkt.header.is_keyframe, seq == 0);
        let bytes = pkt.payload.len();
        packets.push(pkt);
        Ok(bytes)
    };

    let idr = send(&mut enc, dynamic_idr)?;
    let cold = if dynamic_idr { "dynamic" } else { "static" };
    eprintln!("cold={cold} idr_bytes={idr}");
    const IDLE_FPS: u32 = 2;
    let mut window = |enc: &mut DesktopEncoder, fps: u32, frames: u32| -> Result<(f64, Vec<usize>)> {
        let start = Instant::now();
        let mut sizes = Vec::with_capacity(frames as usize);
        for i in 1..=frames {
            sizes.push(send(enc, fps != IDLE_FPS)?);
            let due = Duration::from_secs_f64(f64::from(i) / f64::from(fps));
            std::thread::sleep(due.saturating_sub(start.elapsed()));
        }
        let elapsed = start.elapsed().as_secs_f64();
        let expected = f64::from(frames) / f64::from(fps);
        assert!(elapsed <= expected * 1.05, "missed {fps} fps pacing: {elapsed:.4}s");
        let kbps = sizes.iter().sum::<usize>() as f64 * 0.008 / elapsed;
        eprintln!(
            "fps={fps} frames={frames} target={} elapsed={elapsed:.4}s kbps={kbps:.1}",
            enc.accepted_bitrate_kbps()
        );
        Ok((kbps, sizes))
    };
    // Run the rate ladder once, on the dynamic session's reference chain.
    let trace = [
        (12_000, 60),
        (12_000, 30),
        (8_400, 30),
        (4_248, 30),
        (8_400, 60),
        (4_248, 60),
        (12_000, 60),
    ];
    let steps = if dynamic_idr { &trace[..] } else { &trace[..1] };
    for (step, &(k, fps)) in steps.iter().enumerate() {
        if step != 0 {
            enc.update_rate(k)?;
        }
        assert_eq!(enc.accepted_bitrate_kbps(), k);
        if fps == 30 {
            // Only settle the 30 fps utilization sample, after both cold starts.
            window(&mut enc, 30, 60)?;
            let (kbps, _) = window(&mut enc, 30, 30)?;
            assert!((0.30..=0.75).contains(&(kbps / f64::from(k))), "{k}: {kbps}");
            continue;
        }
        let scenario = if step == 0 { cold } else { "reconfigured" };
        let limit = if k == cfg.bitrate_kbps {
            15_000.0
        } else {
            f64::from(k) * 1.45
        };
        window(&mut enc, IDLE_FPS, 3)?;
        let (first, mut sizes) = window(&mut enc, 60, 30)?;
        let (second, tail) = window(&mut enc, 60, 30)?;
        sizes.extend(tail);
        // Also check all 31 frame-aligned half-seconds. Scheduler delay must
        // never buy a larger byte budget or hide a burst across the seam.
        let peak = sizes
            .windows(30)
            .map(|w| w.iter().sum::<usize>() as f64 * 0.008 / 0.5)
            .fold(0.0, f64::max);
        eprintln!("{scenario} target={k} kbps={first:.1}/{second:.1} rolling={peak:.1}");
        assert!(
            first <= limit && second <= limit && peak <= limit,
            "{scenario} target={k} kbps={first:.1}/{second:.1} rolling={peak:.1} limit={limit}"
        );
    }
    assert!(idr <= 162_272, "{cold} IDR: {idr} bytes");
    if dynamic_idr {
        enc.update_rate(4_248)?;
        send(&mut enc, true)?;
        enc.update_rate(12_000)?;
        send(&mut enc, true)?;
    }

    let extra = if dynamic_idr {
        3 * (60 + 30) + 3 * (3 + 60) + 2
    } else {
        0
    };
    assert_eq!(packets.len(), 1 + 3 + 60 + extra);
    let mut dec = fixture.open(enc.codec())?;
    let text = static_text(&reference.data);
    if dynamic_idr {
        draw_window(&mut reference, 0);
    }
    for (i, pkt) in packets.iter().enumerate() {
        let raw = dec.decode(pkt)?;
        assert_eq!(dec.name(), "hevc-cuda");
        assert_eq!(raw.seq, pkt.header.seq);
        // P1..P3 repeat the IDR source. Include ten moving frames as well.
        if (1..=13).contains(&i) {
            if i > 3 {
                draw_window(&mut reference, i);
            }
            let bgra = raw_frame_to_bgra(&raw)?;
            let full = evaluate_bgra_quality(&reference.data, &bgra, cfg.width, cfg.height);
            let still = evaluate_bgra_quality(&text, &static_text(&bgra), 1280, 2160);
            eprintln!(
                "{cold} P{i} full={:.3}/{:.6} text={:.3}/{:.6}",
                full.psnr_rgb_db, full.ssim_luma, still.psnr_rgb_db, still.ssim_luma
            );
            // At 12 Mbps average/peak with 150 ms VBV on RTX 2070, P1..P13
            // across both cold starts bottomed out at 24.48 dB / 0.9655 overall
            // and 40.02 dB / 0.99557 on text. Allow motion loss but guard text.
            assert!(
                full.psnr_rgb_db >= 24.0 && full.ssim_luma >= 0.96,
                "{cold} P{i}: {full:?}"
            );
            assert!(
                still.psnr_rgb_db >= 39.0 && still.ssim_luma >= 0.995,
                "{cold} P{i} text: {still:?}"
            );
        }
        dec.recycle_buffer(raw.data);
    }
    eprintln!("decoded={} extra_idr=0", packets.len());
    Ok(())
}

#[cfg(all(target_pointer_width = "64", any(target_os = "linux", windows)))]
#[test]
#[ignore = "requires NVENC/NVDEC, measures both codecs on 1080p BGRA"]
fn native_hardware() -> Result<()> {
    use localdesk_core::{evaluate_bgra_quality, FineTextCapturer, ScreenCapturer};
    let fixture = HardwareDecoders::acquire();
    let mut quality = Vec::new();
    for chroma in [ChromaFormat::Yuv444, ChromaFormat::Yuv420] {
        let cfg = EncoderConfig {
            allow_intra_refresh: true,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 12000,
            chroma,
            preference: EncoderPreference::Auto,
        };
        let mut enc = DesktopEncoder::open(cfg, BackendChoice::Native, None)?;
        let hevc = chroma == ChromaFormat::Yuv444;
        assert!(enc.supports_idr_free_reconfig());
        assert!(!enc.needs_drop_spacing());
        assert_eq!(
            enc.codec(),
            if hevc {
                VideoCodec::Hevc
            } else {
                VideoCodec::H264
            }
        );
        let mut dec = fixture.open(enc.codec())?;
        let mut src = FineTextCapturer::new(1920, 1080);
        let mut x = src.next_frame()?.unwrap();
        let mut sizes = [0usize; 6];
        let mut times = vec![];
        for (step, k) in [12000, 8400, 5880, 4116, 2000, 12000]
            .into_iter()
            .enumerate()
        {
            if step > 0 {
                enc.update_rate(k)?
            }
            let mut peak = 0;
            for i in 0..90 {
                let seq = 90 * step + i;
                x.seq = seq as u64;
                x.capture_us = unix_now_us();
                // Same 512 x 288 animated region at each step, matching the M2-a workload.
                let mut seed = 0x71417u32.wrapping_mul(1 + i as u32);
                for y in (0..288).step_by(8) {
                    for bx in (0..512).step_by(8) {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        let a = (seed >> 24) as u8;
                        let b = (seed >> 16) as u8;
                        for j in y..y + 8 {
                            let start = (j * 1920 + bx) * 4;
                            for (col, pix) in
                                x.data[start..start + 32].as_chunks_mut::<4>().0.iter_mut().enumerate()
                            {
                                let g = if (col + j) % 8 < 4 { a } else { b };
                                pix.copy_from_slice(&[g, g, g, 255])
                            }
                        }
                    }
                }
                let t = Instant::now();
                let pkt = enc.encode(&x, false)?;
                if seq >= 30 {
                    times.push(t.elapsed().as_micros())
                }
                assert!(enc.supports_idr_free_reconfig());
                let idr = annex_b_has_idr(&pkt);
                assert_eq!(idr, seq == 0, "extra IDR at {seq}");
                assert_eq!(pkt.header.is_keyframe, idr);
                sizes[step] += pkt.payload.len();
                peak = peak.max(pkt.payload.len());
                let raw = dec.decode(&pkt)?;
                assert_eq!(dec.name(), if hevc { "hevc-cuda" } else { "h264-cuda" });
                assert_eq!(raw.seq, x.seq);
                dec.recycle_buffer(raw.data);
            }
            eprintln!(
                "{} {k} kbps avg={} peak={peak}",
                enc.name(),
                sizes[step] / 90
            );
        }
        times.sort_unstable();
        eprintln!(
            "{} decoded=540 extra_idr=0 reduction={:.2}% encode p50/p95 us={}/{}",
            enc.name(),
            100. - 100. * sizes[4] as f64 / sizes[0] as f64,
            times[254],
            times[484]
        );
        assert!(sizes[4] * 100 <= sizes[0] * 40);
        // Check recovery on the same reference chain, before the GOP
        // boundary and before any resize or explicit keyframe request.
        for seq in 540..585 {
            let mut frame = src.next_frame()?.unwrap();
            frame.seq = seq;
            let pkt = enc.encode(&frame, false)?;
            assert!(!annex_b_has_idr(&pkt) && !pkt.header.is_keyframe && enc.supports_idr_free_reconfig());
            let raw = dec.decode(&pkt)?;
            assert_eq!(dec.name(), if hevc { "hevc-cuda" } else { "h264-cuda" });
            if seq == 584 {
                let q =
                    evaluate_bgra_quality(&frame.data, &raw_frame_to_bgra(&raw)?, 1920, 1080)
                        .ssim_luma;
                eprintln!("{} pre-resize FineText SSIM={q:.8}", enc.name());
                quality.push(q);
            }
            dec.recycle_buffer(raw.data);
        }
        for (width, height) in [(1280, 720), (1920, 1080)] {
            let start = Instant::now();
            enc.rebuild(EncoderConfig {
                width,
                height,
                ..cfg
            })?;
            let mut fine = FineTextCapturer::new(width, height);
            for i in 0..12 {
                let mut frame = fine.next_frame()?.unwrap();
                frame.seq += 540;
                let pkt = enc.encode(&frame, i == 6)?;
                assert!(enc.supports_idr_free_reconfig());
                assert_eq!(annex_b_has_idr(&pkt), i == 0 || i == 6);
                assert_eq!(pkt.header.is_keyframe, i == 0 || i == 6);
                let raw = dec.decode(&pkt)?;
                assert_eq!((raw.width, raw.height), (width, height));
                if i == 0 {
                    eprintln!(
                        "{} resize {}x{} through decode {:?}",
                        enc.name(),
                        width,
                        height,
                        start.elapsed()
                    )
                }
                if i == 11 && width == 1920 {
                    let q = evaluate_bgra_quality(
                        &frame.data,
                        &raw_frame_to_bgra(&raw)?,
                        width,
                        height,
                    )
                    .ssim_luma;
                    eprintln!("{} FineText SSIM={q:.8}", enc.name());
                    quality.push(q);
                }
                dec.recycle_buffer(raw.data);
            }
        }
    }
    assert_eq!(quality.len(), 4);
    assert!(quality.iter().all(|q| *q >= 0.999), "{quality:?}");
    Ok(())
}

#[test]
fn nv12_dark_neutrals_follow_limited_bt601() -> Result<()> {
    let mut data = vec![36; 32 * 32];
    data.extend([131, 126].repeat(16 * 16));
    let raw = RawFrame {
        width: 32,
        height: 32,
        stride: 32,
        seq: 0,
        capture_us: 0,
        format: PixelFormat::Nv12,
        data,
        dirty_rects: vec![],
    };
    // Limited-range BT.601, rounded independently of the scaler.
    let pixel = [29u8, 24, 20, 255];
    for p in raw_frame_to_bgra(&raw)?.as_chunks::<4>().0 {
        assert!(p.iter().zip(pixel).all(|(&a, b)| a.abs_diff(b) <= 1));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
#[test]
fn cuda_interop_accepts_only_8_bit_nv12_and_yuv444p() {
    assert_eq!(CudaSwPixFmt::from_ffmpeg(ffi::AV_PIX_FMT_NV12), Some(CudaSwPixFmt::Nv12));
    assert_eq!(CudaSwPixFmt::from_ffmpeg(ffi::AV_PIX_FMT_YUV444P), Some(CudaSwPixFmt::Yuv444p));
    for fmt in [ffi::AV_PIX_FMT_P010LE, ffi::AV_PIX_FMT_YUV444P10LE,
                ffi::AV_PIX_FMT_YUV444P16LE, ffi::AV_PIX_FMT_YUV420P] {
        assert_eq!(CudaSwPixFmt::from_ffmpeg(fmt), None);
    }
}

#[test]
fn decode_profile_software_reports_real_conversion_and_preserves_pixels() -> Result<()> {
    for chroma in [ChromaFormat::Yuv420, ChromaFormat::Yuv444] {
        let mut capture = SyntheticCapturer::new(320, 192);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            allow_intra_refresh: true,
            width: 320,
            height: 192,
            fps: 60,
            bitrate_kbps: 1200,
            preference: EncoderPreference::X264,
            chroma,
        })?;
        let packet = enc.encode(&capture.next_frame()?.unwrap(), true)?;
        let mut plain = software(VideoCodec::H264)?;
        let mut measured = software(VideoCodec::H264)?;
        let (expected, _) = plain.decode_with_timestamps(&packet)?;
        let mut sample = DecodeProfile {
            hw_download_retries: 7,
            hw_download_us: 42,
            ..Default::default()
        };
        let (raw, ts) = measured.decode_cpu_with_profile(&packet, Some(&mut sample))?;
        assert_eq!(raw.data, expected.data);
        assert_eq!(raw.format, expected.format);
        assert_eq!(ts.recv_us, packet.header.timestamps.recv_us);
        assert_eq!(sample.decoder_name, "h264-sw");
        assert_eq!(sample.hw_pix_fmt, None);
        assert_eq!((sample.hw_download_us, sample.hw_download_retries), (0, 0));
        assert!(sample.decode_total_us >= sample.packet_prepare_us
            + sample.decode_submit_receive_us + sample.cpu_convert_us);
        match chroma {
            ChromaFormat::Yuv420 => {
                assert_eq!(sample.sw_pix_fmt, "yuv420p");
                assert_eq!(sample.convert_branch, "i420_copy");
            }
            ChromaFormat::Yuv444 => {
                assert_eq!(sample.sw_pix_fmt, "yuv444p");
                #[cfg(target_arch = "x86_64")]
                let avx2 = std::arch::is_x86_feature_detected!("avx2");
                #[cfg(not(target_arch = "x86_64"))]
                let avx2 = false;
                assert_eq!(sample.convert_branch, if avx2 { "yuv444_avx2" } else { "yuv444_scalar" });
            }
        }
    }
    Ok(())
}

#[test]
fn x264_encode_decode_30_frames() {
    let fixture = HardwareDecoders::acquire();
    let mut cap = SyntheticCapturer::new(640, 360);
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 640,
        height: 360,
        fps: 60,
        bitrate_kbps: 4000,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })
    .expect("init libx264 encoder");
    let mut dec = fixture.open(VideoCodec::H264).expect("init H.264 decoder");

    let mut enc_us_sum = 0u64;
    let mut dec_us_sum = 0u64;

    for i in 0..30 {
        let raw = cap.next_frame().unwrap().unwrap();
        let pkt = enc.encode(&raw, false).expect("encode frame");
        if i == 0 {
            assert!(pkt.header.is_keyframe, "first frame must be a keyframe");
        }
        enc_us_sum += pkt
            .header
            .timestamps
            .encode_done_us
            .saturating_sub(pkt.header.timestamps.capture_us);

        let (decoded, ts) = dec.decode_with_timestamps(&pkt).expect("decode frame");
        dec_us_sum += ts.decode_done_us.saturating_sub(pkt.header.timestamps.encode_done_us);

        assert_eq!(decoded.width, 640);
        assert_eq!(decoded.height, 360);
        assert!(
            matches!(decoded.format, PixelFormat::I420 | PixelFormat::Nv12),
            "unexpected 4:2:0 decoded format {:?}",
            decoded.format
        );
        assert_eq!(decoded.data.len(), 640 * 360 * 3 / 2);
        assert_eq!(decoded.seq, raw.seq);
    }

    println!(
        "x264 640x360 avg encode={:.2}ms, decode={:.2}ms",
        (enc_us_sum as f64) / 30_000.0,
        (dec_us_sum as f64) / 30_000.0
    );
}

#[test]
fn auto_encoder_smoke_test() {
    let fixture = HardwareDecoders::acquire();
    let mut cap = SyntheticCapturer::new(640, 360);
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 640,
        height: 360,
        fps: 60,
        bitrate_kbps: 4000,
        preference: EncoderPreference::Auto,
        chroma: ChromaFormat::Yuv420,
    })
    .expect("init auto encoder");
    let mut dec = fixture.open(VideoCodec::H264).expect("init H.264 decoder");

    println!("auto selected encoder: {}", enc.name());
    for _ in 0..15 {
        let raw = cap.next_frame().unwrap().unwrap();
        let pkt = enc.encode(&raw, false).expect("encode auto frame");
        let decoded = dec.decode(&pkt).expect("decode auto frame");
        assert_eq!(decoded.width, 640);
        assert_eq!(decoded.height, 360);
    }
}

#[test]
fn nvenc_and_x264_yuv444_roundtrip() {
    let fixture = HardwareDecoders::acquire();
    for pref in [EncoderPreference::Auto, EncoderPreference::X264] {
        let mut cap = SyntheticCapturer::new(640, 360);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            allow_intra_refresh: true,
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 8000,
            preference: pref,
            chroma: ChromaFormat::Yuv444,
        })
        .expect("init yuv444 encoder");
        let mut dec = fixture.open(enc.codec()).expect("init decoder");

        for _ in 0..10 {
            let raw = cap.next_frame().unwrap().unwrap();
            let pkt = enc.encode(&raw, false).expect("encode yuv444");
            assert_eq!(pkt.header.chroma, ChromaFormat::Yuv444);
            let decoded = dec.decode(&pkt).expect("decode yuv444");
            assert_eq!(decoded.width, 640);
            assert_eq!(decoded.height, 360);
            assert_eq!(decoded.format, PixelFormat::Bgra);
            assert_eq!(decoded.stride, 640 * 4);
            assert_eq!(decoded.data.len(), 640 * 360 * 4);
        }
    }
}

#[test]
fn yuv444p_to_bgra_bt601_preserves_primary_colors() {
    // Limited-range BT.601 YUV values for: White, Black, Red, Green, Blue
    let y = [235u8, 16, 81, 145, 41];
    let u = [128u8, 128, 90, 54, 240];
    let v = [128u8, 128, 240, 34, 110];
    let mut bgra = vec![0u8; 5 * 4];
    assert!(yuv444p_to_bgra_bt601(
        YuvPlane { data: &y, stride: 5 },
        YuvPlane { data: &u, stride: 5 },
        YuvPlane { data: &v, stride: 5 },
        (5, 1),
        false,
        &mut bgra,
    ).is_ok());

    // White: (255, 255, 255)
    assert_eq!(&bgra[0..4], &[255, 255, 255, 255]);
    // Black: (0, 0, 0)
    assert_eq!(&bgra[4..8], &[0, 0, 0, 255]);
    // Red: R >= 250, G <= 5, B <= 5
    assert!(bgra[10] >= 250 && bgra[9] <= 5 && bgra[8] <= 5);
    // Green: G >= 250, R <= 5, B <= 5
    assert!(bgra[13] >= 250 && bgra[14] <= 5 && bgra[12] <= 5);
    // Blue: B >= 250, R <= 5, G <= 5
    assert!(bgra[16] >= 250 && bgra[18] <= 5 && bgra[17] <= 5);
}

#[test]
fn periodic_gop_avoids_one_second_idr_churn() {
    assert_eq!(periodic_gop_frames(60), 600);
    let mut cap = SyntheticCapturer::new(640, 360);
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 640,
        height: 360,
        fps: 60,
        bitrate_kbps: 4000,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })
    .expect("init libx264 encoder");

    let mut keyframes = 0usize;
    for _ in 0..120 {
        let raw = cap.next_frame().unwrap().unwrap();
        let pkt = enc.encode(&raw, false).expect("encode synthetic frame");
        if pkt.header.is_keyframe {
            keyframes += 1;
        }
    }
    assert_eq!(keyframes, 1, "expected only initial IDR across 120 frames");
}

#[test]
fn yuv444p_to_bgra_avx2_matches_scalar_exact() {
    for (w, h, y_stride, u_stride, v_stride) in [(37usize, 5usize, 48usize, 40usize, 44usize), (640, 420, 640, 640, 640)] {
        let mut y = vec![0u8; h * y_stride];
        let mut u = vec![0u8; h * u_stride];
        let mut v = vec![0u8; h * v_stride];
        for r in 0..h {
            for x in 0..w {
                y[r * y_stride + x] = ((r * 31 + x * 17) % 256) as u8;
                u[r * u_stride + x] = ((r * 13 + x * 53 + 7) % 256) as u8;
                v[r * v_stride + x] = ((r * 47 + x * 29 + 19) % 256) as u8;
            }
        }
        for is_full_range in [false, true] {
            let mut expected = vec![0u8; w * h * 4];
            for r in 0..h {
                yuv444p_row_to_bgra_scalar(
                    &y[r * y_stride..r * y_stride + w],
                    &u[r * u_stride..r * u_stride + w],
                    &v[r * v_stride..r * v_stride + w],
                    is_full_range,
                    &mut expected[r * w * 4..(r + 1) * w * 4],
                );
            }
            let mut actual = vec![0u8; w * h * 4];
            assert!(yuv444p_to_bgra_bt601(
                YuvPlane { data: &y, stride: y_stride },
                YuvPlane { data: &u, stride: u_stride },
                YuvPlane { data: &v, stride: v_stride },
                (w, h),
                is_full_range,
                &mut actual,
            ).is_ok());
            assert_eq!(actual, expected, "mismatch for {w}x{h} full_range={is_full_range}");
        }
    }
}

#[test]
fn hevc_nvenc_444_roundtrip_and_decode_latency() {
    let fixture = HardwareDecoders::acquire();
    if !available_h264_encoders().iter().any(|n| n == "hevc_nvenc") {
        return;
    }
    let mut cap = SyntheticCapturer::new(1920, 1080);
    let Ok(mut enc) = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_kbps: 12000,
        preference: EncoderPreference::HevcNvenc,
        chroma: ChromaFormat::Yuv444,
    }) else {
        return;
    };
    let mut dec = fixture.open(VideoCodec::Hevc)
        .expect("init HEVC decoder");
    assert_eq!(enc.codec(), VideoCodec::Hevc);
    assert_eq!(dec.codec(), VideoCodec::Hevc);

    for _ in 0..35 {
        let raw = cap.next_frame().unwrap().unwrap();
        let pkt = enc.encode(&raw, false).expect("encode HEVC 444 frame");
        assert_eq!(pkt.header.codec, VideoCodec::Hevc);
        assert_eq!(pkt.header.chroma, ChromaFormat::Yuv444);
        let decoded = dec.decode(&pkt).expect("decode HEVC 444 frame");
        assert_eq!(decoded.width, 1920);
        assert_eq!(decoded.height, 1080);
        assert_eq!(decoded.format, PixelFormat::Bgra);
        dec.recycle_buffer(decoded.data);
    }
}

#[test]
fn hevc_and_h264_decoder_handles_midstream_resolution_change() {
    let fixture = HardwareDecoders::acquire();
    for (pref, chroma) in [
        (EncoderPreference::Auto, ChromaFormat::Yuv444),
        (EncoderPreference::X264, ChromaFormat::Yuv420),
    ] {
        let mut dec: Option<TestDecoder<'_>> = None;
        for (w, h) in [(640u32, 360u32), (960u32, 540u32), (640u32, 360u32)] {
            let mut cap = SyntheticCapturer::new(w, h);
            let mut enc = FfmpegH264Encoder::new(EncoderConfig {
                allow_intra_refresh: true,
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 6000,
                preference: pref,
                chroma,
            })
            .expect("init encoder for dynamic resolution test");
            let decoder = dec.get_or_insert_with(|| {
                fixture.open(enc.codec()).expect("init decoder")
            });
            for _ in 0..5 {
                let raw = cap.next_frame().unwrap().unwrap();
                let pkt = enc.encode(&raw, false).expect("encode frame");
                let decoded = decoder.decode(&pkt).expect("decode midstream resized frame");
                assert_eq!(decoded.width, w);
                assert_eq!(decoded.height, h);
                decoder.recycle_buffer(decoded.data);
            }
        }
    }
}

#[test]
fn encoder_open_returns_ffmpeg_error_when_options_were_consumed() {
    // Odd width in 4:2:0 reaches libx264's validation after FFmpeg parses options.
    let spec = EncoderOpenSpec {
        allow_intra_refresh: true,
        kind: FfmpegEncoderKind::X264,
        width: 641,
        height: 360,
        fps: 60,
        bitrate_kbps: 4000,
        chroma: ChromaFormat::Yuv420,
        hw_frames_ctx: None,
    };
    let Err(err) = spec.open(None) else {
        panic!("libx264 must reject odd width");
    };
    assert!(matches!(
        err.downcast_ref::<RsmpegError>(),
        Some(RsmpegError::AVError(_))
    ));
    let valid = EncoderOpenSpec { width: 640, ..spec };
    valid
        .open(None)
        .expect("opening a fresh context must still work");
}

#[test]
fn failed_rebuild_preserves_the_running_encoder() {
    let config = EncoderConfig {
        allow_intra_refresh: true,
        width: 640,
        height: 360,
        fps: 60,
        bitrate_kbps: 4000,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    };
    let mut encoder = FfmpegH264Encoder::new(config).unwrap();
    let mut source = SyntheticCapturer::new(config.width, config.height);
    let first = source.next_frame().unwrap().unwrap();
    encoder.encode(&first, true).unwrap();
    let too_small = EncoderConfig {
        width: 64,
        height: 64,
        preference: EncoderPreference::Nvenc,
        ..config
    };
    assert!(encoder.rebuild(too_small).is_err());
    assert_eq!(encoder.output_resolution(), (640, 360));
    let next = source.next_frame().unwrap().unwrap();
    let packet = encoder.encode(&next, true).unwrap();
    assert!(packet.header.is_keyframe);
    assert_eq!((packet.header.width, packet.header.height), (640, 360));

    encoder
        .rebuild(EncoderConfig {
            preference: EncoderPreference::Auto,
            ..too_small
        })
        .unwrap();
    assert_eq!(encoder.name(), "libx264");
    assert_eq!(encoder.output_resolution(), (64, 64));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux CUDA and H.264/HEVC NVENC"]
fn nvenc_rebuild_reuses_only_its_own_cuda_device() {
    for (preference, chroma) in [
        (EncoderPreference::Nvenc, ChromaFormat::Yuv420),
        (EncoderPreference::HevcNvenc, ChromaFormat::Yuv444),
    ] {
        let config = EncoderConfig {
            allow_intra_refresh: true,
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 4000,
            preference,
            chroma,
        };
        let mut encoder = FfmpegH264Encoder::new(config).unwrap();
        let device = encoder.codec_ctx.backing().cuda.as_ref().unwrap().clone();
        for (width, height) in [(960, 540), (640, 360)] {
            encoder
                .rebuild(EncoderConfig {
                    width,
                    height,
                    ..config
                })
                .unwrap();
            assert!(!encoder.codec_ctx.hw_device_ctx.is_null());
            assert_eq!(
                encoder.codec_ctx.backing().cuda.as_ref().unwrap().data,
                device.data
            );
            let mut source = SyntheticCapturer::new(width, height);
            let frame = source.next_frame().unwrap().unwrap();
            let packet = encoder.encode(&frame, true).unwrap();
            assert!(packet.header.is_keyframe);
            assert_eq!((packet.header.width, packet.header.height), (width, height));
        }
        drop(encoder);
        assert_eq!(device.get_ref_count(), 1);
        let mut other = FfmpegH264Encoder::new(config).unwrap();
        assert_ne!(
            other.codec_ctx.backing().cuda.as_ref().unwrap().data,
            device.data
        );
        other
            .rebuild(EncoderConfig {
                preference: EncoderPreference::X264,
                ..config
            })
            .unwrap();
        assert!(other.codec_ctx.backing().cuda.is_none());
    }
}

#[test]
fn prewarm_hw_decoder_is_idempotent() {
    let fixture = HardwareDecoders::acquire();
    assert_eq!(fixture.prewarm(), fixture.prewarm());
}

#[test]
fn encoder_dynamic_bitrate_reconfig_reduces_output_size() {
    let fixture = HardwareDecoders::acquire();
    let mut prefs = vec![EncoderPreference::X264];
    if available_h264_encoders().iter().any(|n| n == "hevc_nvenc") {
        prefs.insert(0, EncoderPreference::Auto);
    }

    let w = 1280u32;
    let h = 720u32;
    let stride = w * 4;
    let make_frame = |seq: u64| {
        let mut data = vec![0u8; (stride * h) as usize];
        let pixel_width = 4usize;
        for (i, pixel) in data.chunks_exact_mut(pixel_width).enumerate() {
            let y = i / w as usize;
            let x = i % w as usize;
            let sy = y.wrapping_add((seq as usize) * 7);
            let by = sy >> 4;
            let sx = x.wrapping_add((seq as usize) * 11);
            let bx = sx >> 4;
            let tile = ((bx.wrapping_mul(37) ^ by.wrapping_mul(73))
                .wrapping_add((seq as usize) * 3))
                & 0xff;
            let r = (tile.wrapping_add((sx & 15) * 6)) as u8;
            let g = ((tile ^ 0x5a).wrapping_add((sy & 15) * 6)) as u8;
            let b = (((bx.wrapping_add(by)) * 29).wrapping_add((sx ^ sy) & 31)) as u8;
            pixel.copy_from_slice(&[b, g, r, 255]);
        }
        RawFrame {
            seq,
            width: w,
            height: h,
            stride,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: Vec::new(),
            capture_us: seq * 16_667,
        }
    };
    let frames: Vec<RawFrame> = (0..90).map(make_frame).collect();

    for pref in prefs {
        let Ok(mut enc) = FfmpegH264Encoder::new(EncoderConfig {
            allow_intra_refresh: true,
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 12_000,
            preference: pref,
            chroma: ChromaFormat::Yuv444,
        }) else {
            continue;
        };
        let mut dec = fixture.open(enc.codec()).expect("init decoder");

        let mut high_bytes = 0usize;
        for seq in 0..30u64 {
            let pkt = enc
                .encode(&frames[seq as usize], false)
                .expect("encode high bitrate");
            if seq > 0 {
                high_bytes += pkt.payload.len();
            }
            let d = dec.decode(&pkt).expect("decode high");
            dec.recycle_buffer(d.data);
        }
        let high_avg = high_bytes / 29;

        enc.set_bitrate_kbps(1_500);
        let mut low_bytes = 0usize;
        for i in 0..40u64 {
            let pkt = enc
                .encode(&frames[(30 + i) as usize], false)
                .expect("encode throttled bitrate");
            if i >= 10 {
                low_bytes += pkt.payload.len();
            }
            let d = dec.decode(&pkt).expect("decode throttled");
            dec.recycle_buffer(d.data);
        }
        let low_avg = low_bytes / 30;

        eprintln!(
            "ABR_RECONFIG_TEST backend={} high_avg_bytes={} low_avg_bytes={}",
            enc.name(),
            high_avg,
            low_avg
        );
        assert!(
            low_avg * 100 < high_avg * 70,
            "expected >=30% bitrate reduction on {} (high_avg={}, low_avg={})",
            enc.name(),
            high_avg,
            low_avg
        );

        enc.set_bitrate_kbps(12_000);
        for i in 0..20u64 {
            let pkt = enc
                .encode(&frames[(70 + i) as usize], false)
                .expect("encode recovered bitrate");
            let d = dec.decode(&pkt).expect("decode recovered");
            assert_eq!((d.width, d.height), (w, h));
            dec.recycle_buffer(d.data);
        }
    }
}

#[test]
#[ignore = "benchmark"]
fn bench_nvenc_idr_and_csc_honest() {
    let w = 1280u32;
    let h = 720u32;
    let stride = w * 4;
    let make_frame = |seq: u64| {
        let mut data = vec![0u8; (stride * h) as usize];
        for y in 0..h as usize {
            let sy = y.wrapping_add((seq as usize) * 7);
            let by = sy >> 4;
            for x in 0..w as usize {
                let idx = y * (stride as usize) + x * 4;
                let sx = x.wrapping_add((seq as usize) * 11);
                let bx = sx >> 4;
                let tile = ((bx.wrapping_mul(37) ^ by.wrapping_mul(73))
                    .wrapping_add((seq as usize) * 3))
                    & 0xff;
                data[idx] = (((bx + by) * 29) + ((sx ^ sy) & 31)) as u8;
                data[idx + 1] = ((tile ^ 0x5a) + (sy & 15) * 6) as u8;
                data[idx + 2] = (tile + (sx & 15) * 6) as u8;
                data[idx + 3] = 255;
            }
        }
        RawFrame {
            seq,
            width: w,
            height: h,
            stride,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: Vec::new(),
            capture_us: seq * 16_667,
        }
    };

    if available_h264_encoders().iter().any(|n| n == "hevc_nvenc") {
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            allow_intra_refresh: true,
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 12_000,
            preference: EncoderPreference::HevcNvenc,
            chroma: ChromaFormat::Yuv444,
        })
        .expect("hevc_nvenc");
        let mut high_bytes = 0usize;
        for seq in 0..25u64 {
            let pkt = enc.encode(&make_frame(seq), false).unwrap();
            if seq > 0 {
                high_bytes += pkt.payload.len();
            }
        }
        let mut idrs = 0usize;
        for (si, &kbps) in [10200u32, 8670, 7370, 1500].iter().enumerate() {
            enc.set_bitrate_kbps(kbps);
            for j in 0..3u64 {
                if enc
                    .encode(&make_frame(25 + (si as u64) * 3 + j), false)
                    .unwrap()
                    .header
                    .is_keyframe
                {
                    idrs += 1;
                }
            }
        }
        let mut low_bytes = 0usize;
        for i in 0..25u64 {
            let pkt = enc.encode(&make_frame(40 + i), false).unwrap();
            low_bytes += pkt.payload.len();
        }
        println!(
            "NVENC_PROBE_CURRENT: idrs={idrs}/12f high_avg={}B low_avg={}B",
            high_bytes / 24,
            low_bytes / 25
        );
    }

    let (cw, ch) = (1920usize, 1080usize);
    let y: Vec<u8> = (0..cw * ch).map(|i| ((i.wrapping_mul(37) ^ (i >> 7)) & 0xff) as u8).collect();
    let u: Vec<u8> = (0..cw * ch).map(|i| ((i.wrapping_mul(73) ^ (i >> 5)) & 0xff) as u8).collect();
    let v: Vec<u8> = (0..cw * ch).map(|i| ((i.wrapping_mul(109) ^ (i >> 3)) & 0xff) as u8).collect();
    let mut out_test = vec![0u8; cw * ch * 4];
    let mut trials = Vec::with_capacity(20);
    for tr in 0..23usize {
        let t0 = Instant::now();
        for _ in 0..10 {
            assert!(yuv444p_to_bgra_bt601(
                YuvPlane { data: std::hint::black_box(&y), stride: cw },
                YuvPlane { data: std::hint::black_box(&u), stride: cw },
                YuvPlane { data: std::hint::black_box(&v), stride: cw },
                (cw, ch),
                false,
                std::hint::black_box(&mut out_test),
            ).is_ok());
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;
        std::hint::black_box(out_test[0]);
        if tr >= 3 {
            trials.push(ms);
        }
    }
    trials.sort_by(|a, b| a.total_cmp(b));
    let n = trials.len();
    let med = 0.5 * (trials[n / 2 - 1] + trials[n / 2]);
    let mean = trials.iter().sum::<f64>() / (n as f64);
    println!(
        "CSC_1080P_HONEST (4-thread AVX2) n={n} min={:.3} med={med:.3} mean={mean:.3} max={:.3} ms/frame",
        trials[0],
        trials[n - 1]
    );
}

#[test]
fn bug3_fine_text_yuv444_beats_yuv420_chroma_and_retains_1px_strokes() {
    let fixture = HardwareDecoders::acquire();
    use localdesk_core::{evaluate_bgra_quality, FineTextCapturer};
    let eval_chroma = |chroma: ChromaFormat| {
        let mut cap = FineTextCapturer::new(1280, 720);
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            allow_intra_refresh: true,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 12_000,
            preference: EncoderPreference::X264,
            chroma,
        })
        .expect("init x264");
        let mut dec = fixture.open(enc.codec()).expect("init decoder");
        let mut last = None;
        for _ in 0..4 {
            let raw = cap.next_frame().unwrap().unwrap();
            let pkt = enc.encode(&raw, false).unwrap();
            let dec_raw = dec.decode(&pkt).unwrap();
            let cand = raw_frame_to_bgra(&dec_raw).unwrap();
            last = Some(evaluate_bgra_quality(&raw.data, &cand, 1280, 720));
        }
        last.unwrap()
    };
    let q420 = eval_chroma(ChromaFormat::Yuv420);
    let q444 = eval_chroma(ChromaFormat::Yuv444);
    assert!(q444.ssim_luma >= 0.99, "ssim={}", q444.ssim_luma);
    assert!(q444.psnr_rgb_db >= 38.0, "psnr={}", q444.psnr_rgb_db);
    assert!(q444.stroke_retention >= 0.95, "stroke={}", q444.stroke_retention);
    assert!(
        q444.psnr_colored_chroma_db - q420.psnr_colored_chroma_db >= 6.0,
        "444={} vs 420={}",
        q444.psnr_colored_chroma_db,
        q420.psnr_colored_chroma_db
    );
}

#[test]
fn bug6_reencoding_same_static_frame_seq_uses_monotonic_pts() {
    let fixture = HardwareDecoders::acquire();
    let mut cap = SyntheticCapturer::new(320, 180);
    let raw = cap.next_frame().unwrap().unwrap();
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 320,
        height: 180,
        fps: 60,
        bitrate_kbps: 4000,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })
    .unwrap();
    let mut dec = fixture.open(enc.codec()).unwrap();
    for _ in 0..6 {
        let pkt = enc.encode(&raw, true).expect("re-encode cached static frame");
        assert!(pkt.header.is_keyframe);
        let d = dec.decode(&pkt).expect("decode static reconnect IDR");
        assert_eq!((d.width, d.height), (320, 180));
    }
    assert_eq!(enc.next_pts, 6);
}

#[test]
fn png_bgra_roundtrip_preserves_alpha_and_rejects_invalid_inputs() {
    let w = 13u32;
    let h = 7u32;
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            bgra.push(((x * 19 + y * 7) & 0xff) as u8);
            bgra.push(((x * 11 + y * 23) & 0xff) as u8);
            bgra.push(((x * 31 + y * 5) & 0xff) as u8);
            bgra.push(if (x + y) % 2 == 0 { 255 } else { 128 });
        }
    }
    let png = encode_bgra_to_png(w, h, &bgra).expect("encode BGRA to PNG");
    assert!(is_valid_png_header(&png));
    let (dw, dh, decoded) = decode_png_to_bgra(&png).expect("decode PNG to BGRA");
    assert_eq!((dw, dh), (w, h));
    assert_eq!(decoded, bgra);

    assert!(encode_bgra_to_png(0, 10, &[]).is_err());
    assert!(encode_bgra_to_png(8193, 1, &vec![0u8; 8193 * 4]).is_err());
    assert!(encode_bgra_to_png(8192, 4097, &[]).is_err());
    assert!(encode_bgra_to_png(4, 4, &[0u8; 16]).is_err());
    assert!(decode_png_to_bgra(b"not a png").is_err());
    let mut corrupt = localdesk_proto::PNG_SIGNATURE.to_vec();
    corrupt.extend_from_slice(&[0u8; 12]);
    assert!(decode_png_to_bgra(&corrupt).is_err());
}

#[test]
fn decode_image_to_png_passthrough_and_bmp_conversion() {
    // 2x2 24-bit bottom-up BMP: bottom row = [(0,0,255), (0,255,0)], top row = [(255,0,0), (255,255,255)]
    // Each row is 6 bytes + 2 bytes padding = 8 bytes, total pixel data = 16 bytes, file size = 54 + 16 = 70.
    let mut bmp = Vec::with_capacity(70);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&70u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes)
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&2i32.to_le_bytes());
    bmp.extend_from_slice(&2i32.to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&16u32.to_le_bytes());
    bmp.extend_from_slice(&0i32.to_le_bytes());
    bmp.extend_from_slice(&0i32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    // Bottom row (y=1 in top-down)
    bmp.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
    // Top row (y=0 in top-down)
    bmp.extend_from_slice(&[255, 0, 0, 255, 255, 255, 0, 0]);

    let png = decode_image_to_png("image/bmp", &bmp).expect("transcode 24-bit BMP to PNG");
    assert!(is_valid_png_header(&png));
    let (dw, dh, bgra) = decode_png_to_bgra(&png).expect("decode transcoded PNG");
    assert_eq!((dw, dh), (2, 2));
    assert_eq!(
        bgra,
        vec![
            255, 0, 0, 255, 255, 255, 255, 255,
            0, 0, 255, 255, 0, 255, 0, 255,
        ]
    );

    let passthrough = decode_image_to_png("image/png; charset=binary", &png).expect("passthrough png");
    assert_eq!(passthrough, png);
    assert!(decode_image_to_png("image/png", b"not-png").is_err());
    assert!(decode_image_to_png("image/tiff", &bmp).is_err());
    assert!(decode_image_to_png("image/bmp", b"BMcorrupt").is_err());
}

#[test]
fn counterexamples_invalid_stride_odd_i420_and_extreme_bitrate_rejected_cleanly() {
    let bad_bgra = RawFrame {
        seq: 0,
        width: 16,
        height: 16,
        stride: 8, // < width * 4!
        format: PixelFormat::Bgra,
        data: vec![0u8; 16 * 16 * 4],
        dirty_rects: Vec::new(),
        capture_us: 0,
    };
    assert!(raw_frame_to_bgra(&bad_bgra).is_err());

    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 64,
        height: 64,
        fps: 60,
        bitrate_kbps: 2000,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })
    .unwrap();
    assert!(enc.encode(&bad_bgra, false).is_err());
    enc.set_bitrate_kbps(u32::MAX);
    // Must not wrap rc_buffer_size negative
    assert!(enc.codec_ctx.rc_buffer_size > 0);

    let odd_i420 = RawFrame {
        seq: 0,
        width: 17,
        height: 17,
        stride: 17,
        format: PixelFormat::I420,
        data: vec![0u8; 17 * 17 * 2],
        dirty_rects: Vec::new(),
        capture_us: 0,
    };
    assert!(raw_frame_to_bgra(&odd_i420).is_err());
}

#[derive(Debug)]
struct MockMediaGpuSurface {
    bgra: Vec<u8>,
}

impl localdesk_core::GpuCaptureSurface for MockMediaGpuSurface {
    fn device_generation(&self) -> u64 {
        1
    }

    fn download_bgra(&self) -> Result<Vec<u8>> {
        Ok(self.bgra.clone())
    }
}

#[test]
fn shared_bgra_keeps_pixels_alive_until_the_last_codec_reference() {
    let raw = SyntheticCapturer::new(192, 160).next_frame().unwrap().unwrap();
    let ptr = raw.data.as_ptr();
    let mut frame = Arc::new(CapturedFrame::Cpu(raw));
    let input = shared_bgra_frame(&frame).unwrap().unwrap();
    assert_eq!(input.data[0].cast_const(), ptr);
    let mut retained = input.clone();
    drop(input);
    assert!(Arc::get_mut(&mut frame).is_none());
    retained.make_writable().unwrap();
    assert_ne!(retained.data[0].cast_const(), ptr);
    let CapturedFrame::Cpu(raw) = Arc::get_mut(&mut frame).unwrap() else {
        panic!("expected a CPU frame")
    };
    raw.data.pop();
    assert!(shared_bgra_frame(&frame).is_err());
    assert_eq!(Arc::strong_count(&frame), 1);
}

#[test]
fn shared_and_copied_input_encode_the_same_pixels() {
    for (preference, chroma) in [
        (EncoderPreference::X264, ChromaFormat::Yuv420),
        (EncoderPreference::Nvenc, ChromaFormat::Yuv420),
        (EncoderPreference::HevcNvenc, ChromaFormat::Yuv444),
    ] {
        let config = EncoderConfig {
            allow_intra_refresh: true,
            width: 640,
            height: 360,
            fps: 60,
            bitrate_kbps: 4000,
            preference,
            chroma,
        };
        let mut copied = match FfmpegH264Encoder::new(config) {
            Ok(enc) => enc,
            Err(err) if preference != EncoderPreference::X264 => {
                eprintln!("skip {preference:?}: {err}");
                continue;
            }
            Err(err) => panic!("{err}"),
        };
        let mut cap = SyntheticCapturer::new(config.width, config.height);
        let mut reference = Vec::new();
        for i in 0..12 {
            let mut frame = cap.next_frame().unwrap().unwrap();
            if i == 3 {
                let mut padded = Vec::new();
                for row in frame.data.chunks_exact(frame.stride as usize) {
                    padded.extend_from_slice(row);
                    padded.extend_from_slice(&[0xa5; 32]);
                }
                frame.stride += 32;
                frame.data = padded;
            }
            let expected = copied.encode(&frame, i == 7).unwrap();
            reference.push((Arc::new(CapturedFrame::Cpu(frame)), expected));
        }
        drop(copied);
        let mut shared = FfmpegH264Encoder::new(config).unwrap();
        for (i, (frame, expected)) in reference.into_iter().enumerate() {
            let actual = shared.encode_shared(&frame, i == 7).unwrap();
            assert_eq!(expected.header.seq, actual.header.seq);
            assert_eq!(expected.header.is_keyframe, actual.header.is_keyframe);
            assert_eq!(actual.header.timestamps.capture_us, frame.capture_us());
            assert!(actual.payload == expected.payload, "{preference:?} frame {i}");
        }
        println!("{preference:?} {chroma:?}: 12 identical packets");
    }
}

#[test]
fn encode_captured_supports_cpu_and_gpu_fallback_on_x264() {
    let w = 64u32;
    let h = 64u32;
    let pixels = vec![120u8; (w * h * 4) as usize];
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: w,
        height: h,
        fps: 60,
        bitrate_kbps: 2000,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })
    .unwrap();

    let cpu = CapturedFrame::Cpu(RawFrame {
        seq: 0,
        width: w,
        height: h,
        stride: w * 4,
        format: PixelFormat::Bgra,
        data: pixels.clone(),
        dirty_rects: Vec::new(),
        capture_us: 100,
    });
    let p0 = enc.encode_captured(&cpu, true).unwrap();
    assert!(p0.header.is_keyframe);
    assert_eq!(p0.header.seq, 0);

    let gpu = CapturedFrame::Gpu(GpuRawFrame {
        seq: 1,
        width: w,
        height: h,
        stride: w * 4,
        format: PixelFormat::Bgra,
        dirty_rects: Vec::new(),
        capture_us: 200,
        surface: Arc::new(MockMediaGpuSurface { bgra: pixels }),
    });
    let p1 = enc.encode_captured(&gpu, false).unwrap();
    assert_eq!(p1.header.seq, 1);
    assert!(!p1.payload.is_empty());
}

#[test]
fn prop_yuv444p_to_bgra_avx2_matches_scalar_200_random_dims() {
    let mut seed = 0x1357_9bdf_2468_ace0u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..200 {
        let w = 1 + (next() % 130) as usize;
        let h = 1 + (next() % 25) as usize;
        let ys = w + (next() % 17) as usize;
        let us = w + (next() % 17) as usize;
        let vs = w + (next() % 17) as usize;
        let full = (next() & 1) == 1;
        let y: Vec<u8> = (0..h * ys).map(|_| (next() & 0xff) as u8).collect();
        let u: Vec<u8> = (0..h * us).map(|_| (next() & 0xff) as u8).collect();
        let v: Vec<u8> = (0..h * vs).map(|_| (next() & 0xff) as u8).collect();
        let mut expected = vec![0u8; w * h * 4];
        for r in 0..h {
            yuv444p_row_to_bgra_scalar(
                &y[r * ys..r * ys + w],
                &u[r * us..r * us + w],
                &v[r * vs..r * vs + w],
                full,
                &mut expected[r * w * 4..(r + 1) * w * 4],
            );
        }
        let mut actual = vec![0u8; w * h * 4];
        assert!(yuv444p_to_bgra_bt601(
            YuvPlane { data: &y, stride: ys },
            YuvPlane { data: &u, stride: us },
            YuvPlane { data: &v, stride: vs },
            (w, h),
            full,
            &mut actual,
        ).is_ok());
        assert_eq!(actual, expected, "mismatch w={w} h={h} full={full}");
    }
}

#[test]
fn counterexamples_decoder_codec_mismatch_spoofed_resize_and_nopts_seq() {
    let mut cap = SyntheticCapturer::new(128, 128);
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 128,
        height: 128,
        fps: 60,
        bitrate_kbps: 2000,
        preference: EncoderPreference::X264,
        chroma: ChromaFormat::Yuv420,
    })
    .unwrap();
    let mut dec = software(VideoCodec::H264).unwrap();

    let p0 = enc.encode(&cap.next_frame().unwrap().unwrap(), true).unwrap();
    assert!(dec.decode_with_timestamps(&p0).is_ok());

    // 1. Codec mismatch counterexample: feeding Hevc packet header to H264 decoder must error.
    let mut wrong_codec = p0.clone();
    wrong_codec.header.codec = VideoCodec::Hevc;
    assert!(dec.decode_with_timestamps(&wrong_codec).is_err());

    // 2. Spoofed non-keyframe resize counterexample: must NOT rebuild decoder or poison stream.
    let mut p1 = enc.encode(&cap.next_frame().unwrap().unwrap(), false).unwrap();
    p1.header.is_keyframe = false;
    p1.header.width = 1920;
    p1.header.height = 1080;
    let (f1, _) = dec.decode_with_timestamps(&p1).expect("P-frame with spoofed header still decodes");
    assert_eq!((f1.width, f1.height), (128, 128));
    assert_eq!(dec.last_pkt_w, 128);

    // 3. `seq == (1 << 63)` (`i64::MIN == AV_NOPTS_VALUE` when cast) must NOT confuse PTS.
    let mut p2 = enc.encode(&cap.next_frame().unwrap().unwrap(), false).unwrap();
    p2.header.seq = 1u64 << 63;
    let (f2, _) = dec.decode_with_timestamps(&p2).expect("high-bit seq decodes cleanly");
    assert_eq!(f2.seq, 1u64 << 63);
}

#[test]
fn prop_nv12_and_i420_to_bgra_match_across_50_random_even_dims() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..50 {
        let w = 2 * (8 + (next() % 40) as usize);
        let h = 2 * (8 + (next() % 24) as usize);
        let uv_w = w / 2;
        let uv_h = h / 2;
        let y_len = w * h;
        let uv_len = uv_w * uv_h;

        let y: Vec<u8> = (0..y_len).map(|i| (16 + ((i * 7 + next() as usize) % 210)) as u8).collect();
        let u: Vec<u8> = (0..uv_len).map(|i| (16 + ((i * 11 + next() as usize) % 210)) as u8).collect();
        let v: Vec<u8> = (0..uv_len).map(|i| (16 + ((i * 13 + next() as usize) % 210)) as u8).collect();

        let mut i420_data = Vec::with_capacity(y_len + 2 * uv_len);
        i420_data.extend_from_slice(&y);
        i420_data.extend_from_slice(&u);
        i420_data.extend_from_slice(&v);

        let mut nv12_data = Vec::with_capacity(y_len + w * uv_h);
        nv12_data.extend_from_slice(&y);
        for i in 0..uv_len {
            nv12_data.push(u[i]);
            nv12_data.push(v[i]);
        }

        let bgra_i420 = raw_frame_to_bgra(&RawFrame {
            seq: 0,
            width: w as u32,
            height: h as u32,
            stride: w as u32,
            format: PixelFormat::I420,
            data: i420_data,
            dirty_rects: Vec::new(),
            capture_us: 0,
        })
        .unwrap();
        let bgra_nv12 = raw_frame_to_bgra(&RawFrame {
            seq: 0,
            width: w as u32,
            height: h as u32,
            stride: w as u32,
            format: PixelFormat::Nv12,
            data: nv12_data,
            dirty_rects: Vec::new(),
            capture_us: 0,
        })
        .unwrap();
        assert_eq!(bgra_i420.len(), bgra_nv12.len());
        let mut max_diff = 0u8;
        let mut worst = (0usize, 0usize, [0u8; 4], [0u8; 4]);
        for py in 0..h {
            for px in 0..w {
                let off = (py * w + px) * 4;
                for ch in 0..4 {
                    let d = bgra_i420[off + ch].abs_diff(bgra_nv12[off + ch]);
                    if d > max_diff {
                        max_diff = d;
                        worst = (
                            px,
                            py,
                            bgra_i420[off..off + 4].try_into().unwrap(),
                            bgra_nv12[off..off + 4].try_into().unwrap(),
                        );
                    }
                }
            }
        }
        assert!(
            max_diff <= 2,
            "NV12 vs I420 max diff {max_diff} > 2 at {w}x{h}: worst px=({}, {}) i420={:?} nv12={:?}",
            worst.0, worst.1, worst.2, worst.3
        );
    }
}

#[test]
fn nvenc_color_accuracy_and_cuda_zerocopy_probe() {
    let fixture = HardwareDecoders::acquire();
    // Test primary colors on Solid 256x256 tiles (Turing HEVC NVENC min supported dim is >=144)
    let (w, h) = (256u32, 256u32);
    let primaries: [(&str, [u8; 4]); 4] = [
        ("green", [0, 220, 0, 255]),
        ("magenta", [220, 0, 220, 255]),
        ("red", [0, 0, 220, 255]),
        ("blue", [220, 0, 0, 255]),
    ];
    for &(cname, bgra_px) in &primaries {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for px in buf.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&bgra_px);
        }
        let raw = RawFrame {
            seq: 0,
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Bgra,
            data: buf,
            dirty_rects: Vec::new(),
            capture_us: 100,
        };
        let mut enc = FfmpegH264Encoder::new(EncoderConfig {
            allow_intra_refresh: true,
            width: w,
            height: h,
            fps: 60,
            bitrate_kbps: 8000,
            preference: EncoderPreference::Auto,
            chroma: ChromaFormat::Yuv444,
        })
        .unwrap();
        let pkt = enc.encode(&raw, true).unwrap();
        let mut dec = fixture.open(enc.codec()).unwrap();
        let (d, _) = dec
            .decode_frame_with_timestamps(&pkt, cfg!(any(target_os = "linux", target_os = "windows")))
            .unwrap();
        let cpu = match d {
            DecodedFrame::Cpu(r) => r,
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            DecodedFrame::Cuda(c) => {
                assert_eq!((c.width, c.height), (w, h));
                let cpu = dec.download_cuda_to_cpu(&c).unwrap();
                let recovered = c.download_for_sdl().unwrap();
                assert_eq!(recovered.format, cpu.format);
                assert_eq!(recovered.data, cpu.data);
                cpu
            }
        };
        let out_bgra = raw_frame_to_bgra(&cpu).unwrap();
        let mid = ((h as usize / 2) * w as usize + (w as usize / 2)) * 4;
        let got = &out_bgra[mid..mid + 4];
        for ch in 0..3 {
            assert!(
                got[ch].abs_diff(bgra_px[ch]) <= 24,
                "{cname} ch {ch}: expected ~{}, got {:?}",
                bgra_px[ch],
                got
            );
        }
    }
}

#[derive(Default, Clone, Copy)]
struct StageDurationsUs {
    enc_prep: u64,
    enc_hw: u64,
    enc_total: u64,
    dec_hw: u64,
    cuda_readback: u64,
    avx2_csc: u64,
    dec_total: u64,
}

fn encode_profiled(
    enc: &mut FfmpegH264Encoder,
    frame: &RawFrame,
    force_keyframe: bool,
) -> Result<(EncodedPacket, u64, u64, u64)> {
    let t0 = std::time::Instant::now();
    enc.prepare_input_frame(frame)?;
    let t_prep = t0.elapsed().as_micros() as u64;

    let t1 = std::time::Instant::now();
    enc.input_frame.set_pts(enc.next_pts);
    enc.next_pts += 1;
    if force_keyframe || frame.seq == 0 {
        enc.input_frame.set_pict_type(ffi::AV_PICTURE_TYPE_I);
    } else {
        enc.input_frame.set_pict_type(ffi::AV_PICTURE_TYPE_NONE);
    }
    enc.codec_ctx
        .send_frame(Some(&enc.input_frame))
        .context("send frame to encoder")?;
    let mut out = BytesMut::new();
    let mut is_keyframe = false;
    loop {
        match enc.codec_ctx.receive_packet() {
            Ok(pkt) => {
                if (pkt.flags & ffi::AV_PKT_FLAG_KEY as i32) != 0 {
                    is_keyframe = true;
                }
                if !pkt.data.is_null() && pkt.size > 0 {
                    let slice = unsafe { slice::from_raw_parts(pkt.data, pkt.size as usize) };
                    out.extend_from_slice(slice);
                }
            }
            Err(RsmpegError::EncoderDrainError) => break,
            Err(err) => return Err(err).context("receive packet from encoder"),
        }
    }
    let t_hw = t1.elapsed().as_micros() as u64;
    let t_total = t0.elapsed().as_micros() as u64;

    let payload: Bytes = out.freeze();
    let header = VideoFrameHeader {
        seq: frame.seq,
        width: enc.width,
        height: enc.height,
        codec: enc.codec(),
        chroma: enc.chroma,
        is_keyframe,
        timestamps: FrameTimestamps {
            capture_us: frame.capture_us,
            encode_done_us: unix_now_us(),
            ..Default::default()
        },
        payload_len: u32::try_from(payload.len())?,
    };
    Ok((EncodedPacket { header, payload }, t_prep, t_hw, t_total))
}

fn decode_profiled(
    dec: &mut TestDecoder<'_>,
    packet: &EncodedPacket,
) -> Result<(RawFrame, u64, u64, u64, u64)> {
    let dec = &mut **dec;
    let t0 = std::time::Instant::now();
    let mut av_pkt = AVPacket::new();
    let len_i32 = i32::try_from(packet.payload.len()).context("packet too large")?;
    let alloc_rc = unsafe { ffi::av_new_packet(av_pkt.as_mut_ptr(), len_i32) };
    if alloc_rc < 0 {
        bail!("av_new_packet failed with error {alloc_rc}");
    }
    unsafe {
        slice::from_raw_parts_mut(av_pkt.data, packet.payload.len())
            .copy_from_slice(&packet.payload);
    }
    av_pkt.set_pts(packet.header.seq as i64);
    av_pkt.set_dts(packet.header.seq as i64);

    let t_hw_start = std::time::Instant::now();
    let av_frame = dec.try_decode_packet(&av_pkt)?;
    let t_hw = t_hw_start.elapsed().as_micros() as u64;

    let t_xfer_start = std::time::Instant::now();
    let decoded = if av_frame.format == dec.target_hw_fmt && dec.target_hw_fmt != ffi::AV_PIX_FMT_NONE {
        dec.transfer_hw_frame_to_sw(&av_frame, None)?;
        &dec.sw_frame
    } else {
        &av_frame
    };
    let t_xfer = t_xfer_start.elapsed().as_micros() as u64;
    let t_csc_start = std::time::Instant::now();
    let (raw, _) = dec.output.convert(decoded, packet.header.seq, packet.header.timestamps.capture_us)?;
    let t_csc = t_csc_start.elapsed().as_micros() as u64;
    let t_total = t0.elapsed().as_micros() as u64;
    dec.had_decoded_frame = true;
    dec.last_pkt_w = raw.width;
    dec.last_pkt_h = raw.height;
    Ok((raw, t_hw, t_xfer, t_csc, t_total))
}

fn pct_ms(mut vals: Vec<u64>, pct: usize) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_unstable();
    let idx = ((vals.len() - 1) * pct) / 100;
    vals[idx] as f64 / 1000.0
}

#[test]
fn nvenc_intra_refresh_suppresses_periodic_idr_and_honors_forced_idr() {
    let fixture = HardwareDecoders::acquire();
    if !available_h264_encoders().iter().any(|n| n == "hevc_nvenc") {
        return;
    }
    let mut cap = SyntheticCapturer::new(640, 360);
    let Ok(mut enc) = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 640,
        height: 360,
        fps: 60,
        bitrate_kbps: 8000,
        preference: EncoderPreference::HevcNvenc,
        chroma: ChromaFormat::Yuv444,
    }) else {
        return;
    };
    let mut dec =
        fixture.open(VideoCodec::Hevc).expect("init HEVC decoder");

    let mut keyframe_seqs = Vec::new();
    for seq in 0..90u64 {
        let mut raw = cap.next_frame().unwrap().unwrap();
        raw.seq = seq;
        let force = seq == 45;
        let pkt = enc.encode(&raw, force).expect("encode frame");
        if pkt.header.is_keyframe {
            keyframe_seqs.push(seq);
        }
        let (decoded, _) = dec
            .decode_frame_with_timestamps(&pkt, cfg!(any(target_os = "linux", target_os = "windows")))
            .expect("decode NVENC intra-refresh frame");
        match decoded {
            DecodedFrame::Cpu(r) => assert_eq!(r.seq, seq),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            DecodedFrame::Cuda(c) => assert_eq!(c.seq, seq),
        }
    }
    assert_eq!(
        keyframe_seqs,
        vec![0, 45],
        "NVENC with intra-refresh + no-scenecut should only emit IDRs at seq 0 and explicit PLI (seq 45)"
    );
}

#[test]
#[ignore = "benchmark: 1440p copy and codec profile"]
fn profile_1440p_copy_and_codec_breakdown() {
    let fixture = HardwareDecoders::acquire();
    let mut cap = SyntheticCapturer::new(2560, 1440);
    let mut enc = FfmpegH264Encoder::new(EncoderConfig {
        allow_intra_refresh: true,
        width: 2560,
        height: 1440,
        fps: 60,
        bitrate_kbps: 12000,
        preference: EncoderPreference::Auto,
        chroma: ChromaFormat::Yuv444,
    })
    .expect("init 1440p 4:4:4 encoder");
    let mut dec = fixture.open(enc.codec()).expect("init 1440p decoder");

    let warmup = 10usize;
    let measured = 180usize;
    let mut samples = Vec::with_capacity(measured);
    let mut payload_bytes = 0usize;

    for i in 0..(warmup + measured) {
        let raw = cap.next_frame().unwrap().unwrap();
        let (pkt, enc_prep, enc_hw, enc_total) =
            encode_profiled(&mut enc, &raw, i == 0).expect("encode 1440p frame");
        let (out, dec_hw, cuda_readback, avx2_csc, dec_total) =
            decode_profiled(&mut dec, &pkt).expect("decode 1440p frame");
        dec.recycle_buffer(out.data);
        if i >= warmup {
            payload_bytes += pkt.payload.len();
            samples.push(StageDurationsUs {
                enc_prep,
                enc_hw,
                enc_total,
                dec_hw,
                cuda_readback,
                avx2_csc,
                dec_total,
            });
        }
    }

    let print_stage = |label: &str, f: fn(&StageDurationsUs) -> u64| {
        let v: Vec<u64> = samples.iter().map(f).collect();
        println!(
            "  {label:<16} P50={:>6.2} ms  P95={:>6.2} ms  P99={:>6.2} ms",
            pct_ms(v.clone(), 50),
            pct_ms(v.clone(), 95),
            pct_ms(v, 99)
        );
    };

    let copy_csc_p50 = pct_ms(
        samples.iter().map(|s| s.cuda_readback + s.avx2_csc).collect(),
        50,
    );
    let dec_tot_p50 = pct_ms(samples.iter().map(|s| s.dec_total).collect(), 50);
    let copy_share = if dec_tot_p50 > 0.0 {
        copy_csc_p50 / dec_tot_p50 * 100.0
    } else {
        0.0
    };

    println!(
        "PROFILE_1440P_444 encoder={} decoder={} frames={} avg_pkt_kb={:.1}",
        enc.name(),
        dec.active_backend_name,
        measured,
        payload_bytes as f64 / measured as f64 / 1024.0
    );
    print_stage("enc_prep_bgra", |s| s.enc_prep);
    print_stage("enc_hw", |s| s.enc_hw);
    print_stage("enc_total", |s| s.enc_total);
    print_stage("nvdec_decode", |s| s.dec_hw);
    print_stage("cuda_readback", |s| s.cuda_readback);
    print_stage("avx2_csc", |s| s.avx2_csc);
    print_stage("dec_total", |s| s.dec_total);
    println!(
        "  decode_copy_plus_csc_p50={copy_csc_p50:.2} ms ({copy_share:.1}% of dec_total P50)"
    );
}
