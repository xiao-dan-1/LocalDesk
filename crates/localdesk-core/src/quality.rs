use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use localdesk_proto::{unix_now_us, PixelFormat, Rect};

use crate::{RawFrame, ScreenCapturer};

/// Objective full-reference image quality metrics comparing a decoded BGRA frame
/// against its uncompressed BGRA source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QualityMetrics {
    pub psnr_rgb_db: f64,
    pub psnr_luma_db: f64,
    pub psnr_chroma_db: f64,
    pub psnr_colored_chroma_db: f64,
    pub ssim_luma: f64,
    pub stroke_retention: f64,
}

/// Evaluates full-reference objective quality (`PSNR`, `Chroma PSNR`, `8x8 SSIM`,
/// and `1px thin-stroke retention`) on tightly packed BGRA frames.
pub fn evaluate_bgra_quality(
    reference: &[u8],
    candidate: &[u8],
    width: u32,
    height: u32,
) -> QualityMetrics {
    let w = width as usize;
    let h = height as usize;
    let available_pixels = reference.len().min(candidate.len()) / 4;
    assert!(
        w.checked_mul(h).is_some_and(|n| n <= available_pixels),
        "BGRA buffer smaller than {w}x{h}x4"
    );
    let px_count = w * h;
    if px_count == 0 {
        return finalize(StripeStats::default(), 0);
    }
    let threads = if h < 64 { &[][..] } else { workers() };
    let span = h.div_ceil(threads.len() + 1).next_multiple_of(8);
    let mut pending = Vec::with_capacity(threads.len());
    for (id, tx) in threads.iter().enumerate() {
        let start = (id + 1) * span;
        if start >= h {
            break;
        }
        let end = (start + span).min(h);
        let (done, rx) = std::sync::mpsc::channel();
        // Install the join guard before publishing any borrowed pointer. The
        // reply sender lives only in this job, so even unwinding waits for it.
        pending.push(Completion { rx, start, end });
        let job = Job {
            inputs: [reference.as_ptr() as usize, candidate.as_ptr() as usize],
            w,
            h,
            start,
            end,
            done,
        };
        if let Err(err) = tx.send(job) {
            err.0.run();
        }
    }
    let mut total = stripe(reference, candidate, w, h, 0, h.min(span));
    for worker in &pending {
        match worker.rx.recv() {
            Ok(result) => total.add(&result.unwrap_or_else(|e| std::panic::resume_unwind(e))),
            Err(_) => {
                // A worker can disappear after a runtime shutdown. Compute its stripe on the
                // caller thread so a transient worker failure cannot turn into a production
                // panic or a silently incomplete quality report.
                total.add(&stripe(reference, candidate, w, h, worker.start, worker.end));
            }
        }
    }
    finalize(total, px_count)
}

type Outcome = std::thread::Result<StripeStats>;
type Worker = std::sync::mpsc::Sender<Job>;

struct Completion {
    rx: std::sync::mpsc::Receiver<Outcome>,
    start: usize,
    end: usize,
}
impl Drop for Completion {
    fn drop(&mut self) {
        // Drain through disconnection, including when a different stripe panics.
        while self.rx.recv().is_ok() {}
    }
}

struct Job {
    inputs: [usize; 2],
    w: usize,
    h: usize,
    start: usize,
    end: usize,
    done: std::sync::mpsc::Sender<Outcome>,
}
impl Job {
    fn run(self) {
        let result = std::panic::catch_unwind(|| {
            // SAFETY: both shared inputs were checked in evaluate_bgra_quality.
            // Their owner waits for disconnection on every return path, and no
            // reference escapes the closure or is accessed after sending.
            let [r, c] = self.inputs.map(|p| unsafe {
                std::slice::from_raw_parts(p as *const u8, self.w * self.h * 4)
            });
            stripe(r, c, self.w, self.h, self.start, self.end)
        });
        let _ = self.done.send(result);
    }
}

fn workers() -> &'static [Worker] {
    static POOL: std::sync::OnceLock<Vec<Worker>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let count = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        let mut workers = Vec::new();
        for _ in 1..count {
            let (tx, rx) = std::sync::mpsc::channel::<Job>();
            let builder =
                std::thread::Builder::new().name(format!("quality-{}", workers.len() + 1));
            if builder
                .spawn(move || {
                    for job in rx {
                        job.run();
                    }
                })
                .is_ok()
            {
                workers.push(tx);
            }
        }
        workers
    })
}
#[derive(Default, Clone, Copy)]
struct StripeStats {
    rgb_sq: u64,
    luma_sq: f64,
    chr_sq: f64,
    cchr_sq: f64,
    c_cnt: usize,
    ssim_sum: f64,
    block_count: usize,
    stroke_total: usize,
    stroke_retained: usize,
}

impl StripeStats {
    fn add(&mut self, o: &StripeStats) {
        self.rgb_sq += o.rgb_sq;
        self.luma_sq += o.luma_sq;
        self.chr_sq += o.chr_sq;
        self.cchr_sq += o.cchr_sq;
        self.c_cnt += o.c_cnt;
        self.ssim_sum += o.ssim_sum;
        self.block_count += o.block_count;
        self.stroke_total += o.stroke_total;
        self.stroke_retained += o.stroke_retained;
    }
}

fn mse_to_psnr(mse: f64) -> f64 {
    if mse <= 1e-12 {
        99.0
    } else {
        (10.0 * ((255.0 * 255.0) / mse).log10()).min(99.0)
    }
}

fn finalize(total: StripeStats, px_count: usize) -> QualityMetrics {
    let n = px_count.max(1) as f64;
    let psnr_rgb_db = mse_to_psnr((total.rgb_sq as f64) / (3.0 * n));
    let psnr_luma_db = mse_to_psnr(total.luma_sq / n);
    let psnr_chroma_db = mse_to_psnr(total.chr_sq / (2.0 * n));
    let psnr_colored_chroma_db = if total.c_cnt == 0 {
        99.0
    } else {
        mse_to_psnr(total.cchr_sq / (2.0 * (total.c_cnt as f64)))
    };
    let ssim_luma = if total.block_count == 0 {
        1.0
    } else {
        total.ssim_sum / (total.block_count as f64)
    };

    QualityMetrics {
        psnr_rgb_db,
        psnr_luma_db,
        psnr_chroma_db,
        psnr_colored_chroma_db,
        ssim_luma,
        stroke_retention: if total.stroke_total == 0 {
            1.0
        } else {
            total.stroke_retained as f64 / total.stroke_total as f64
        },
    }
}

fn row_metrics(
    rp: &[u8],
    cp: &[u8],
    w: usize,
    r_out: &mut [f32],
    c_out: &mut [f32],
) -> (u64, f64, f64, f64, usize) {
    assert!(rp.len() / 4 >= w && cp.len() / 4 >= w && r_out.len() >= w && c_out.len() >= w);
    // 16384 * 3 * 255^2 fits in u32, including the horizontal sum.
    #[cfg(target_arch = "x86_64")]
    if w <= 16384 && std::is_x86_feature_detected!("avx2") {
        // SAFETY: stripe passes two 4*w byte rows and two disjoint w-element outputs.
        let a = unsafe {
            row_avx2(
                rp.as_ptr(),
                cp.as_ptr(),
                w,
                r_out.as_mut_ptr(),
                c_out.as_mut_ptr(),
            )
        };
        return (a.rgb, a.luma, a.chr, a.cchr, a.ccnt);
    }
    let mut rgb_sq = 0u64;
    let mut luma_sq = 0.0f64;
    let mut chr_sq = 0.0f64;
    let mut cchr_sq = 0.0f64;
    let mut c_cnt = 0usize;
    for x in 0..w {
        let ri = x * 4;
        let (rb, rg, rr) = (rp[ri] as i32, rp[ri + 1] as i32, rp[ri + 2] as i32);
        let (cb_b, cg, cr_r) = (cp[ri] as i32, cp[ri + 1] as i32, cp[ri + 2] as i32);
        let (db, dg, dr) = ((rb - cb_b) as i64, (rg - cg) as i64, (rr - cr_r) as i64);
        rgb_sq += (db * db + dg * dg + dr * dr) as u64;
        let ry = 0.299_f32 * rr as f32 + 0.587_f32 * rg as f32 + 0.114_f32 * rb as f32;
        let cy = 0.299_f32 * cr_r as f32 + 0.587_f32 * cg as f32 + 0.114_f32 * cb_b as f32;
        r_out[x] = ry;
        c_out[x] = cy;
        let dy = (ry - cy) as f64;
        luma_sq += dy * dy;
        let drf = (rr - cr_r) as f64;
        let dgf = (rg - cg) as f64;
        let dbf = (rb - cb_b) as f64;
        let dcb = -0.168736 * drf - 0.331264 * dgf + 0.5 * dbf;
        let dcr = 0.5 * drf - 0.418688 * dgf - 0.081312 * dbf;
        chr_sq += dcb * dcb + dcr * dcr;
        let rcb = -0.168736 * rr as f64 - 0.331264 * rg as f64 + 0.5 * rb as f64 + 128.0;
        let rcr = 0.5 * rr as f64 - 0.418688 * rg as f64 - 0.081312 * rb as f64 + 128.0;
        if (rcb - 128.0).abs() + (rcr - 128.0).abs() >= 24.0 {
            cchr_sq += dcb * dcb + dcr * dcr;
            c_cnt += 1;
        }
    }
    (rgb_sq, luma_sq, chr_sq, cchr_sq, c_cnt)
}

fn stroke_row(
    r_up: &[f32],
    r_mid: &[f32],
    r_dn: &[f32],
    c_up: &[f32],
    c_mid: &[f32],
    c_dn: &[f32],
    w: usize,
) -> (usize, usize) {
    assert!(w >= 3 && [r_up,r_mid,r_dn,c_up,c_mid,c_dn].iter().all(|row| row.len() >= w));
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: all six ring rows have w entries and w >= 3.
        return unsafe {
            stroke_row_avx2(
                r_up.as_ptr(),
                r_mid.as_ptr(),
                r_dn.as_ptr(),
                c_up.as_ptr(),
                c_mid.as_ptr(),
                c_dn.as_ptr(),
                w,
            )
        };
    }
    let mut total = 0usize;
    let mut retained = 0usize;
    for x in 1..(w - 1) {
        let ref_v = (r_mid[x] - 0.5 * (r_up[x] + r_dn[x])).abs();
        let ref_h = (r_mid[x] - 0.5 * (r_mid[x - 1] + r_mid[x + 1])).abs();
        if ref_v >= 80.0 {
            total += 1;
            let cand_v = (c_mid[x] - 0.5 * (c_up[x] + c_dn[x])).abs();
            if cand_v >= 0.60 * ref_v {
                retained += 1;
            }
        } else if ref_h >= 80.0 {
            total += 1;
            let cand_h = (c_mid[x] - 0.5 * (c_mid[x - 1] + c_mid[x + 1])).abs();
            if cand_h >= 0.60 * ref_h {
                retained += 1;
            }
        }
    }
    (total, retained)
}

fn stripe(
    reference: &[u8],
    candidate: &[u8],
    w: usize,
    h: usize,
    y0: usize,
    y1: usize,
) -> StripeStats {
    let mut st = StripeStats::default();
    let blocks_x = w / 8;
    let mut ring_r = vec![0.0f32; 3 * w];
    let mut ring_c = vec![0.0f32; 3 * w];
    let mut sx = vec![0.0f64; blocks_x];
    let mut sy = vec![0.0f64; blocks_x];
    let mut sxx = vec![0.0f64; blocks_x];
    let mut syy = vec![0.0f64; blocks_x];
    let mut sxy = vec![0.0f64; blocks_x];
    let own_lo = y0.max(1);
    let own_hi = y1.min(h - 1);
    let mut stroke_total = 0usize;
    let mut stroke_retained = 0usize;
    let r_start = y0.saturating_sub(1);
    let r_end = if y1 < h { y1 + 1 } else { y1 };
    for r in r_start..r_end {
        let in_owned = r >= y0 && r < y1;
        let row_off = r * w * 4;
        let r_slice = &reference[row_off..row_off + w * 4];
        let c_slice = &candidate[row_off..row_off + w * 4];
        let slot = r % 3;
        let r_out = &mut ring_r[slot * w..(slot + 1) * w];
        let c_out = &mut ring_c[slot * w..(slot + 1) * w];
        let (rgb_sq, luma_sq, chr_sq, cchr_sq, c_cnt) =
            row_metrics(r_slice, c_slice, w, r_out, c_out);
        if in_owned {
            st.rgb_sq += rgb_sq;
            st.luma_sq += luma_sq;
            st.chr_sq += chr_sq;
            st.cchr_sq += cchr_sq;
            st.c_cnt += c_cnt;
            if blocks_x > 0 {
                let rel = r - y0;
                let row_in_block = rel % 8;
                // Accumulate SSIM block statistics in exact baseline pixel order.
                for bx in 0..blocks_x {
                    let base = bx * 8;
                    let mut ax = 0.0f64;
                    let mut ay = 0.0f64;
                    let mut axx = 0.0f64;
                    let mut ayy = 0.0f64;
                    let mut axy = 0.0f64;
                    for dx in 0..8 {
                        let x = r_out[base + dx] as f64;
                        let y = c_out[base + dx] as f64;
                        ax += x;
                        ay += y;
                        axx += x * x;
                        ayy += y * y;
                        axy += x * y;
                    }
                    sx[bx] += ax;
                    sy[bx] += ay;
                    sxx[bx] += axx;
                    syy[bx] += ayy;
                    sxy[bx] += axy;
                }
                if row_in_block == 7 {
                    const C1: f64 = 6.5025;
                    const C2: f64 = 58.5225;
                    for bx in 0..blocks_x {
                        let inv = 1.0 / 64.0;
                        let (bx_s, by_s, bxx, byy, bxy) =
                            (sx[bx], sy[bx], sxx[bx], syy[bx], sxy[bx]);
                        let (mx, my) = (bx_s * inv, by_s * inv);
                        let vx = (bxx * inv - mx * mx).max(0.0);
                        let vy = (byy * inv - my * my).max(0.0);
                        let cxy = bxy * inv - mx * my;
                        let num = (2.0 * mx * my + C1) * (2.0 * cxy + C2);
                        let den = (mx * mx + my * my + C1) * (vx + vy + C2);
                        st.ssim_sum += if den > 0.0 { num / den } else { 1.0 };
                        sx[bx] = 0.0;
                        sy[bx] = 0.0;
                        sxx[bx] = 0.0;
                        syy[bx] = 0.0;
                        sxy[bx] = 0.0;
                    }
                    st.block_count += blocks_x;
                }
            }
        }
        // Finalize stroke for row y = r - 1 once row r is available.
        if r >= 1 {
            let y = r - 1;
            if w >= 3 && y >= own_lo && y < own_hi {
                let up = (y - 1) % 3;
                let mid = y % 3;
                let dn = (y + 1) % 3;
                let [ru, rm, rd] = [up, mid, dn].map(|i| &ring_r[i * w..(i + 1) * w]);
                let [cu, cm, cd] = [up, mid, dn].map(|i| &ring_c[i * w..(i + 1) * w]);
                let (t, ret) = stroke_row(ru, rm, rd, cu, cm, cd, w);
                stroke_total += t;
                stroke_retained += ret;
            }
        }
    }
    st.stroke_total = stroke_total;
    st.stroke_retained = stroke_retained;
    st
}
#[cfg(target_arch = "x86_64")]
#[derive(Default)]
struct RowAcc {
    rgb: u64,
    luma: f64,
    chr: f64,
    cchr: f64,
    ccnt: usize,
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn load8_pixels(
    p: *const u8,
) -> (
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
    std::arch::x86_64::__m256i,
) {
    use std::arch::x86_64::*;
    let v0 = unsafe { _mm_loadu_si128(p as *const __m128i) };
    let v1 = unsafe { _mm_loadu_si128(p.add(16) as *const __m128i) };
    let mb = _mm_setr_epi8(0, -1, -1, -1, 4, -1, -1, -1, 8, -1, -1, -1, 12, -1, -1, -1);
    let mg = _mm_setr_epi8(1, -1, -1, -1, 5, -1, -1, -1, 9, -1, -1, -1, 13, -1, -1, -1);
    let mr = _mm_setr_epi8(2, -1, -1, -1, 6, -1, -1, -1, 10, -1, -1, -1, 14, -1, -1, -1);
    let b = _mm256_set_m128i(_mm_shuffle_epi8(v1, mb), _mm_shuffle_epi8(v0, mb));
    let g = _mm256_set_m128i(_mm_shuffle_epi8(v1, mg), _mm_shuffle_epi8(v0, mg));
    let r = _mm256_set_m128i(_mm_shuffle_epi8(v1, mr), _mm_shuffle_epi8(v0, mr));
    (b, g, r)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn hsum_pd(v: std::arch::x86_64::__m256d) -> f64 {
    use std::arch::x86_64::*;

    let lo = _mm256_castpd256_pd128(v);
    let hi = _mm256_extractf128_pd::<1>(v);
    let s = _mm_add_pd(lo, hi);
    let s = _mm_add_sd(s, _mm_unpackhi_pd(s, s));
    _mm_cvtsd_f64(s)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn hsum_i32(v: std::arch::x86_64::__m256i) -> u64 {
    use std::arch::x86_64::*;

    let lo = _mm256_castsi256_si128(v);
    let hi = _mm256_extracti128_si256::<1>(v);
    let s = _mm_add_epi32(lo, hi);
    let s = _mm_add_epi32(s, _mm_shuffle_epi32::<0x4e>(s));
    let s = _mm_add_epi32(s, _mm_shuffle_epi32::<0xb1>(s));
    (_mm_cvtsi128_si32(s) as u32) as u64
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn row_avx2(
    rp: *const u8,
    cp: *const u8,
    w: usize,
    r_out: *mut f32,
    c_out: *mut f32,
) -> RowAcc {
    use std::arch::x86_64::*;
    let mut acc = RowAcc::default();
    let c299 = _mm256_set1_ps(0.299);
    let c587 = _mm256_set1_ps(0.587);
    let c114 = _mm256_set1_ps(0.114);
    let c_c1 = _mm256_set1_pd(-0.168736);
    let c_c2 = _mm256_set1_pd(-0.331264);
    let c_c3 = _mm256_set1_pd(0.5);
    let c_c4 = _mm256_set1_pd(0.418688);
    let c_c5 = _mm256_set1_pd(0.081312);
    let c_128 = _mm256_set1_pd(128.0);
    let c_24 = _mm256_set1_pd(24.0);
    let zero_pd = _mm256_setzero_pd();
    let mut luma_lo = zero_pd;
    let mut luma_hi = zero_pd;
    let mut chr_lo = zero_pd;
    let mut chr_hi = zero_pd;
    let mut cchr_lo = zero_pd;
    let mut cchr_hi = zero_pd;
    let mut ccnt_acc = 0usize;
    let mut rgb_vec = _mm256_setzero_si256();
    let mut x = 0usize;
    while x + 8 <= w {
        let (rb_i, rg_i, rr_i) = unsafe { load8_pixels(rp.add(x * 4)) };
        let (cb_i, cg_i, cr_i) = unsafe { load8_pixels(cp.add(x * 4)) };
        let rb = _mm256_cvtepi32_ps(rb_i);
        let rg = _mm256_cvtepi32_ps(rg_i);
        let rr = _mm256_cvtepi32_ps(rr_i);
        let cbb = _mm256_cvtepi32_ps(cb_i);
        let cg = _mm256_cvtepi32_ps(cg_i);
        let crr = _mm256_cvtepi32_ps(cr_i);
        // luma exact baseline operation order: (0.299*r + 0.587*g) + 0.114*b
        let ry = _mm256_add_ps(
            _mm256_add_ps(_mm256_mul_ps(c299, rr), _mm256_mul_ps(c587, rg)),
            _mm256_mul_ps(c114, rb),
        );
        let cy = _mm256_add_ps(
            _mm256_add_ps(_mm256_mul_ps(c299, crr), _mm256_mul_ps(c587, cg)),
            _mm256_mul_ps(c114, cbb),
        );
        unsafe {
            _mm256_storeu_ps(r_out.add(x), ry);
            _mm256_storeu_ps(c_out.add(x), cy);
        }
        let dy = _mm256_sub_ps(ry, cy);
        let dy_lo = _mm256_cvtps_pd(_mm256_castps256_ps128(dy));
        let dy_hi = _mm256_cvtps_pd(_mm256_extractf128_ps::<1>(dy));
        luma_lo = _mm256_add_pd(luma_lo, _mm256_mul_pd(dy_lo, dy_lo));
        luma_hi = _mm256_add_pd(luma_hi, _mm256_mul_pd(dy_hi, dy_hi));
        // rgb integer squared error
        let db_i = _mm256_sub_epi32(rb_i, cb_i);
        let dg_i = _mm256_sub_epi32(rg_i, cg_i);
        let dr_i = _mm256_sub_epi32(rr_i, cr_i);
        let sq = _mm256_add_epi32(
            _mm256_add_epi32(
                _mm256_mullo_epi32(db_i, db_i),
                _mm256_mullo_epi32(dg_i, dg_i),
            ),
            _mm256_mullo_epi32(dr_i, dr_i),
        );
        rgb_vec = _mm256_add_epi32(rgb_vec, sq);
        // chroma in f64: diffs
        let dr_lo = _mm256_cvtepi32_pd(_mm256_castsi256_si128(dr_i));
        let dr_hi = _mm256_cvtepi32_pd(_mm256_extracti128_si256::<1>(dr_i));
        let dg_lo = _mm256_cvtepi32_pd(_mm256_castsi256_si128(dg_i));
        let dg_hi = _mm256_cvtepi32_pd(_mm256_extracti128_si256::<1>(dg_i));
        let db_lo = _mm256_cvtepi32_pd(_mm256_castsi256_si128(db_i));
        let db_hi = _mm256_cvtepi32_pd(_mm256_extracti128_si256::<1>(db_i));
        let dcb_lo = _mm256_add_pd(
            _mm256_add_pd(_mm256_mul_pd(c_c1, dr_lo), _mm256_mul_pd(c_c2, dg_lo)),
            _mm256_mul_pd(c_c3, db_lo),
        );
        let dcr_lo = _mm256_sub_pd(
            _mm256_sub_pd(_mm256_mul_pd(c_c3, dr_lo), _mm256_mul_pd(c_c4, dg_lo)),
            _mm256_mul_pd(c_c5, db_lo),
        );
        let dcb_hi = _mm256_add_pd(
            _mm256_add_pd(_mm256_mul_pd(c_c1, dr_hi), _mm256_mul_pd(c_c2, dg_hi)),
            _mm256_mul_pd(c_c3, db_hi),
        );
        let dcr_hi = _mm256_sub_pd(
            _mm256_sub_pd(_mm256_mul_pd(c_c3, dr_hi), _mm256_mul_pd(c_c4, dg_hi)),
            _mm256_mul_pd(c_c5, db_hi),
        );
        let mag_lo = _mm256_add_pd(_mm256_mul_pd(dcb_lo, dcb_lo), _mm256_mul_pd(dcr_lo, dcr_lo));
        let mag_hi = _mm256_add_pd(_mm256_mul_pd(dcb_hi, dcb_hi), _mm256_mul_pd(dcr_hi, dcr_hi));
        chr_lo = _mm256_add_pd(chr_lo, mag_lo);
        chr_hi = _mm256_add_pd(chr_hi, mag_hi);
        // colored ref test computed in exact baseline formula
        let rr_lo = _mm256_cvtepi32_pd(_mm256_castsi256_si128(rr_i));
        let rr_hi = _mm256_cvtepi32_pd(_mm256_extracti128_si256::<1>(rr_i));
        let rg_lo = _mm256_cvtepi32_pd(_mm256_castsi256_si128(rg_i));
        let rg_hi = _mm256_cvtepi32_pd(_mm256_extracti128_si256::<1>(rg_i));
        let rb_lo = _mm256_cvtepi32_pd(_mm256_castsi256_si128(rb_i));
        let rb_hi = _mm256_cvtepi32_pd(_mm256_extracti128_si256::<1>(rb_i));
        let rcb_lo = _mm256_add_pd(
            _mm256_add_pd(
                _mm256_add_pd(
                    _mm256_mul_pd(_mm256_set1_pd(-0.168736), rr_lo),
                    _mm256_mul_pd(_mm256_set1_pd(-0.331264), rg_lo),
                ),
                _mm256_mul_pd(_mm256_set1_pd(0.5), rb_lo),
            ),
            c_128,
        );
        let rcr_lo = _mm256_add_pd(
            _mm256_add_pd(
                _mm256_sub_pd(
                    _mm256_mul_pd(_mm256_set1_pd(0.5), rr_lo),
                    _mm256_mul_pd(_mm256_set1_pd(0.418688), rg_lo),
                ),
                _mm256_mul_pd(_mm256_set1_pd(-0.081312), rb_lo),
            ),
            c_128,
        );
        let rcb_hi = _mm256_add_pd(
            _mm256_add_pd(
                _mm256_add_pd(
                    _mm256_mul_pd(_mm256_set1_pd(-0.168736), rr_hi),
                    _mm256_mul_pd(_mm256_set1_pd(-0.331264), rg_hi),
                ),
                _mm256_mul_pd(_mm256_set1_pd(0.5), rb_hi),
            ),
            c_128,
        );
        let rcr_hi = _mm256_add_pd(
            _mm256_add_pd(
                _mm256_sub_pd(
                    _mm256_mul_pd(_mm256_set1_pd(0.5), rr_hi),
                    _mm256_mul_pd(_mm256_set1_pd(0.418688), rg_hi),
                ),
                _mm256_mul_pd(_mm256_set1_pd(-0.081312), rb_hi),
            ),
            c_128,
        );
        let abs_mask = _mm256_castsi256_pd(_mm256_set1_epi64x(0x7fff_ffff_ffff_ffffu64 as i64));
        let sum_lo = _mm256_add_pd(
            _mm256_and_pd(_mm256_sub_pd(rcb_lo, c_128), abs_mask),
            _mm256_and_pd(_mm256_sub_pd(rcr_lo, c_128), abs_mask),
        );
        let sum_hi = _mm256_add_pd(
            _mm256_and_pd(_mm256_sub_pd(rcb_hi, c_128), abs_mask),
            _mm256_and_pd(_mm256_sub_pd(rcr_hi, c_128), abs_mask),
        );
        let m_lo = _mm256_cmp_pd::<_CMP_GE_OQ>(sum_lo, c_24);
        let m_hi = _mm256_cmp_pd::<_CMP_GE_OQ>(sum_hi, c_24);
        cchr_lo = _mm256_add_pd(cchr_lo, _mm256_and_pd(m_lo, mag_lo));
        cchr_hi = _mm256_add_pd(cchr_hi, _mm256_and_pd(m_hi, mag_hi));
        ccnt_acc += (_mm256_movemask_pd(m_lo).count_ones() + _mm256_movemask_pd(m_hi).count_ones())
            as usize;
        x += 8;
    }
    acc.rgb = unsafe { hsum_i32(rgb_vec) };
    acc.luma = unsafe { hsum_pd(luma_lo) + hsum_pd(luma_hi) };
    acc.chr = unsafe { hsum_pd(chr_lo) + hsum_pd(chr_hi) };
    acc.cchr = unsafe { hsum_pd(cchr_lo) + hsum_pd(cchr_hi) };
    acc.ccnt = ccnt_acc;
    // Scalar tail.
    while x < w {
        let ri = x * 4;
        let (rb, rg, rr) = (
            unsafe { *rp.add(ri) } as i32,
            unsafe { *rp.add(ri + 1) } as i32,
            unsafe { *rp.add(ri + 2) } as i32,
        );
        let (cb_b, cg, cr_r) = (
            unsafe { *cp.add(ri) } as i32,
            unsafe { *cp.add(ri + 1) } as i32,
            unsafe { *cp.add(ri + 2) } as i32,
        );
        let (db, dg, dr) = ((rb - cb_b) as i64, (rg - cg) as i64, (rr - cr_r) as i64);
        acc.rgb += (db * db + dg * dg + dr * dr) as u64;
        let ry = 0.299_f32 * rr as f32 + 0.587_f32 * rg as f32 + 0.114_f32 * rb as f32;
        let cy = 0.299_f32 * cr_r as f32 + 0.587_f32 * cg as f32 + 0.114_f32 * cb_b as f32;
        unsafe {
            *r_out.add(x) = ry;
            *c_out.add(x) = cy;
        }
        let dy = (ry - cy) as f64;
        acc.luma += dy * dy;
        let drf = (rr - cr_r) as f64;
        let dgf = (rg - cg) as f64;
        let dbf = (rb - cb_b) as f64;
        let dcb = -0.168736 * drf - 0.331264 * dgf + 0.5 * dbf;
        let dcr = 0.5 * drf - 0.418688 * dgf - 0.081312 * dbf;
        acc.chr += dcb * dcb + dcr * dcr;
        let rcb = -0.168736 * rr as f64 - 0.331264 * rg as f64 + 0.5 * rb as f64 + 128.0;
        let rcr = 0.5 * rr as f64 - 0.418688 * rg as f64 - 0.081312 * rb as f64 + 128.0;
        if (rcb - 128.0).abs() + (rcr - 128.0).abs() >= 24.0 {
            acc.cchr += dcb * dcb + dcr * dcr;
            acc.ccnt += 1;
        }
        x += 1;
    }
    acc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn stroke_row_avx2(
    r_up: *const f32,
    r_mid: *const f32,
    r_dn: *const f32,
    c_up: *const f32,
    c_mid: *const f32,
    c_dn: *const f32,
    w: usize,
) -> (usize, usize) {
    use std::arch::x86_64::*;
    let mut total = 0usize;
    let mut retained = 0usize;
    let half = _mm256_set1_ps(0.5);
    let c80 = _mm256_set1_ps(80.0);
    let c60 = _mm256_set1_ps(0.60);
    let sign = _mm256_set1_ps(-0.0);
    let mut x = 1usize;
    while x + 8 < w {
        unsafe {
            let rmid = _mm256_loadu_ps(r_mid.add(x));
            let rup = _mm256_loadu_ps(r_up.add(x));
            let rdn = _mm256_loadu_ps(r_dn.add(x));
            let cmid = _mm256_loadu_ps(c_mid.add(x));
            let cup = _mm256_loadu_ps(c_up.add(x));
            let cdn = _mm256_loadu_ps(c_dn.add(x));
            let rv = _mm256_andnot_ps(
                sign,
                _mm256_sub_ps(rmid, _mm256_mul_ps(half, _mm256_add_ps(rup, rdn))),
            );
            let rh = _mm256_andnot_ps(
                sign,
                _mm256_sub_ps(
                    rmid,
                    _mm256_mul_ps(
                        half,
                        _mm256_add_ps(
                            _mm256_loadu_ps(r_mid.add(x - 1)),
                            _mm256_loadu_ps(r_mid.add(x + 1)),
                        ),
                    ),
                ),
            );
            let cv = _mm256_andnot_ps(
                sign,
                _mm256_sub_ps(cmid, _mm256_mul_ps(half, _mm256_add_ps(cup, cdn))),
            );
            let ch = _mm256_andnot_ps(
                sign,
                _mm256_sub_ps(
                    cmid,
                    _mm256_mul_ps(
                        half,
                        _mm256_add_ps(
                            _mm256_loadu_ps(c_mid.add(x - 1)),
                            _mm256_loadu_ps(c_mid.add(x + 1)),
                        ),
                    ),
                ),
            );
            let rv_mask = _mm256_movemask_ps(_mm256_cmp_ps::<_CMP_GE_OQ>(rv, c80));
            let rh_mask = _mm256_movemask_ps(_mm256_cmp_ps::<_CMP_GE_OQ>(rh, c80));
            let cv_ok = _mm256_movemask_ps(_mm256_cmp_ps::<_CMP_GE_OQ>(cv, _mm256_mul_ps(c60, rv)));
            let ch_ok = _mm256_movemask_ps(_mm256_cmp_ps::<_CMP_GE_OQ>(ch, _mm256_mul_ps(c60, rh)));
            let total_v = rv_mask;
            let total_h = !rv_mask & rh_mask & 0xFF;
            total += total_v.count_ones() as usize + total_h.count_ones() as usize;
            retained +=
                (total_v & cv_ok).count_ones() as usize + (total_h & ch_ok).count_ones() as usize;
        }
        x += 8;
    }
    while x < w - 1 {
        unsafe {
            let rv = (*r_mid.add(x) - 0.5 * (*r_up.add(x) + *r_dn.add(x))).abs();
            if rv >= 80.0 {
                total += 1;
                let cv = (*c_mid.add(x) - 0.5 * (*c_up.add(x) + *c_dn.add(x))).abs();
                if cv >= 0.60 * rv {
                    retained += 1;
                }
            } else {
                let rh = (*r_mid.add(x) - 0.5 * (*r_mid.add(x - 1) + *r_mid.add(x + 1))).abs();
                if rh >= 80.0 {
                    total += 1;
                    let ch = (*c_mid.add(x) - 0.5 * (*c_mid.add(x - 1) + *c_mid.add(x + 1))).abs();
                    if ch >= 0.60 * rh {
                        retained += 1;
                    }
                }
            }
        }
        x += 1;
    }
    (total, retained)
}
#[cfg(test)]
fn eval_stripe(
    r_pix: &[u8],
    c_pix: &[u8],
    r_luma: &mut [f32],
    c_luma: &mut [f32],
    w: usize,
    rows_here: usize,
) -> (u64, f64, f64, f64, usize, f64, usize) {
    let mut rgb_sq = 0u64;
    let mut luma_sq = 0.0_f64;
    let mut chr_sq = 0.0_f64;
    let mut cchr_sq = 0.0_f64;
    let mut c_cnt = 0usize;
    for (i, (rp, cp)) in r_pix
        .as_chunks::<4>()
        .0
        .iter()
        .zip(c_pix.as_chunks::<4>().0)
        .enumerate()
    {
        let (rb, rg, rr) = (rp[0] as i32, rp[1] as i32, rp[2] as i32);
        let (cb_b, cg, cr_r) = (cp[0] as i32, cp[1] as i32, cp[2] as i32);
        let (db, dg, dr) = ((rb - cb_b) as i64, (rg - cg) as i64, (rr - cr_r) as i64);
        rgb_sq += (db * db + dg * dg + dr * dr) as u64;
        let ry = 0.299_f32 * rr as f32 + 0.587_f32 * rg as f32 + 0.114_f32 * rb as f32;
        let cy = 0.299_f32 * cr_r as f32 + 0.587_f32 * cg as f32 + 0.114_f32 * cb_b as f32;
        r_luma[i] = ry;
        c_luma[i] = cy;
        let dy = (ry - cy) as f64;
        luma_sq += dy * dy;
        let rcb = -0.168736 * rr as f64 - 0.331264 * rg as f64 + 0.5 * rb as f64 + 128.0;
        let rcr = 0.5 * rr as f64 - 0.418688 * rg as f64 - 0.081312 * rb as f64 + 128.0;
        let ccb = -0.168736 * cr_r as f64 - 0.331264 * cg as f64 + 0.5 * cb_b as f64 + 128.0;
        let ccr = 0.5 * cr_r as f64 - 0.418688 * cg as f64 - 0.081312 * cb_b as f64 + 128.0;
        let (dcb, dcr) = (rcb - ccb, rcr - ccr);
        chr_sq += dcb * dcb + dcr * dcr;
        if (rcb - 128.0).abs() + (rcr - 128.0).abs() >= 24.0 {
            cchr_sq += dcb * dcb + dcr * dcr;
            c_cnt += 1;
        }
    }
    let blocks_x = w / 8;
    let blocks_y = rows_here / 8;
    let mut ssim_sum = 0.0_f64;
    if blocks_x > 0 && blocks_y > 0 {
        const C1: f64 = 6.5025;
        const C2: f64 = 58.5225;
        for by in 0..blocks_y {
            for bx in 0..blocks_x {
                let (mut sx, mut sy, mut sxx, mut syy, mut sxy) =
                    (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                for dy in 0..8 {
                    let row = (by * 8 + dy) * w + bx * 8;
                    for dx in 0..8 {
                        let x = r_luma[row + dx] as f64;
                        let y = c_luma[row + dx] as f64;
                        sx += x;
                        sy += y;
                        sxx += x * x;
                        syy += y * y;
                        sxy += x * y;
                    }
                }
                let inv = 1.0 / 64.0;
                let (mx, my) = (sx * inv, sy * inv);
                let vx = (sxx * inv - mx * mx).max(0.0);
                let vy = (syy * inv - my * my).max(0.0);
                let cxy = sxy * inv - mx * my;
                let num = (2.0 * mx * my + C1) * (2.0 * cxy + C2);
                let den = (mx * mx + my * my + C1) * (vx + vy + C2);
                ssim_sum += if den > 0.0 { num / den } else { 1.0 };
            }
        }
    }
    (
        rgb_sq,
        luma_sq,
        chr_sq,
        cchr_sq,
        c_cnt,
        ssim_sum,
        blocks_x * blocks_y,
    )
}

#[cfg(test)]
fn compute_stroke_retention(ref_luma: &[f32], cand_luma: &[f32], w: usize, h: usize) -> f64 {
    if w < 3 || h < 3 {
        return 1.0;
    }

    let mut total_strokes = 0usize;
    let mut retained_strokes = 0usize;

    for y in 1..(h - 1) {
        let row = y * w;
        let up = (y - 1) * w;
        let down = (y + 1) * w;
        for x in 1..(w - 1) {
            let ref_v = (ref_luma[row + x] - 0.5 * (ref_luma[up + x] + ref_luma[down + x])).abs();
            let ref_h =
                (ref_luma[row + x] - 0.5 * (ref_luma[row + x - 1] + ref_luma[row + x + 1])).abs();

            if ref_v >= 80.0 {
                total_strokes += 1;
                let cand_v =
                    (cand_luma[row + x] - 0.5 * (cand_luma[up + x] + cand_luma[down + x])).abs();
                if cand_v >= 0.60 * ref_v {
                    retained_strokes += 1;
                }
            } else if ref_h >= 80.0 {
                total_strokes += 1;
                let cand_h = (cand_luma[row + x]
                    - 0.5 * (cand_luma[row + x - 1] + cand_luma[row + x + 1]))
                    .abs();
                if cand_h >= 0.60 * ref_h {
                    retained_strokes += 1;
                }
            }
        }
    }

    if total_strokes == 0 {
        1.0
    } else {
        (retained_strokes as f64) / (total_strokes as f64)
    }
}

#[cfg(test)]
fn reference_quality(r: &[u8], c: &[u8], w: usize, h: usize) -> QualityMetrics {
    let mut a = vec![0.; w * h];
    let mut b = vec![0.; w * h];
    let (rgb_sq, luma_sq, chr_sq, cchr_sq, c_cnt, ssim_sum, block_count) =
        eval_stripe(r, c, &mut a, &mut b, w, h);
    let mut m = finalize(
        StripeStats {
            rgb_sq,
            luma_sq,
            chr_sq,
            cchr_sq,
            c_cnt,
            ssim_sum,
            block_count,
            ..Default::default()
        },
        w * h,
    );
    m.stroke_retention = compute_stroke_retention(&a, &b, w, h);
    m
}
#[test]
fn quality_matches_scalar_at_stripe_edges() {
    for h in 1..=140usize {
        let w = h % 33 + 1;
        let a: Vec<_> = (0..w * h * 4).map(|i| (i * 137 + i / 13) as u8).collect();
        let mut b = a.clone();
        b[4 * w * h - 2] ^= 255;
        let actual = evaluate_bgra_quality(&a, &b, w as u32, h as u32);
        let expected = reference_quality(&a, &b, w, h);
        assert_eq!(actual.psnr_rgb_db, expected.psnr_rgb_db);
        assert_eq!(actual.stroke_retention, expected.stroke_retention);
        assert!(actual.psnr_rgb_db < 99.);
    }
}

/// Deterministic office/IDE frame generator featuring 1px horizontal/vertical
/// strokes, colored bitmap text on light and dark panes, and an optional
/// static-idle toggle for automated testing.
#[derive(Debug)]
pub struct FineTextCapturer {
    width: u32,
    height: u32,
    seq: u64,
    base_bgra: Vec<u8>,
    static_mode: Arc<AtomicBool>,
}

impl FineTextCapturer {
    pub fn new(width: u32, height: u32) -> Self {
        let base_bgra = build_fine_text_canvas(width, height);
        Self {
            width,
            height,
            seq: 0,
            base_bgra,
            static_mode: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn static_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.static_mode)
    }

    pub fn set_static_mode(&self, idle: bool) {
        self.static_mode.store(idle, Ordering::Release);
    }

    pub fn base_bgra(&self) -> &[u8] {
        &self.base_bgra
    }
}

impl ScreenCapturer for FineTextCapturer {
    fn resolution(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn next_frame(&mut self) -> Result<Option<RawFrame>> {
        if self.static_mode.load(Ordering::Acquire) {
            return Ok(None);
        }

        let mut data = self.base_bgra.clone();
        anyhow::ensure!(!data.is_empty(), "invalid fine-text canvas");
        let stride = self.width.checked_mul(4).ok_or_else(|| anyhow::anyhow!("invalid stride"))?;

        // Draw a small moving indicator bar along the bottom edge so sequential
        // frames trigger real inter-frame motion while leaving text panes stable.
        let bar_y0 = self.height.saturating_sub(24);
        let bar_y1 = self.height.saturating_sub(14);
        let bar_w = (self.width / 16).max(16);
        let bar_x0 = ((self.seq * 12) as u32) % self.width.max(1);
        let bar_x1 = (bar_x0 + bar_w).min(self.width);
        fill_rect_bgra(
            &mut data,
            (self.width, self.height),
            bar_x0,
            bar_y0,
            bar_x1.saturating_sub(bar_x0),
            bar_y1.saturating_sub(bar_y0),
            [40, 210, 60, 255],
        );

        let seq = self.seq;
        self.seq += 1;

        Ok(Some(RawFrame {
            seq,
            width: self.width,
            height: self.height,
            stride,
            format: PixelFormat::Bgra,
            data,
            dirty_rects: vec![Rect {
                x: bar_x0,
                y: bar_y0,
                w: bar_x1.saturating_sub(bar_x0),
                h: bar_y1.saturating_sub(bar_y0),
            }],
            capture_us: unix_now_us(),
        }))
    }
}

fn build_fine_text_canvas(width: u32, height: u32) -> Vec<u8> {
    if width.checked_mul(4).is_none() || width == 0 || height == 0 {
        return Vec::new();
    }
    let Some(len) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&len| len <= isize::MAX as usize)
    else {
        return Vec::new();
    };
    let mut buf = vec![0u8; len];

    // Light document background on the left half
    fill_rect_bgra(&mut buf, (width, height), 0, 0, width / 2, height, [250, 248, 245, 255]);
    // Dark IDE background on the right half
    fill_rect_bgra(
        &mut buf,
        (width, height),
        width / 2,
        0,
        width - width / 2,
        height,
        [30, 24, 20, 255],
    );

    // 1px horizontal and vertical thin-stroke grids (mimic CJK horizontal strokes and UI hairlines)
    for step in 0..16 {
        let y = 40 + step * 10;
        fill_rect_bgra(&mut buf, (width, height), 40, y, 220, 1, [20, 20, 20, 255]);
        let y_dark = 40 + step * 10;
        fill_rect_bgra(
            &mut buf,
            (width, height),
            width / 2 + 40,
            y_dark,
            220,
            1,
            [230, 235, 240, 255],
        );
    }
    for step in 0..16 {
        let x = 280 + step * 10;
        fill_rect_bgra(&mut buf, (width, height), x, 40, 1, 160, [20, 20, 20, 255]);
    }

    // Crisp 1x scale (5x7 bitmap, 1px strokes) colored text on light background
    let light_lines: [(&str, [u8; 4]); 6] = [
        ("TEXT: 1PX STROKE CLARITY CHECK 0123456789", [15, 15, 15, 255]),
        ("FN ENCODE(FRAME: &RAWFRAME) -> RESULT<PACKET>", [180, 70, 20, 255]),
        ("ERROR[E0425]: HIGH-CHROMA CRIMSON TEXT TEST", [50, 20, 220, 255]),
        ("OK: QUIC ZERO-COPY + YUV 4:4:4 VERIFIED", [40, 145, 25, 255]),
        ("WARN: 4:2:0 CHROMA SUBSAMPLING BLURS RED/BLUE", [180, 30, 170, 255]),
        ("LOCALDESK :: 1920X1080 @ 60FPS LOW LATENCY", [20, 20, 20, 255]),
    ];
    for (idx, (line, color)) in light_lines.iter().enumerate() {
        draw_text_5x7(
            &mut buf,
            (width, height),
            40,
            240 + (idx as u32) * 28,
            1,
            line,
            *color,
        );
        draw_text_5x7(
            &mut buf,
            (width, height),
            40,
            440 + (idx as u32) * 36,
            2,
            line,
            *color,
        );
    }

    // Crisp 1x scale colored code lines on dark IDE background
    let dark_x = width / 2 + 40;
    let dark_lines: [(&str, [u8; 4]); 6] = [
        ("RUST_IDE :: CRATES/LOCALDESK-MEDIA/SRC/LIB.RS", [240, 240, 240, 255]),
        ("PUB FN DECODE(&MUT SELF, PKT: &ENCODEDPACKET)", [255, 180, 80, 255]),
        ("LET CHROMA = CHROMAFORMAT::YUV444;", [110, 110, 255, 255]),
        ("ASSERT!(SSIM >= 0.96 && STROKE >= 0.90);", [110, 245, 130, 255]),
        ("NET: 0.2MS | ENC: 8.1MS | DEC: 8.5MS", [245, 220, 90, 255]),
        ("0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ +-*/=", [230, 150, 240, 255]),
    ];
    for (idx, (line, color)) in dark_lines.iter().enumerate() {
        draw_text_5x7(
            &mut buf,
            (width, height),
            dark_x,
            240 + (idx as u32) * 28,
            1,
            line,
            *color,
        );
        draw_text_5x7(
            &mut buf,
            (width, height),
            dark_x,
            440 + (idx as u32) * 36,
            2,
            line,
            *color,
        );
    }

    buf
}

fn fill_rect_bgra(
    buf: &mut [u8],
    (img_w, img_h): (u32, u32),
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    bgra: [u8; 4],
) {
    let x_end = (x.saturating_add(w)).min(img_w);
    let y_end = (y.saturating_add(h)).min(img_h);
    for py in y..y_end {
        let row_off = (py * img_w) as usize;
        for px in x..x_end {
            let idx = (row_off + px as usize) * 4;
            buf[idx..idx + 4].copy_from_slice(&bgra);
        }
    }
}

fn draw_text_5x7(
    buf: &mut [u8],
    (img_w, img_h): (u32, u32),
    start_x: u32,
    start_y: u32,
    scale: u32,
    text: &str,
    bgra: [u8; 4],
) {
    let mut cursor_x = start_x;
    for ch in text.chars() {
        let glyph = glyph_5x7(ch.to_ascii_uppercase());
        for (row_idx, &row_bits) in glyph.iter().enumerate() {
            for col in 0..5u32 {
                if (row_bits >> (4 - col)) & 1 == 1 {
                    fill_rect_bgra(
                        buf,
                        (img_w, img_h),
                        cursor_x + col * scale,
                        start_y + (row_idx as u32) * scale,
                        scale,
                        scale,
                        bgra,
                    );
                }
            }
        }
        cursor_x += 6 * scale;
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        ',' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00100, 0b00100, 0b01000],
        ';' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b01000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        '*' => [0b00000, 0b10101, 0b01110, 0b11111, 0b01110, 0b10101, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '=' => [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '<' => [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
        '>' => [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        '&' => [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
        '|' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        '@' => [0b01110, 0b10001, 0b10111, 0b10101, 0b10110, 0b10000, 0b01110],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "BGRA buffer smaller")]
    fn overflowing_bgra_size_is_rejected_before_allocation() {
        evaluate_bgra_quality(&[], &[], u32::MAX, u32::MAX);
    }

    #[test]
    fn identical_frames_score_perfect() {
        let cap = FineTextCapturer::new(640, 360);
        let q = evaluate_bgra_quality(cap.base_bgra(), cap.base_bgra(), 640, 360);
        assert_eq!(q.psnr_rgb_db, 99.0);
        assert_eq!(q.psnr_luma_db, 99.0);
        assert_eq!(q.psnr_chroma_db, 99.0);
        assert_eq!(q.psnr_colored_chroma_db, 99.0);
        assert!(q.ssim_luma > 0.9999);
        assert_eq!(q.stroke_retention, 1.0);
    }

    #[test]
    fn nearest_neighbor_row_drop_caught_by_stroke_retention() {
        let cap = FineTextCapturer::new(1920, 1080);
        let src = cap.base_bgra();
        // Simulate 2/3 nearest-neighbor downscale (1920x1080 -> 1280x720) and upscale back,
        // mirroring the exact stroke loss seen with unconfigured SDL2 scaling.
        let (dw, dh) = (1280usize, 720usize);
        let (sw, sh) = (1920usize, 1080usize);
        let mut down = vec![0u8; dw * dh * 4];
        for y in 0..dh {
            let sy = (y * sh) / dh;
            for x in 0..dw {
                let sx = (x * sw) / dw;
                let sidx = (sy * sw + sx) * 4;
                let didx = (y * dw + x) * 4;
                down[didx..didx + 4].copy_from_slice(&src[sidx..sidx + 4]);
            }
        }
        let mut up = vec![0u8; sw * sh * 4];
        for y in 0..sh {
            let dy = (y * dh) / sh;
            for x in 0..sw {
                let dx = (x * dw) / sw;
                let didx = (dy * dw + dx) * 4;
                let uidx = (y * sw + x) * 4;
                up[uidx..uidx + 4].copy_from_slice(&down[didx..didx + 4]);
            }
        }

        let q = evaluate_bgra_quality(src, &up, 1920, 1080);
        println!("nearest-neighbor 2/3 scaling metrics: {q:?}");
        assert!(
            q.stroke_retention < 0.80,
            "expected stroke_retention < 0.80, got {}",
            q.stroke_retention
        );
    }

    #[test]
    fn fine_text_capturer_dynamic_and_static() {
        let mut cap = FineTextCapturer::new(640, 360);
        let f0 = cap.next_frame().unwrap().expect("frame 0");
        let f1 = cap.next_frame().unwrap().expect("frame 1");
        assert_eq!(f0.format, PixelFormat::Bgra);
        assert_ne!(f0.data, f1.data);

        cap.set_static_mode(true);
        assert!(cap.next_frame().unwrap().is_none());
        cap.set_static_mode(false);
        assert!(cap.next_frame().unwrap().is_some());
    }

    #[test]
    fn counterexample_evaluate_bgra_quality_covers_all_bottom_rows_across_heights() {
        let w = 64u32;
        for h in 1..=140u32 {
            let reference = vec![128u8; (w * h * 4) as usize];
            let mut candidate = reference.clone();
            // Corrupt ONLY the bottom-most row (`h - 1`); previously heights like 71 on 4
            // threads truncated `threads * stripe_rows = 64 < 71` and returned 99.0 dB!
            let row_start = ((h - 1) * w * 4) as usize;
            candidate[row_start] = 0;
            candidate[row_start + 1] = 0;
            candidate[row_start + 2] = 0;
            let q = evaluate_bgra_quality(&reference, &candidate, w, h);
            assert!(
                q.psnr_rgb_db < 99.0,
                "height {h}: bottom row corruption silently dropped (psnr={})",
                q.psnr_rgb_db
            );
        }
    }
}

#[cfg(test)]
#[test]
fn pbt_quality_oracle() {
    crate::pbt::check(|c| {
        let (w, h) = (c.at(0) as usize % 144, c.at(1) as usize % 141);
        let mut a = vec![0; w * h * 4];
        for (i, b) in a.iter_mut().enumerate() {
            *b = (i as u64).wrapping_mul(c.at(2) | 1).rotate_left(19) as u8;
        }
        let mut b = a.clone();
        if !b.is_empty() {
            let last = b.len() - 2;
            b[last] ^= 255;
        }
        for full in [false, true] {
            if full {
                for (i, p) in b.iter_mut().enumerate() {
                    *p ^= i as u8;
                }
            }
            let m = evaluate_bgra_quality(&a, &b, w as u32, h as u32);
            let r = reference_quality(&a, &b, w, h);
            if !full && !b.is_empty() {
                assert!(m.psnr_rgb_db < 99.);
            }
            assert_eq!(m.psnr_rgb_db, r.psnr_rgb_db);
            assert_eq!(m.stroke_retention, r.stroke_retention);
            for (x, y) in [
                (m.psnr_luma_db, r.psnr_luma_db),
                (m.ssim_luma, r.ssim_luma),
                (m.psnr_chroma_db, r.psnr_chroma_db),
                (m.psnr_colored_chroma_db, r.psnr_colored_chroma_db),
            ] {
                assert!((x - y).abs() <= 1e-9);
            }
        }
    });
}
