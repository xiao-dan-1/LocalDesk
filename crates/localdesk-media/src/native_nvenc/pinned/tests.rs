use super::*;
use crate::{BackendChoice, DesktopEncoder, EncoderConfig, EncoderPreference};
use anyhow::Context;
use localdesk_core::{CapturedFrame, GpuRawFrame, VideoEncoder};
use localdesk_proto::{ChromaFormat, PixelFormat};

type Events = Arc<Mutex<Vec<(&'static str, usize)>>>;

#[derive(Default)]
struct MockCuda {
    events: Events,
}

impl MockCuda {
    fn record(&self, operation: &'static str, bytes: usize) {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).push((operation, bytes));
    }
}

impl Drop for MockCuda {
    fn drop(&mut self) {
        self.record("destroy_ctx", 0);
    }
}

// SAFETY: each allocation is a disjoint boxed byte slice retained until free_host.
unsafe impl HostOps for MockCuda {
    fn allocate_host(&self, bytes: usize) -> Option<NonNull<u8>> {
        if bytes == 1 {
            return None;
        }
        self.record("alloc_host", bytes);
        Some(NonNull::from(Box::leak(vec![0; bytes].into_boxed_slice())).cast())
    }

    // SAFETY: the caller returns the original allocation and size exactly once.
    unsafe fn free_host(&self, ptr: NonNull<u8>, bytes: usize) {
        let slice = std::ptr::slice_from_raw_parts_mut(ptr.as_ptr(), bytes);
        // SAFETY: the block returns its original leaked Box once, with its exact length.
        drop(unsafe { Box::from_raw(slice) });
        self.record("free_host", bytes);
    }
}

fn mock() -> (CudaPinnedPool<MockCuda>, Events) {
    let cu = Arc::new(MockCuda::default());
    let events = cu.events.clone();
    (CudaPinnedPool::new(cu), events)
}

fn history(events: &Events) -> Vec<(&'static str, usize)> {
    events.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[test]
fn pinned_pool_reuses_slots_and_respects_cap() -> Result<()> {
    let (pool, events) = mock();
    assert!(pool.acquire(0).is_none() && pool.acquire(1).is_none());
    for _ in 0..100 {
        let mut leases = Vec::new();
        for _ in 0..3 {
            let mut lease = pool.acquire(4096).context("missing slot")?;
            assert_eq!(lease.as_mut_slice().len(), 4096);
            leases.push(lease.into_surface());
        }
        assert!(pool.acquire(4096).is_none());
    }
    assert_eq!(history(&events), vec![("alloc_host", 4096); 3]);
    drop(pool);
    let log = history(&events);
    assert_eq!(&log[3..6], &[("free_host", 4096); 3]);
    assert_eq!(&log[6..], &[("destroy_ctx", 0)]);
    Ok(())
}

#[test]
fn pinned_pool_resize_releases_old_slots_and_allocates_new() -> Result<()> {
    let (pool, events) = mock();
    let sizes = [1920 * 1080 * 4, 2560 * 1440 * 4, 1280 * 720 * 4];
    let mut expected = Vec::new();
    for bytes in sizes {
        let a = pool.acquire(bytes).context("first allocation")?;
        let mut b = pool.acquire(bytes).context("second allocation")?;
        assert_eq!(b.as_mut_slice().len(), bytes);
        expected.extend([("alloc_host", bytes); 2]);
        assert_eq!(history(&events), expected);
        drop((a, b));
        expected.extend([("free_host", bytes); 2]);
    }
    drop(pool);
    expected.push(("destroy_ctx", 0));
    assert_eq!(history(&events), expected);

    let (pool, events) = mock();
    let held = pool.acquire(64).context("old size")?.into_surface();
    let a = pool.acquire(128).context("new size")?;
    let b = pool.acquire(128).context("new size")?;
    assert!(pool.acquire(128).is_none());
    drop(held);
    assert_eq!(history(&events).last(), Some(&("free_host", 64)));
    drop((a, b, pool));
    assert_eq!(history(&events).len(), 7);
    Ok(())
}

#[test]
fn pinned_surface_drop_order_frees_host_before_cuda_ctx_destroy() -> Result<()> {
    let encoder_context = Arc::new(MockCuda::default());
    let events = encoder_context.events.clone();
    let pool = CudaPinnedPool::new(encoder_context.clone());
    let first = pool.acquire(256).context("staging")?.into_surface();
    let last = first.clone();
    drop(encoder_context);
    drop(pool);
    drop(first);
    assert_eq!(history(&events), [("alloc_host", 256)]);
    std::thread::spawn(move || drop(last)).join().map_err(|_| anyhow::anyhow!("drop failed"))?;
    assert_eq!(history(&events), [
        ("alloc_host", 256), ("free_host", 256), ("destroy_ctx", 0),
    ]);
    Ok(())
}

#[test]
fn pinned_surface_fallback_to_ffmpeg_and_cpu_frame_matches_bytes() -> Result<()> {
    let (pool, events) = mock();
    // Keep the same 57,600 pixels and rate budget, but use a single slice.
    // With sliced threads, two CPU encodes of the very same input can
    // differ under VBV, which would obscure buffer conversion errors.
    let cfg = EncoderConfig {
        allow_intra_refresh: true,
        width: 960, height: 60, fps: 60, bitrate_kbps: 4000,
        preference: EncoderPreference::X264, chroma: ChromaFormat::Yuv444,
    };
    let bytes = (cfg.width * cfg.height * 4) as usize;
    let source: Vec<u8> = (0..bytes).map(|i| (i ^ (i >> 9)) as u8).collect();
    let mut buffer = pool.acquire(bytes).context("staging")?;
    buffer.as_mut_slice().copy_from_slice(&source);
    let gpu = GpuRawFrame {
        seq: 1, width: cfg.width, height: cfg.height, stride: cfg.width * 4,
        format: PixelFormat::Bgra, dirty_rects: vec![], capture_us: 1,
        surface: buffer.into_surface(),
    };
    drop(pool);
    assert_eq!(gpu.surface.pinned_bgra(), Some(source.as_slice()));
    let raw = gpu.to_cpu_raw_frame()?;
    assert_eq!(raw.data, source);
    let mut ff = DesktopEncoder::open(cfg, BackendChoice::Ffmpeg, None)?;
    assert!(ff.pinned_frame_pool().is_none());
    assert_eq!(ff.name(), "libx264");
    let packet = ff.encode_shared(&Arc::new(CapturedFrame::Gpu(gpu)), true)?;
    let reference = DesktopEncoder::open(cfg, BackendChoice::Ffmpeg, None)?.encode(&raw, true)?;
    assert!(!packet.payload.is_empty());
    assert_eq!(packet.payload, reference.payload);
    assert_eq!(history(&events).last(), Some(&("destroy_ctx", 0)));
    Ok(())
}

#[test]
fn shared_input_retains_pinned_pixels_after_pool_retirement() -> Result<()> {
    let (pool, events) = mock();
    let mut buffer = pool.acquire(64 * 4 * 64).context("staging")?;
    let pixels = buffer.as_mut_slice();
    pixels.fill(0x55);
    let pointer = pixels.as_ptr();
    let mut gpu = GpuRawFrame {
        seq: 0,
        width: 64,
        height: 64,
        stride: 64 * 4,
        format: PixelFormat::Bgra,
        dirty_rects: vec![],
        capture_us: 1,
        surface: buffer.into_surface(),
    };
    gpu.stride += 4;
    let invalid = Arc::new(CapturedFrame::Gpu(gpu.clone()));
    assert!(crate::ffmpeg_input::shared_bgra_frame(&invalid).is_err());
    drop(invalid);
    gpu.stride -= 4;
    let frame = Arc::new(CapturedFrame::Gpu(gpu));
    let mut input = crate::ffmpeg_input::shared_bgra_frame(&frame)?.context("pinned input")?;
    assert_eq!(input.data[0].cast_const(), pointer);
    drop(frame);
    drop(pool);
    assert_eq!(history(&events).len(), 1);
    input.make_writable()?;
    assert_ne!(input.data[0].cast_const(), pointer);
    assert_eq!(history(&events).last(), Some(&("destroy_ctx", 0)));
    Ok(())
}

#[test]
#[ignore = "requires HEVC NVENC 4:4:4"]
fn measured_shared_pinned_fallback() -> Result<()> {
    use localdesk_core::{ScreenCapturer, SyntheticCapturer};
    use std::time::Instant;

    for (width, height) in [(1920, 1080), (2560, 1440)] {
        let cfg = EncoderConfig {
            allow_intra_refresh: true,
            width,
            height,
            fps: 60,
            bitrate_kbps: 12_000,
            preference: EncoderPreference::HevcNvenc,
            chroma: ChromaFormat::Yuv444,
        };
        // Use actual CUDA host allocations, even after retiring the native
        // encoder, as happens when the active session falls back to FFmpeg.
        let pool = DesktopEncoder::open(cfg, BackendChoice::Native, None)?
            .pinned_frame_pool()
            .context("CUDA pinned memory unavailable")?;
        let mut source = SyntheticCapturer::new(width, height);
        let mut copied = DesktopEncoder::open(cfg, BackendChoice::Ffmpeg, None)?;
        let mut shared = DesktopEncoder::open(cfg, BackendChoice::Ffmpeg, None)?;
        assert_eq!(copied.name(), "hevc_nvenc");
        for seq in 0..68 {
            let raw = source.next_frame()?.context("synthetic frame")?;
            let mut buffer = pool.acquire(raw.data.len()).context("staging")?;
            buffer.as_mut_slice().copy_from_slice(&raw.data);
            let frame = Arc::new(CapturedFrame::Gpu(GpuRawFrame {
                seq,
                width,
                height,
                stride: raw.stride,
                format: PixelFormat::Bgra,
                dirty_rects: vec![],
                capture_us: raw.capture_us,
                surface: buffer.into_surface(),
            }));
            source.recycle_frame_buffer(raw.data);
            // Explicit encode_captured follows the old download + AVFrame copy path.
            let mut one = |share: bool| -> Result<_> {
                let start = Instant::now();
                let packet = if share {
                    shared.encode_shared(&frame, seq % 17 == 0)?
                } else {
                    copied.encode_captured(&frame, seq % 17 == 0)?
                };
                Ok((packet, start.elapsed().as_micros()))
            };
            let reverse = seq % 2 == 1;
            let first = one(reverse)?;
            let second = one(!reverse)?;
            let ((a, before), (b, after)) = if reverse {
                (second, first)
            } else {
                (first, second)
            };
            assert_eq!(a.header.is_keyframe, b.header.is_keyframe);
            assert!(a.payload == b.payload, "mismatch on {height}p at {seq}");
            eprintln!("PIXELS {height} {seq} {before} {after}");
        }
    }
    Ok(())
}
