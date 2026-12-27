//! Compare identical source writes and synchronous DesktopEncoder calls on one session.
use super::*;
use crate::decoder_fixture::HardwareDecoders;
use crate::{raw_frame_to_bgra, ActiveEncoder, BackendChoice, DesktopEncoder};
use localdesk_core::{
    evaluate_bgra_quality, CapturedFrame, FineTextCapturer, GpuRawFrame, PinnedFramePool,
    ScreenCapturer, VideoDecoder, VideoEncoder,
};
use std::sync::atomic::Ordering;
use std::time::Instant;

fn stage(pool: &dyn PinnedFramePool, source: &RawFrame) -> Result<CapturedFrame> {
    let mut buffer = pool.acquire(source.data.len()).context("no pinned slot")?;
    buffer.as_mut_slice().copy_from_slice(&source.data);
    Ok(CapturedFrame::Gpu(GpuRawFrame {
        seq: source.seq, width: source.width, height: source.height, stride: source.stride,
        format: source.format, dirty_rects: Vec::new(), capture_us: source.capture_us,
        surface: buffer.into_surface(),
    }))
}

fn verify_packet(enc: &DesktopEncoder, packet: &EncodedPacket, seq: u64) {
    assert_eq!(enc.name(), "native_hevc_nvenc");
    assert_eq!(packet.header.codec, VideoCodec::Hevc);
    assert_eq!(packet.header.chroma, ChromaFormat::Yuv444);
    assert_eq!(packet.header.seq, seq);
    assert!(!packet.payload.is_empty());
}

#[test]
#[ignore = "requires Linux CUDA and HEVC 4:4:4 NVENC"]
fn cached_idr_reuses_only_the_current_pinned_input() -> Result<()> {
    let cfg = EncoderConfig {
        allow_intra_refresh: true,
        width: 2560, height: 1440, fps: 60, bitrate_kbps: 12_000,
        preference: EncoderPreference::HevcNvenc, chroma: ChromaFormat::Yuv444,
    };
    let mut src = FineTextCapturer::new(cfg.width, cfg.height);
    let text = src.next_frame()?.context("text")?;
    // Deliberately collide on sequence and timestamp while changing pixels.
    let mut dark = text.clone();
    dark.data.fill(32);
    let run = |cached: bool| -> Result<Vec<Bytes>> {
        let mut enc = DesktopEncoder::open(cfg, BackendChoice::Native, None)?;
        let ActiveEncoder::Native(native) = &enc.active else { bail!("native required") };
        let counts = native.ready.cuda().context("CUDA backend")?.counts.clone();
        let pool = enc.pinned_frame_pool().context("no pool")?;
        let held = Arc::new(stage(pool.as_ref(), &text)?);
        let mut result = Vec::new();
        for (i, source) in [&text, &text, &dark, &text, &dark, &text, &text, &text].into_iter().enumerate() {
            match i {
                1 => enc.update_rate(8400)?,
                6 => enc.update_rate(12_000)?,
                7 => enc.rebuild(cfg)?,
                _ => {}
            }
            let packet = if i == 4 || !cached {
                enc.encode(source, true)?
            } else if i == 2 {
                enc.encode_captured(&stage(pool.as_ref(), source)?, true)?
            } else {
                enc.encode_shared(&held, true)?
            };
            verify_packet(&enc, &packet, text.seq);
            assert!(packet.header.is_keyframe);
            assert_eq!(packet.header.timestamps.capture_us, text.capture_us);
            result.push(packet.payload);
        }
        let uploads = counts.uploads.load(Ordering::Relaxed);
        assert_eq!(uploads, if cached { 6 } else { 8 });
        drop(held);
        drop(enc);
        drop(pool);
        assert_eq!(counts.host_alloc.load(Ordering::Relaxed), counts.host_free.load(Ordering::Relaxed));
        assert_eq!(counts.device_alloc.load(Ordering::Relaxed), counts.device_free.load(Ordering::Relaxed));
        Ok(result)
    };
    let reference = run(false)?;
    for (i, packet) in run(true)?.iter().enumerate() {
        assert!(packet == &reference[i], "different bitstream at IDR {i}");
    }
    Ok(())
}

// Keep NVDEC teardown and reconfiguration outside NVENC submission and timing.
// Retain compressed packets, not 180 full-size staging leases.
struct QualityRun {
    packets: Vec<EncodedPacket>,
    reference: RawFrame,
}

fn encode_quality(enc: &mut DesktopEncoder, pool: &dyn PinnedFramePool) -> Result<QualityRun> {
    let (width, height) = enc.output_resolution();
    let mut src = FineTextCapturer::new(width, height);
    let mut packets = Vec::with_capacity(180);
    let mut reference = None;
    for _ in 0..180 {
        let source = src.next_frame()?.context("FineText frame")?;
        let packet = enc.encode_captured(&stage(pool, &source)?, false)?;
        verify_packet(enc, &packet, source.seq);
        packets.push(packet);
        reference = Some(source);
    }
    eprintln!("{width}x{height} native_hevc_nvenc encoded={}", packets.len());
    Ok(QualityRun { packets, reference: reference.context("no input")? })
}

fn verify_quality(fixture: &HardwareDecoders, runs: [QualityRun; 2]) -> Result<()> {
    let mut dec = fixture.open(VideoCodec::Hevc)?;
    for QualityRun { packets, reference } in runs {
        let (width, height) = (reference.width, reference.height);
        assert_eq!(packets.len(), 180);
        assert!(packets[0].header.is_keyframe);
        for (i, packet) in packets.iter().enumerate() {
            let raw = dec.decode(packet)?;
            assert_eq!(dec.name(), "hevc-cuda");
            assert_eq!((raw.width, raw.height, raw.seq), (width, height, i as u64));
            if i == 179 {
                let ssim = evaluate_bgra_quality(
                    &reference.data, &raw_frame_to_bgra(&raw)?, width, height,
                ).ssim_luma;
                eprintln!("{width}x{height} hevc-cuda decoded=180 final SSIM={ssim:.8}");
                assert!(ssim >= 0.999);
            }
            dec.recycle_buffer(raw.data);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
struct Timing {
    encode_ns: u128,
    total_ns: u128,
}

fn percentiles(samples: &[Timing]) -> [Timing; 2] {
    assert_eq!(samples.len(), 600);
    let mut encode: Vec<_> = samples.iter().map(|s| s.encode_ns).collect();
    let mut total: Vec<_> = samples.iter().map(|s| s.total_ns).collect();
    encode.sort_unstable();
    total.sort_unstable();
    [299, 569].map(|i| Timing { encode_ns: encode[i], total_ns: total[i] })
}

fn benchmark(enc: &mut DesktopEncoder, pool: &dyn PinnedFramePool) -> Result<bool> {
    let (w, h) = enc.output_resolution();
    let mut src = FineTextCapturer::new(w, h);
    let mut source = src.next_frame()?.context("source")?;
    let mut pageable = Some(source.clone());
    let mut samples = [Vec::with_capacity(600), Vec::with_capacity(600)];
    let mut seq = 180;
    // The source models an already mapped SHM buffer. Reuse both destinations.
    // Repeat the same 120-frame motion for each arm, reversing order each round.
    for round in 0..=5 {
        let order = if round % 2 == 0 { [1, 0] } else { [0, 1] };
        for arm in order {
            for i in 0..120 {
                source.seq = seq;
                source.capture_us = unix_now_us();
                let x = i * (w as usize - 64) / 120;
                for row in source.data.chunks_exact_mut(w as usize * 4).take(32) {
                    row.fill(32);
                    row[x * 4..(x + 64) * 4].fill(224);
                }
                let start = Instant::now();
                let frame = if arm == 1 {
                    stage(pool, &source)?
                } else {
                    let mut pageable = pageable.take().context("CPU recycling buffer")?;
                    pageable.seq = seq;
                    pageable.capture_us = source.capture_us;
                    pageable.data.copy_from_slice(&source.data);
                    CapturedFrame::Cpu(pageable)
                };
                let upload = Instant::now();
                let packet = enc.encode_captured(&frame, false)?;
                let end = Instant::now();
                let timing = Timing {
                    encode_ns: (end - upload).as_nanos(),
                    total_ns: (end - start).as_nanos(),
                };
                verify_packet(enc, &packet, seq);
                seq += 1;
                if let CapturedFrame::Cpu(raw) = frame {
                    pageable = Some(raw);
                }
                if round != 0 {
                    samples[arm].push(timing);
                }
            }
        }
    }
    let [cpu, pinned] = samples.each_ref().map(|s| percentiles(s));
    for (arm, times) in ["pageable", "pinned"].into_iter().zip(&samples) {
        for (i, t) in times.iter().enumerate() {
            eprintln!("sample,{h},{arm},{},{},{},{}", i / 120 + 1, i % 120, t.encode_ns, t.total_ns);
        }
    }
    eprintln!("{w}x{h} 5x120 P50/P95 pageable={cpu:?} pinned={pinned:?}");
    Ok(pinned[0].encode_ns < cpu[0].encode_ns && pinned[1].encode_ns <= cpu[1].encode_ns
        && pinned[0].total_ns < cpu[0].total_ns && pinned[1].total_ns <= cpu[1].total_ns)
}

#[test]
#[ignore = "requires Linux CUDA NVENC/NVDEC, run in release mode in isolation"]
fn native_pinned_staging_hardware() -> Result<()> {
    let fixture = HardwareDecoders::acquire();
    let cfg = EncoderConfig {
        allow_intra_refresh: true,
        width: 1920, height: 1080, fps: 60, bitrate_kbps: 12_000,
        preference: EncoderPreference::HevcNvenc, chroma: ChromaFormat::Yuv444,
    };
    let mut enc = DesktopEncoder::open(cfg, BackendChoice::Native, None)?;
    let ActiveEncoder::Native(native) = &enc.active else { bail!("native required") };
    let cuda = native.ready.cuda().context("CUDA backend")?;
    let counts = cuda.counts.clone();
    let context = Arc::downgrade(cuda);
    let pool = enc.pinned_frame_pool().context("CUDA host allocation unavailable")?;
    let hd = encode_quality(&mut enc, pool.as_ref())?;
    benchmark(&mut enc, pool.as_ref())?;
    enc.rebuild(EncoderConfig { width: 2560, height: 1440, ..cfg })?;
    assert!(Arc::ptr_eq(&pool, &enc.pinned_frame_pool().context("pool after resize")?));
    let qhd = encode_quality(&mut enc, pool.as_ref())?;
    let gain = benchmark(&mut enc, pool.as_ref())?;
    enc.rebuild(cfg)?;
    let source = FineTextCapturer::new(cfg.width, cfg.height).next_frame()?.context("resize")?;
    let held = stage(pool.as_ref(), &source)?;
    let packet = enc.encode_captured(&held, true)?;
    verify_packet(&enc, &packet, source.seq);
    drop(enc);
    drop(pool);
    assert_eq!(context.strong_count(), 1);
    drop(held);
    assert!(context.upgrade().is_none());
    let host = (counts.host_alloc.load(Ordering::Relaxed), counts.host_free.load(Ordering::Relaxed));
    let device = (counts.device_alloc.load(Ordering::Relaxed), counts.device_free.load(Ordering::Relaxed));
    eprintln!("resize=1080->1440->1080 alloc/free host={host:?} device={device:?}");
    assert_eq!(host, (3, 3));
    assert_eq!(device, (3, 3));
    verify_quality(&fixture, [hd, qhd])?;
    assert!(gain, "1440p pinned must improve both P50s without regressing either P95");
    Ok(())
}
