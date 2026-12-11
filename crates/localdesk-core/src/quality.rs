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
    let px_count = w * h;
    assert!(
        reference.len() >= px_count * 4 && candidate.len() >= px_count * 4,
        "BGRA buffer smaller than {w}x{h}x4"
    );

    let mut ref_luma = Vec::with_capacity(px_count);
    let mut cand_luma = Vec::with_capacity(px_count);

    let mut rgb_sq_err = 0.0_f64;
    let mut luma_sq_err = 0.0_f64;
    let mut chroma_sq_err = 0.0_f64;
    let mut colored_chroma_sq_err = 0.0_f64;
    let mut colored_count = 0usize;

    for i in 0..px_count {
        let base = i * 4;
        let rb = reference[base] as f64;
        let rg = reference[base + 1] as f64;
        let rr = reference[base + 2] as f64;

        let cb_b = candidate[base] as f64;
        let cg = candidate[base + 1] as f64;
        let cr_r = candidate[base + 2] as f64;

        let db = rb - cb_b;
        let dg = rg - cg;
        let dr = rr - cr_r;
        rgb_sq_err += db * db + dg * dg + dr * dr;

        let ry = 0.299 * rr + 0.587 * rg + 0.114 * rb;
        let cy = 0.299 * cr_r + 0.587 * cg + 0.114 * cb_b;
        ref_luma.push(ry);
        cand_luma.push(cy);
        let dy = ry - cy;
        luma_sq_err += dy * dy;

        let rcb = -0.168736 * rr - 0.331264 * rg + 0.5 * rb + 128.0;
        let rcr = 0.5 * rr - 0.418688 * rg - 0.081312 * rb + 128.0;
        let ccb = -0.168736 * cr_r - 0.331264 * cg + 0.5 * cb_b + 128.0;
        let ccr = 0.5 * cr_r - 0.418688 * cg - 0.081312 * cb_b + 128.0;
        let dcb = rcb - ccb;
        let dcr = rcr - ccr;
        chroma_sq_err += dcb * dcb + dcr * dcr;

        if (rcb - 128.0).abs() + (rcr - 128.0).abs() >= 24.0 {
            colored_chroma_sq_err += dcb * dcb + dcr * dcr;
            colored_count += 1;
        }
    }

    let n = px_count.max(1) as f64;
    let psnr_rgb_db = mse_to_psnr(rgb_sq_err / (3.0 * n));
    let psnr_luma_db = mse_to_psnr(luma_sq_err / n);
    let psnr_chroma_db = mse_to_psnr(chroma_sq_err / (2.0 * n));
    let psnr_colored_chroma_db = if colored_count == 0 {
        99.0
    } else {
        mse_to_psnr(colored_chroma_sq_err / (2.0 * (colored_count as f64)))
    };
    let ssim_luma = compute_ssim_8x8(&ref_luma, &cand_luma, w, h);
    let stroke_retention = compute_stroke_retention(&ref_luma, &cand_luma, w, h);

    QualityMetrics {
        psnr_rgb_db,
        psnr_luma_db,
        psnr_chroma_db,
        psnr_colored_chroma_db,
        ssim_luma,
        stroke_retention,
    }
}

fn mse_to_psnr(mse: f64) -> f64 {
    if mse <= 1e-12 {
        99.0
    } else {
        (10.0 * ((255.0 * 255.0) / mse).log10()).min(99.0)
    }
}

fn compute_ssim_8x8(ref_luma: &[f64], cand_luma: &[f64], w: usize, h: usize) -> f64 {
    const C1: f64 = 6.5025; // (0.01 * 255)^2
    const C2: f64 = 58.5225; // (0.03 * 255)^2

    let blocks_x = w / 8;
    let blocks_y = h / 8;
    if blocks_x == 0 || blocks_y == 0 {
        return 1.0;
    }

    let mut ssim_sum = 0.0_f64;
    let mut block_count = 0usize;

    for by in 0..blocks_y {
        for bx in 0..blocks_x {
            let mut sum_x = 0.0_f64;
            let mut sum_y = 0.0_f64;
            let mut sum_xx = 0.0_f64;
            let mut sum_yy = 0.0_f64;
            let mut sum_xy = 0.0_f64;

            for dy in 0..8 {
                let row = (by * 8 + dy) * w + bx * 8;
                for dx in 0..8 {
                    let x = ref_luma[row + dx];
                    let y = cand_luma[row + dx];
                    sum_x += x;
                    sum_y += y;
                    sum_xx += x * x;
                    sum_yy += y * y;
                    sum_xy += x * y;
                }
            }

            let inv = 1.0 / 64.0;
            let mu_x = sum_x * inv;
            let mu_y = sum_y * inv;
            let var_x = (sum_xx * inv - mu_x * mu_x).max(0.0);
            let var_y = (sum_yy * inv - mu_y * mu_y).max(0.0);
            let cov_xy = sum_xy * inv - mu_x * mu_y;

            let num = (2.0 * mu_x * mu_y + C1) * (2.0 * cov_xy + C2);
            let den = (mu_x * mu_x + mu_y * mu_y + C1) * (var_x + var_y + C2);
            ssim_sum += if den > 0.0 { num / den } else { 1.0 };
            block_count += 1;
        }
    }

    ssim_sum / (block_count.max(1) as f64)
}

fn compute_stroke_retention(ref_luma: &[f64], cand_luma: &[f64], w: usize, h: usize) -> f64 {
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
        let stride = self.width * 4;

        // Draw a small moving indicator bar along the bottom edge so sequential
        // frames trigger real inter-frame motion while leaving text panes stable.
        let bar_y0 = self.height.saturating_sub(24);
        let bar_y1 = self.height.saturating_sub(14);
        let bar_w = (self.width / 16).max(16);
        let bar_x0 = ((self.seq * 12) as u32) % self.width.max(1);
        let bar_x1 = (bar_x0 + bar_w).min(self.width);
        fill_rect_bgra(
            &mut data,
            self.width,
            self.height,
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
    let mut buf = vec![0u8; (width * height * 4) as usize];

    // Light document background on the left half
    fill_rect_bgra(&mut buf, width, height, 0, 0, width / 2, height, [250, 248, 245, 255]);
    // Dark IDE background on the right half
    fill_rect_bgra(
        &mut buf,
        width,
        height,
        width / 2,
        0,
        width - width / 2,
        height,
        [30, 24, 20, 255],
    );

    // 1px horizontal and vertical thin-stroke grids (mimic CJK horizontal strokes and UI hairlines)
    for step in 0..16 {
        let y = 40 + step * 10;
        fill_rect_bgra(&mut buf, width, height, 40, y, 220, 1, [20, 20, 20, 255]);
        let y_dark = 40 + step * 10;
        fill_rect_bgra(
            &mut buf,
            width,
            height,
            width / 2 + 40,
            y_dark,
            220,
            1,
            [230, 235, 240, 255],
        );
    }
    for step in 0..16 {
        let x = 280 + step * 10;
        fill_rect_bgra(&mut buf, width, height, x, 40, 1, 160, [20, 20, 20, 255]);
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
            width,
            height,
            40,
            240 + (idx as u32) * 28,
            1,
            line,
            *color,
        );
        draw_text_5x7(
            &mut buf,
            width,
            height,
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
            width,
            height,
            dark_x,
            240 + (idx as u32) * 28,
            1,
            line,
            *color,
        );
        draw_text_5x7(
            &mut buf,
            width,
            height,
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
    img_w: u32,
    img_h: u32,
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
    img_w: u32,
    img_h: u32,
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
                        img_w,
                        img_h,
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
                let dx = (x * dw) / dw.max(1) * 0 + (x * dw) / sw;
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
}
