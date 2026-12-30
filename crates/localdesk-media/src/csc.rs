//! Color conversion, parallel YUV stripes and tightly packed BGRA output.

use anyhow::{anyhow, bail, Result};
use localdesk_core::RawFrame;
use localdesk_proto::PixelFormat;
use rsmpeg::avutil::AVFrame;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use std::slice;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub(super) unsafe fn copy_plane_from_avframe(
    src_ptr: *const u8,
    src_stride: usize,
    row_bytes: usize,
    rows: usize,
    dst: &mut [u8],
) {
    if src_stride == row_bytes {
        let len = row_bytes * rows;
        let src = unsafe { slice::from_raw_parts(src_ptr, len) };
        dst[..len].copy_from_slice(src);
        return;
    }
    for y in 0..rows {
        let src_row = unsafe { slice::from_raw_parts(src_ptr.add(y * src_stride), row_bytes) };
        dst[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
    }
}

#[derive(Clone, Copy)]
struct CscJob {
    y_ptr: usize,
    y_stride: usize,
    u_ptr: usize,
    u_stride: usize,
    v_ptr: usize,
    v_stride: usize,
    dst_ptr: usize,
    dst_stride: usize,
    width: usize,
    height: usize,
    is_full_range: bool,
    use_avx2: bool,
}

struct CscState {
    generation: u64,
    remaining: usize,
    job: Option<CscJob>,
}

struct CscPool {
    total_workers: usize,
    call_lock: Mutex<()>,
    shared: Arc<(Mutex<CscState>, Condvar, Condvar)>,
}

struct CscWorkerDoneGuard<'a>(&'a (Mutex<CscState>, Condvar, Condvar));

impl Drop for CscWorkerDoneGuard<'_> {
    fn drop(&mut self) {
        let mut guard = match self.0 .0.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.remaining = guard.remaining.saturating_sub(1);
        if guard.remaining == 0 {
            self.0 .2.notify_one();
        }
    }
}

// Allocate worker IDs on success only. A failed attempt must never leave a hole.
fn spawn_workers(requested: usize, mut spawn: impl FnMut(usize) -> bool) -> usize {
    let mut total = 1;
    for _ in 1..requested {
        if spawn(total) {
            total += 1;
        }
    }
    total
}

fn stripe(height: usize, id: usize, count: usize) -> std::ops::Range<usize> {
    let boundary = |n| (height / count) * n + (height % count) * n / count;
    boundary(id)..boundary(id + 1)
}

fn csc_pool() -> &'static CscPool {
    static POOL: OnceLock<CscPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let requested = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 4);
        let shared = Arc::new((
            Mutex::new(CscState {
                generation: 0,
                remaining: 0,
                job: None,
            }),
            Condvar::new(),
            Condvar::new(),
        ));
        let total_workers_cell = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let total_workers = spawn_workers(requested, |worker_id| {
            let shared_w = Arc::clone(&shared);
            let total_cell = Arc::clone(&total_workers_cell);
            std::thread::Builder::new()
                .name(format!("localdesk-csc-{worker_id}"))
                .spawn(move || {
                    let mut last_gen = 0u64;
                    loop {
                        let job = {
                            let mut guard = match shared_w.0.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            while guard.generation == last_gen {
                                guard = match shared_w.1.wait(guard) {
                                    Ok(g) => g,
                                    Err(p) => p.into_inner(),
                                };
                            }
                            last_gen = guard.generation;
                            guard.job
                        };
                        let _done = CscWorkerDoneGuard(&shared_w);
                        if let Some(job) = job {
                            let tw = total_cell.load(Ordering::Acquire).max(1);
                            // SAFETY: caller validated buffer bounds before dispatching `job` and
                            // holds `call_lock` while workers run on disjoint output row stripes.
                            unsafe {
                                run_csc_stripe(job, worker_id, tw);
                            }
                        }
                    }
                })
                .is_ok()
        });
        total_workers_cell.store(total_workers, Ordering::Release);
        CscPool {
            total_workers,
            call_lock: Mutex::new(()),
            shared,
        }
    })
}

/// SAFETY: caller must guarantee `y/u/v/dst` pointers remain valid and non-aliasing for all rows
/// up to `job.height`, and `total_workers >= 1` with disjoint `worker_id in 0..total_workers`.
unsafe fn run_csc_stripe(job: CscJob, worker_id: usize, total_workers: usize) {
    let y_base = job.y_ptr as *const u8;
    let u_base = job.u_ptr as *const u8;
    let v_base = job.v_ptr as *const u8;
    let dst_base = job.dst_ptr as *mut u8;

    for row in stripe(job.height, worker_id, total_workers) {
        let y_row = unsafe { slice::from_raw_parts(y_base.add(row * job.y_stride), job.width) };
        let u_row = unsafe { slice::from_raw_parts(u_base.add(row * job.u_stride), job.width) };
        let v_row = unsafe { slice::from_raw_parts(v_base.add(row * job.v_stride), job.width) };
        let dst_row =
            unsafe { slice::from_raw_parts_mut(dst_base.add(row * job.dst_stride), job.dst_stride) };
        #[cfg(target_arch = "x86_64")]
        if job.use_avx2 {
            // SAFETY: runtime AVX2 check passed and slices all have `width` / `dst_stride` bytes.
            unsafe {
                yuv444p_row_to_bgra_avx2(y_row, u_row, v_row, job.is_full_range, dst_row);
            }
            continue;
        }
        yuv444p_row_to_bgra_scalar(y_row, u_row, v_row, job.is_full_range, dst_row);
    }
}

#[derive(Clone, Copy)]
pub(super) struct YuvPlane<'a> {
    pub(super) data: &'a [u8],
    pub(super) stride: usize,
}

pub(super) fn plane_len(width: usize, height: usize, stride: usize) -> Result<usize> {
    if width == 0 || height == 0 || stride < width {
        bail!("invalid plane geometry");
    }
    (height - 1).checked_mul(stride).and_then(|n| n.checked_add(width))
        .filter(|&n| n <= isize::MAX as usize).ok_or_else(|| anyhow!("plane overflow"))
}

pub(super) fn yuv444p_to_bgra_bt601(
    y: YuvPlane<'_>,
    u: YuvPlane<'_>,
    v: YuvPlane<'_>,
    (width, height): (usize, usize),
    is_full_range: bool,
    out_bgra: &mut [u8],
) -> Result<&'static str> {
    if width == 0 || height == 0 {
        return Ok("empty");
    }
    let dst_stride = width.checked_mul(4).ok_or_else(|| anyhow!("BGRA stride overflow"))?;
    if out_bgra.len() < plane_len(dst_stride, height, dst_stride)? {
        bail!("truncated BGRA plane");
    }
    for plane in [y, u, v] {
        if plane.data.len() < plane_len(width, height, plane.stride)? {
            bail!("truncated YUV plane");
        }
    }

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let use_avx2 = false;

    let branch = if use_avx2 && width >= 8 { "yuv444_avx2" } else { "yuv444_scalar" };
    let job = CscJob {
        y_ptr: y.data.as_ptr() as usize,
        y_stride: y.stride,
        u_ptr: u.data.as_ptr() as usize,
        u_stride: u.stride,
        v_ptr: v.data.as_ptr() as usize,
        v_stride: v.stride,
        dst_ptr: out_bgra.as_mut_ptr() as usize,
        dst_stride,
        width,
        height,
        is_full_range,
        use_avx2,
    };

    let pool = csc_pool();
    if pool.total_workers <= 1 || width * height < 262_144 || height < pool.total_workers {
        // SAFETY: slice bounds validated above and single-stripe execution owns full output slice.
        unsafe {
            run_csc_stripe(job, 0, 1);
        }
        return Ok(branch);
    }

    let _call_guard = match pool.call_lock.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    {
        let mut guard = match pool.shared.0.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.job = Some(job);
        guard.remaining = pool.total_workers - 1;
        guard.generation = guard.generation.wrapping_add(1);
    }
    pool.shared.1.notify_all();

    // SAFETY: bounds validated above; stripe 0 writes disjoint rows `[0..height/total_workers)`
    // while workers write remaining stripes and `call_lock` holds exclusive access until completion.
    unsafe {
        run_csc_stripe(job, 0, pool.total_workers);
    }

    let mut guard = match pool.shared.0.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    while guard.remaining > 0 {
        guard = match pool.shared.2.wait(guard) {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
    }
    guard.job = None;
    Ok(branch)
}

pub(super) fn yuv444p_row_to_bgra_scalar(
    y_row: &[u8],
    u_row: &[u8],
    v_row: &[u8],
    is_full_range: bool,
    dst_row: &mut [u8],
) {
    let width = y_row.len();
    if is_full_range {
        for x in 0..width {
            let y_s = (y_row[x] as i32) * 65536;
            let d = u_row[x] as i32 - 128;
            let e = v_row[x] as i32 - 128;
            let r = ((y_s + 91881 * e + 32768) >> 16).clamp(0, 255) as u8;
            let g = ((y_s - 22554 * d - 46802 * e + 32768) >> 16).clamp(0, 255) as u8;
            let b = ((y_s + 116130 * d + 32768) >> 16).clamp(0, 255) as u8;
            let p = x * 4;
            dst_row[p] = b;
            dst_row[p + 1] = g;
            dst_row[p + 2] = r;
            dst_row[p + 3] = 255;
        }
    } else {
        for x in 0..width {
            let y_s = (y_row[x] as i32 - 16).max(0) * 76309;
            let d = u_row[x] as i32 - 128;
            let e = v_row[x] as i32 - 128;
            let r = ((y_s + 104597 * e + 32768) >> 16).clamp(0, 255) as u8;
            let g = ((y_s - 25675 * d - 53279 * e + 32768) >> 16).clamp(0, 255) as u8;
            let b = ((y_s + 132201 * d + 32768) >> 16).clamp(0, 255) as u8;
            let p = x * 4;
            dst_row[p] = b;
            dst_row[p + 1] = g;
            dst_row[p + 2] = r;
            dst_row[p + 3] = 255;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn yuv444p_row_to_bgra_avx2(
    y_row: &[u8],
    u_row: &[u8],
    v_row: &[u8],
    is_full_range: bool,
    dst_row: &mut [u8],
) {
    use std::arch::x86_64::*;

    let width = y_row.len();
    debug_assert_eq!(u_row.len(), width);
    debug_assert_eq!(v_row.len(), width);
    debug_assert!(dst_row.len() >= width * 4);

    let y_ptr = y_row.as_ptr();
    let u_ptr = u_row.as_ptr();
    let v_ptr = v_row.as_ptr();
    let dst_ptr = dst_row.as_mut_ptr();

    let c_16 = _mm256_set1_epi32(16);
    let c_128 = _mm256_set1_epi32(128);
    let c_round = _mm256_set1_epi32(32768);
    let zero = _mm256_setzero_si256();
    let c_255 = _mm256_set1_epi32(255);
    let alpha = _mm256_set1_epi32(0xFF00_0000_u32 as i32);

    let (c_y, c_rv, c_gu, c_gv, c_bu) = if is_full_range {
        (
            _mm256_set1_epi32(65536),
            _mm256_set1_epi32(91881),
            _mm256_set1_epi32(22554),
            _mm256_set1_epi32(46802),
            _mm256_set1_epi32(116130),
        )
    } else {
        (
            _mm256_set1_epi32(76309),
            _mm256_set1_epi32(104597),
            _mm256_set1_epi32(25675),
            _mm256_set1_epi32(53279),
            _mm256_set1_epi32(132201),
        )
    };

    let mut x = 0usize;
    while x + 8 <= width {
        let y64 = unsafe { std::ptr::read_unaligned(y_ptr.add(x).cast::<i64>()) };
        let u64 = unsafe { std::ptr::read_unaligned(u_ptr.add(x).cast::<i64>()) };
        let v64 = unsafe { std::ptr::read_unaligned(v_ptr.add(x).cast::<i64>()) };

        let y_raw = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(y64));
        let u_raw = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(u64));
        let v_raw = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(v64));

        let y_s = if is_full_range {
            _mm256_slli_epi32::<16>(y_raw)
        } else {
            let y_adj = _mm256_max_epi32(_mm256_sub_epi32(y_raw, c_16), zero);
            _mm256_mullo_epi32(y_adj, c_y)
        };
        let d = _mm256_sub_epi32(u_raw, c_128);
        let e = _mm256_sub_epi32(v_raw, c_128);

        let y_round = _mm256_add_epi32(y_s, c_round);
        let r_acc = _mm256_add_epi32(y_round, _mm256_mullo_epi32(e, c_rv));
        let g_acc = _mm256_sub_epi32(
            _mm256_sub_epi32(y_round, _mm256_mullo_epi32(d, c_gu)),
            _mm256_mullo_epi32(e, c_gv),
        );
        let b_acc = _mm256_add_epi32(y_round, _mm256_mullo_epi32(d, c_bu));

        let r = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32::<16>(r_acc), zero), c_255);
        let g = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32::<16>(g_acc), zero), c_255);
        let b = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32::<16>(b_acc), zero), c_255);

        let bg = _mm256_or_si256(b, _mm256_slli_epi32::<8>(g));
        let ra = _mm256_or_si256(_mm256_slli_epi32::<16>(r), alpha);
        let px = _mm256_or_si256(bg, ra);

        unsafe {
            _mm256_storeu_si256(dst_ptr.add(x * 4).cast::<__m256i>(), px);
        }
        x += 8;
    }

    if x < width {
        yuv444p_row_to_bgra_scalar(&y_row[x..], &u_row[x..], &v_row[x..], is_full_range, &mut dst_row[x * 4..]);
    }
}

/// Converts a decoded `RawFrame` (`Bgra` or `I420`) into a tightly packed
/// `PixelFormat::Bgra` buffer (`width * height * 4` bytes).
pub fn raw_frame_to_bgra(frame: &RawFrame) -> Result<Vec<u8>> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| anyhow!("BGRA row_bytes overflow"))?;
    plane_len(row_bytes, h, row_bytes)?;
    i32::try_from(row_bytes)?;
    i32::try_from(h)?;
    match frame.format {
        PixelFormat::Bgra => {
            let src_stride = frame.stride as usize;
            if src_stride < row_bytes {
                bail!("BGRA stride {src_stride} smaller than row_bytes {row_bytes}");
            }
            let needed = src_stride
                .checked_mul(h)
                .ok_or_else(|| anyhow!("BGRA stride overflow"))?;
            if frame.data.len() < needed {
                bail!("BGRA buffer truncated");
            }
            if src_stride == row_bytes {
                Ok(frame.data[..h * row_bytes].to_vec())
            } else {
                let mut out = Vec::with_capacity(h * row_bytes);
                for y in 0..h {
                    let start = y * src_stride;
                    out.extend_from_slice(&frame.data[start..start + row_bytes]);
                }
                Ok(out)
            }
        }
        PixelFormat::I420 => {
            if !frame.width.is_multiple_of(2) || !frame.height.is_multiple_of(2) {
                bail!("I420 frame dimensions {}x{} must be even", frame.width, frame.height);
            }
            let uv_w = w / 2;
            let uv_h = h / 2;
            let y_len = w
                .checked_mul(h)
                .ok_or_else(|| anyhow!("I420 dimension overflow"))?;
            let uv_len = uv_w * uv_h;
            if frame.data.len() < y_len + 2 * uv_len {
                bail!("I420 buffer truncated");
            }
            let mut src_frame = AVFrame::new();
            src_frame.set_width(frame.width as i32);
            src_frame.set_height(frame.height as i32);
            src_frame.set_format(ffi::AV_PIX_FMT_YUV420P);
            src_frame.get_buffer(32)?;
            unsafe {
                copy_raw_plane_to_avframe(&frame.data[..y_len], w, h, src_frame.data[0], usize::try_from(src_frame.linesize[0])?)?;
                copy_raw_plane_to_avframe(&frame.data[y_len..y_len + uv_len], uv_w, uv_h, src_frame.data[1], usize::try_from(src_frame.linesize[1])?)?;
                copy_raw_plane_to_avframe(&frame.data[y_len + uv_len..y_len + 2 * uv_len], uv_w, uv_h, src_frame.data[2], usize::try_from(src_frame.linesize[2])?)?;
            }
            scale_avframe_to_tight_bgra(&src_frame, w, h, row_bytes, ffi::AV_PIX_FMT_YUV420P, "I420->BGRA")
        }
        PixelFormat::Nv12 => {
            if !frame.width.is_multiple_of(2) || !frame.height.is_multiple_of(2) {
                bail!(
                    "NV12 frame dimensions {}x{} must be even",
                    frame.width,
                    frame.height
                );
            }
            let uv_h = h / 2;
            let y_len = w
                .checked_mul(h)
                .ok_or_else(|| anyhow!("NV12 dimension overflow"))?;
            let uv_len = w
                .checked_mul(uv_h)
                .ok_or_else(|| anyhow!("NV12 UV dimension overflow"))?;
            if frame.data.len() < y_len + uv_len {
                bail!("NV12 buffer truncated");
            }
            let mut src_frame = AVFrame::new();
            src_frame.set_width(frame.width as i32);
            src_frame.set_height(frame.height as i32);
            src_frame.set_format(ffi::AV_PIX_FMT_NV12);
            src_frame.get_buffer(32)?;
            unsafe {
                copy_raw_plane_to_avframe(&frame.data[..y_len], w, h, src_frame.data[0], usize::try_from(src_frame.linesize[0])?)?;
                copy_raw_plane_to_avframe(&frame.data[y_len..y_len + uv_len], w, uv_h, src_frame.data[1], usize::try_from(src_frame.linesize[1])?)?;
            }
            scale_avframe_to_tight_bgra(&src_frame, w, h, row_bytes, ffi::AV_PIX_FMT_NV12, "NV12->BGRA")
        }
        other => bail!("raw_frame_to_bgra does not support pixel format {other:?}"),
    }
}

unsafe fn copy_raw_plane_to_avframe(
    src: &[u8],
    row_bytes: usize,
    rows: usize,
    dst_ptr: *mut u8,
    dst_stride: usize,
) -> Result<()> {
    plane_len(row_bytes, rows, dst_stride)?;
    for y in 0..rows {
        let src_row = &src[y * row_bytes..(y + 1) * row_bytes];
        let dst_row = unsafe { slice::from_raw_parts_mut(dst_ptr.add(y * dst_stride), row_bytes) };
        dst_row.copy_from_slice(src_row);
    }
    Ok(())
}

fn scale_avframe_to_tight_bgra(
    src_frame: &AVFrame,
    w: usize,
    h: usize,
    row_bytes: usize,
    src_fmt: ffi::AVPixelFormat,
    label: &str,
) -> Result<Vec<u8>> {
    let mut sws = SwsContext::get_context(
        w as i32,
        h as i32,
        src_fmt,
        w as i32,
        h as i32,
        ffi::AV_PIX_FMT_BGRA,
        // Use full horizontal chroma interpolation for RGB output. The
        // reduced precision path truncates dark limited-range BT.601 values
        // even on uniform patches (e.g. YUV 36/131/126 turns into BGR 29/22/19).
        (ffi::SWS_BILINEAR | ffi::SWS_ACCURATE_RND | ffi::SWS_FULL_CHR_H_INT) as _,
        None,
        None,
        None,
    )
    .ok_or_else(|| anyhow!("failed to create {label} SwsContext"))?;
    let mut dst_frame = AVFrame::new();
    dst_frame.set_width(w as i32);
    dst_frame.set_height(h as i32);
    dst_frame.set_format(ffi::AV_PIX_FMT_BGRA);
    dst_frame.get_buffer(32)?;
    sws.scale_frame(src_frame, 0, h as i32, &mut dst_frame)?;
    let mut out = vec![0u8; h * row_bytes];
    unsafe {
        copy_plane_from_avframe(
            dst_frame.data[0],
            usize::try_from(dst_frame.linesize[0])?,
            row_bytes,
            h,
            &mut out,
        );
    }
    Ok(out)
}

#[cfg(test)]
#[test]
fn ce_compact_stripes() {
    for mask in 0..8 {
        let mut ids = vec![0];
        let mut attempt = 0;
        let count = spawn_workers(4, |id| {
            let ok = mask & (1 << attempt) != 0;
            attempt += 1;
            if ok { ids.push(id); }
            ok
        });
        assert_eq!(ids.iter().flat_map(|&id| stripe(13, id, count)).collect::<Vec<_>>(), (0..13).collect::<Vec<_>>());
    }
}

#[cfg(test)]
#[test]
fn ce_plane_spans() {
    let p = YuvPlane { data: &[], stride: usize::MAX };
    assert!(matches!(yuv444p_to_bgra_bt601(p,p,p,(0,0),false,&mut []), Ok("empty")));
    assert!(yuv444p_to_bgra_bt601(p,p,p,(1,2),false,&mut [0;8]).is_err());
    assert!(yuv444p_to_bgra_bt601(p,p,p,(usize::MAX,1),false,&mut []).is_err());
}
