//! Color conversion, parallel YUV stripes and tightly packed BGRA output.

use anyhow::{anyhow, bail, Result};
use localdesk_core::RawFrame;
use localdesk_proto::PixelFormat;
use std::slice;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// Copy active pixels only. Both spans must come from disjoint allocations.
/// SAFETY: dst must be writable for the supplied rows and positive stride.
pub(super) unsafe fn copy_rows(
    src: YuvPlane<'_>, dst: *mut u8, pitch: usize, width: usize, height: usize,
) -> Result<()> {
    let needed = plane_len(width, height, src.stride)?;
    plane_len(width, height, pitch)?;
    if dst.is_null() || src.data.len() < needed {
        bail!("missing or truncated plane");
    }
    let (rows, bytes) = if src.stride == width && pitch == width {
        (1, needed)
    } else {
        (height, width)
    };
    for row in 0..rows {
        // SAFETY: checked spans above, no references to uninitialized FFmpeg padding.
        unsafe {
            std::ptr::copy_nonoverlapping(src.data.as_ptr().add(row * src.stride),
                dst.add(row * pitch), bytes);
        }
    }
    Ok(())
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

/// Keeps the shared job alive until every worker has stopped touching its raw slices.
/// This guard is deliberately installed before stripe zero runs, so an unwind in the
/// caller thread cannot release the borrowed input or output buffers early.
struct PoolWaitGuard<'a> {
    shared: &'a (Mutex<CscState>, Condvar, Condvar),
}

impl Drop for PoolWaitGuard<'_> {
    fn drop(&mut self) {
        let mut guard = match self.shared.0.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        while guard.remaining > 0 {
            guard = match self.shared.2.wait(guard) {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
        }
        guard.job = None;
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

    let _wait_guard = PoolWaitGuard {
        shared: &pool.shared,
    };

    // SAFETY: bounds validated above; stripe 0 writes disjoint rows `[0..height/total_workers)`
    // while workers write remaining stripes and `call_lock` holds exclusive access until the
    // stack guard has waited for every worker.
    unsafe {
        run_csc_stripe(job, 0, pool.total_workers);
    }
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

/// Converts a decoded `RawFrame` (BGRA or tightly packed NV12/I420) into a tightly packed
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
        PixelFormat::I420 | PixelFormat::Nv12 => {
            if !w.is_multiple_of(2) || !h.is_multiple_of(2) {
                bail!("4:2:0 requires even dimensions");
            }
            // The checked four-byte output span above also bounds the 1.5-byte input.
            let y_len = w * h;
            if frame.data.len() < y_len + y_len / 2 {
                bail!("truncated 4:2:0 frame");
            }
            Ok(convert_420(&frame.data, w, h, frame.format == PixelFormat::Nv12))
        }
        other => bail!("raw_frame_to_bgra does not support pixel format {other:?}"),
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn pack_channel<const SHIFT: i32>(
    lo: std::arch::x86_64::__m256i,
    hi: std::arch::x86_64::__m256i,
    round: std::arch::x86_64::__m256i,
) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let lo = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(lo, round));
    let hi = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(hi, round));
    let v32 = _mm256_packus_epi32(lo, hi);
    let v16 = _mm256_packus_epi16(v32, v32);
    let l = _mm256_castsi256_si128(v16);
    let h = _mm256_extracti128_si256::<1>(v16);
    _mm_unpacklo_epi64(l, h)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn store16_bgra(
    b: std::arch::x86_64::__m128i,
    g: std::arch::x86_64::__m128i,
    r: std::arch::x86_64::__m128i,
    dst: *mut u8,
) {
    use std::arch::x86_64::*;
    unsafe {
        let alpha = _mm_set1_epi8(-1);
        let bg_lo = _mm_unpacklo_epi8(b, g);
        let bg_hi = _mm_unpackhi_epi8(b, g);
        let ra_lo = _mm_unpacklo_epi8(r, alpha);
        let ra_hi = _mm_unpackhi_epi8(r, alpha);
        let p0 = _mm_unpacklo_epi16(bg_lo, ra_lo);
        let p1 = _mm_unpackhi_epi16(bg_lo, ra_lo);
        let p2 = _mm_unpacklo_epi16(bg_hi, ra_hi);
        let p3 = _mm_unpackhi_epi16(bg_hi, ra_hi);
        _mm_storeu_si128(dst as *mut __m128i, p0);
        _mm_storeu_si128(dst.add(16) as *mut __m128i, p1);
        _mm_storeu_si128(dst.add(32) as *mut __m128i, p2);
        _mm_storeu_si128(dst.add(48) as *mut __m128i, p3);
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn convert16_store_bgra<const SHIFT: i32>(
    c: std::arch::x86_64::__m256i,
    d: std::arch::x86_64::__m256i,
    e: std::arch::x86_64::__m256i,
    dst: *mut u8,
) {
    let (cy, ce, cgd, cge, cbd, round_val) = (1192, 1634, -401, -832, 2066, 2048);
    use std::arch::x86_64::*;
    unsafe {
        let pair_ce_lo = _mm256_unpacklo_epi16(c, e);
        let pair_ce_hi = _mm256_unpackhi_epi16(c, e);
        let pair_cd_lo = _mm256_unpacklo_epi16(c, d);
        let pair_cd_hi = _mm256_unpackhi_epi16(c, d);
        let pair_de_lo = _mm256_unpacklo_epi16(d, e);
        let pair_de_hi = _mm256_unpackhi_epi16(d, e);
        let pack =
            |a: i16, b: i16| -> i32 { ((a as u16 as u32) | ((b as u16 as u32) << 16)) as i32 };
        let coeff_r = _mm256_set1_epi32(pack(cy, ce));
        let coeff_b = _mm256_set1_epi32(pack(cy, cbd));
        let coeff_gy = _mm256_set1_epi32(pack(cy, 0));
        let coeff_gde = _mm256_set1_epi32(pack(cgd, cge));
        let r_lo = _mm256_madd_epi16(pair_ce_lo, coeff_r);
        let r_hi = _mm256_madd_epi16(pair_ce_hi, coeff_r);
        let b_lo = _mm256_madd_epi16(pair_cd_lo, coeff_b);
        let b_hi = _mm256_madd_epi16(pair_cd_hi, coeff_b);
        let g_lo = _mm256_add_epi32(
            _mm256_madd_epi16(pair_ce_lo, coeff_gy),
            _mm256_madd_epi16(pair_de_lo, coeff_gde),
        );
        let g_hi = _mm256_add_epi32(
            _mm256_madd_epi16(pair_ce_hi, coeff_gy),
            _mm256_madd_epi16(pair_de_hi, coeff_gde),
        );
        let round = _mm256_set1_epi32(round_val);
        let r = pack_channel::<SHIFT>(r_lo, r_hi, round);
        let g = pack_channel::<SHIFT>(g_lo, g_hi, round);
        let b = pack_channel::<SHIFT>(b_lo, b_hi, round);
        store16_bgra(b, g, r, dst);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn horiz_h4_avx2(ext: *const u8, m: usize, out: *mut u16) {
    use std::arch::x86_64::*;
    unsafe {
        let mut k = 0usize;
        while k + 8 <= m {
            let prev = _mm_cvtepu8_epi16(_mm_loadl_epi64(ext.add(8 + k - 1) as *const __m128i));
            let cur = _mm_cvtepu8_epi16(_mm_loadl_epi64(ext.add(8 + k) as *const __m128i));
            let next = _mm_cvtepu8_epi16(_mm_loadl_epi64(ext.add(8 + k + 1) as *const __m128i));
            let cur3 = _mm_add_epi16(_mm_add_epi16(cur, cur), cur);
            let even = _mm_add_epi16(cur3, prev);
            let odd = _mm_add_epi16(cur3, next);
            let lo = _mm_unpacklo_epi16(even, odd);
            let hi = _mm_unpackhi_epi16(even, odd);
            _mm_storeu_si128(out.add(2 * k) as *mut __m128i, lo);
            _mm_storeu_si128(out.add(2 * k + 8) as *mut __m128i, hi);
            k += 8;
        }
        while k < m {
            let cur = *ext.add(8 + k) as u16;
            let prev = *ext.add(8 + k - 1) as u16;
            let next = *ext.add(8 + k + 1) as u16;
            *out.add(2 * k) = 3 * cur + prev;
            *out.add(2 * k + 1) = 3 * cur + next;
            k += 1;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn blend_row_h4<const SHIFT: i32>(
    y_ptr: *const u8,
    [ua, ub, va, vb]: [*const u16; 4],
    (wa, wb): (i16, i16),
    w: usize,
    dst: *mut u8,
) {
    use std::arch::x86_64::*;
    unsafe {
        let mut x = 0usize;
        let two = _mm256_set1_epi16(2);
        let c16 = _mm256_set1_epi16(16);
        let c512 = _mm256_set1_epi16(512);
        while x + 16 <= w {
            let ya = _mm_loadu_si128(y_ptr.add(x) as *const __m128i);
            let y16 = _mm256_cvtepu8_epi16(ya);
            // swscale permits negative limited-range luma (Y < 16) before final clip;
            // empirically verified with uniform/row probes. Do not clamp to zero here.
            let c = _mm256_sub_epi16(y16, c16);
            let c4 = _mm256_slli_epi16::<2>(c);
            let ublend = _mm256_srai_epi16::<2>(_mm256_add_epi16(
                _mm256_add_epi16(
                    _mm256_mullo_epi16(
                        _mm256_set1_epi16(wa),
                        _mm256_loadu_si256(ua.add(x) as *const __m256i),
                    ),
                    _mm256_mullo_epi16(
                        _mm256_set1_epi16(wb),
                        _mm256_loadu_si256(ub.add(x) as *const __m256i),
                    ),
                ),
                two,
            ));
            let vblend = _mm256_srai_epi16::<2>(_mm256_add_epi16(
                _mm256_add_epi16(
                    _mm256_mullo_epi16(
                        _mm256_set1_epi16(wa),
                        _mm256_loadu_si256(va.add(x) as *const __m256i),
                    ),
                    _mm256_mullo_epi16(
                        _mm256_set1_epi16(wb),
                        _mm256_loadu_si256(vb.add(x) as *const __m256i),
                    ),
                ),
                two,
            ));
            let d4 = _mm256_sub_epi16(ublend, c512);
            let e4 = _mm256_sub_epi16(vblend, c512);
            convert16_store_bgra::<SHIFT>(c4, d4, e4, dst.add(x * 4));
            x += 16;
        }
        // tail scalar uses bilinear weights on h4 with >>2
        while x < w {
            let u_a = *ua.add(x) as i32;
            let u_b = *ub.add(x) as i32;
            let v_a = *va.add(x) as i32;
            let v_b = *vb.add(x) as i32;
            let u4 = (wa as i32 * u_a + wb as i32 * u_b + 2) >> 2;
            let v4 = (wa as i32 * v_a + wb as i32 * v_b + 2) >> 2;
            let yv = *y_ptr.add(x);
            // scalar limited BT.601 with bilinear chroma (no lower luma clamp, matching swscale)
            let c = (yv as i32 - 16) * 4;
            let d = u4 - 512;
            let e = v4 - 512;
            let r = ((1192 * c + 1634 * e + 2048) >> 12).clamp(0, 255) as u8;
            let g = ((1192 * c - 401 * d - 832 * e + 2048) >> 12).clamp(0, 255) as u8;
            let b = ((1192 * c + 2066 * d + 2048) >> 12).clamp(0, 255) as u8;
            *dst.add(x * 4) = b;
            *dst.add(x * 4 + 1) = g;
            *dst.add(x * 4 + 2) = r;
            *dst.add(x * 4 + 3) = 255;
            x += 1;
        }
    }
}

fn fill_ext_nv12(row: &[u8], plane: usize, m: usize, ext: &mut [u8]) {
    let first = row[plane];
    let last = row[(m - 1) * 2 + plane];
    for v in ext[..8].iter_mut() {
        *v = first;
    }
    for k in 0..m {
        ext[8 + k] = row[k * 2 + plane];
    }
    for v in ext[8 + m..8 + m + 8].iter_mut() {
        *v = last;
    }
}

fn fill_ext_i420(row: &[u8], m: usize, ext: &mut [u8]) {
    let first = row[0];
    let last = row[m - 1];
    for v in ext[..8].iter_mut() {
        *v = first;
    }
    ext[8..8 + m].copy_from_slice(&row[..m]);
    for v in ext[8 + m..8 + m + 8].iter_mut() {
        *v = last;
    }
}

// Centered 4:2:0 reconstruction with 3:1 bilinear weights in both axes.
// Carry two fractional bits into the limited-range BT.601 conversion so
// high U values saturate only after signed 32-bit color accumulation.
fn convert_420(data: &[u8], w: usize, h: usize, is_nv12: bool) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    let y_len = w * h;
    let uv_w = w / 2;
    let uv_h = h / 2;
    let (u_plane, v_plane): (&[u8], &[u8]);

    if is_nv12 {
        u_plane = &[];
        v_plane = &[];
    } else {
        u_plane = &data[y_len..y_len + uv_w * uv_h];
        v_plane = &data[y_len + uv_w * uv_h..y_len + 2 * uv_w * uv_h];
    }
    let uv_interleaved = &data[y_len..];
    let mut ext_u = vec![0u8; uv_w + 16];
    let mut ext_v = vec![0u8; uv_w + 16];
    let mut ring_u: [Vec<u16>; 3] = [vec![0u16; w], vec![0u16; w], vec![0u16; w]];
    let mut ring_v: [Vec<u16>; 3] = [vec![0u16; w], vec![0u16; w], vec![0u16; w]];
    let mut next_row = 0;
    #[cfg(target_arch = "x86_64")]
    let avx2 = std::arch::is_x86_feature_detected!("avx2");

    for y in 0..h {
        let j = y / 2;
        let (ra, rb, wa, wb) = if y % 2 == 0 {
            (j.saturating_sub(1), j, 1i16, 3i16)
        } else {
            (j, (j + 1).min(uv_h - 1), 3i16, 1i16)
        };
        let need_hi = rb.max(ra);
        // Compute chroma rows up to need_hi lazily.
        for row in next_row..=need_hi {
            if is_nv12 {
                let uv_row = &uv_interleaved[row * w..(row + 1) * w];
                fill_ext_nv12(uv_row, 0, uv_w, &mut ext_u);
                fill_ext_nv12(uv_row, 1, uv_w, &mut ext_v);
            } else {
                fill_ext_i420(&u_plane[row * uv_w..(row + 1) * uv_w], uv_w, &mut ext_u);
                fill_ext_i420(&v_plane[row * uv_w..(row + 1) * uv_w], uv_w, &mut ext_v);
            }
            let slot = row % 3;
            #[cfg(target_arch = "x86_64")]
            if avx2 {
                // SAFETY: padded rows have eight replicated samples on either side.
                // Each chroma sample expands to two entries of the w-wide ring.
                unsafe {
                    horiz_h4_avx2(ext_u.as_ptr(), uv_w, ring_u[slot].as_mut_ptr());
                    horiz_h4_avx2(ext_v.as_ptr(), uv_w, ring_v[slot].as_mut_ptr());
                }
            } else {
                horiz_h4_scalar(&ext_u[8..8 + uv_w], uv_w, &mut ring_u[slot]);
                horiz_h4_scalar(&ext_v[8..8 + uv_w], uv_w, &mut ring_v[slot]);
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                horiz_h4_scalar(&ext_u[8..8 + uv_w], uv_w, &mut ring_u[slot]);
                horiz_h4_scalar(&ext_v[8..8 + uv_w], uv_w, &mut ring_v[slot]);
            }
        }
        next_row = need_hi + 1;
        let sa = ra % 3;
        let sb = rb % 3;
        let y_row = &data[y * w..(y + 1) * w];
        let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
        #[cfg(target_arch = "x86_64")]
        if avx2 {
            // SAFETY: the validated planes and all ring rows contain w samples.
            // Each full 16-pixel group writes 64 bytes. The tail is scalar.
            unsafe {
                blend_row_h4::<12>(
                    y_row.as_ptr(),
                    [
                        ring_u[sa].as_ptr(),
                        ring_u[sb].as_ptr(),
                        ring_v[sa].as_ptr(),
                        ring_v[sb].as_ptr(),
                    ],
                    (wa, wb),
                    w,
                    dst_row.as_mut_ptr(),
                );
            }
            continue;
        }
        // scalar fallback
        for x in 0..w {
            let u4 = (wa as i32 * ring_u[sa][x] as i32 + wb as i32 * ring_u[sb][x] as i32 + 2) >> 2;
            let v4 = (wa as i32 * ring_v[sa][x] as i32 + wb as i32 * ring_v[sb][x] as i32 + 2) >> 2;
            let yv = y_row[x];
            let c = (yv as i32 - 16) * 4;
            let d = u4 - 512;
            let e = v4 - 512;
            let r = ((1192 * c + 1634 * e + 2048) >> 12).clamp(0, 255) as u8;
            let g = ((1192 * c - 401 * d - 832 * e + 2048) >> 12).clamp(0, 255) as u8;
            let b = ((1192 * c + 2066 * d + 2048) >> 12).clamp(0, 255) as u8;
            let p = x * 4;
            dst_row[p] = b;
            dst_row[p + 1] = g;
            dst_row[p + 2] = r;
            dst_row[p + 3] = 255;
        }
    }
    out
}

fn horiz_h4_scalar(samples: &[u8], m: usize, out: &mut [u16]) {
    for k in 0..m {
        let cur = samples[k] as u16;
        let prev = if k > 0 { samples[k - 1] as u16 } else { cur };
        let next = if k + 1 < m {
            samples[k + 1] as u16
        } else {
            cur
        };
        out[2 * k] = 3 * cur + prev;
        out[2 * k + 1] = 3 * cur + next;
    }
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

#[cfg(test)]
#[test]
fn pbt_worker_stripes() {
    crate::pbt::check(|c| {
        let h = c.at(0) as usize % 2000;
        let mut ids = vec![0];
        let mut mask = c.0.iter();
        let n = spawn_workers(c.0.len() + 1, |id| {
            let ok = mask.next().is_some_and(|x| x & 1 != 0);
            if ok {
                ids.push(id);
            }
            ok
        });
        assert_eq!(ids, (0..n).collect::<Vec<_>>());
        assert!(ids.iter().flat_map(|&i| stripe(h, i, n)).eq(0..h));
    });
}

#[cfg(test)]
#[test]
fn pbt_color_planes() {
    crate::pbt::check(|c| {
        let w = 2 + 2 * (c.at(0) as usize % 64);
        let h = 2 + 2 * (c.at(1) as usize % 12);
        let n = w * h;
        let mut data = vec![235; n];
        data.extend(vec![248 + c.at(2) as u8 % 8; n / 4]);
        data.extend(vec![128; n / 4]);
        let mut f = RawFrame {
            width: w as u32,
            height: h as u32,
            stride: w as u32,
            format: PixelFormat::I420,
            data,
            seq: 0,
            dirty_rects: vec![],
            capture_us: 0,
        };
        let a = raw_frame_to_bgra(&f).unwrap();
        assert!(a.chunks(4).all(|p| p[0] == 255));
        f.format = PixelFormat::Nv12;
        for pair in f.data[n..].chunks_mut(2) {
            pair.copy_from_slice(&[248 + c.at(2) as u8 % 8, 128]);
        }
        assert_eq!(a, raw_frame_to_bgra(&f).unwrap());
        f.data.pop();
        assert!(raw_frame_to_bgra(&f).is_err());
        let y: Vec<_> = (0..w).map(|x| c.at(x % 10) as u8).collect();
        let u = vec![c.at(4) as u8; w];
        let v = vec![c.at(5) as u8; w];
        let [yp, up, vp] = [&y, &u, &v].map(|data| YuvPlane { data, stride: w });
        for full in [false, true] {
            let mut scalar = vec![0; 4 * w];
            let mut actual = scalar.clone();
            yuv444p_row_to_bgra_scalar(&y, &u, &v, full, &mut scalar);
            yuv444p_to_bgra_bt601(yp, up, vp, (w, 1), full, &mut actual).unwrap();
            assert_eq!(actual, scalar);
            assert!(yuv444p_to_bgra_bt601(yp, up, vp, (w, 2), full, &mut actual).is_err());
        }
    });
}
