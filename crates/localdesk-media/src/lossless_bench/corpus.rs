use localdesk_core::FineTextCapturer;

/// Deterministic desktop workload scenario for lossless/low-latency Pareto benchmarking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BenchScenario {
    /// Static dense IDE/text desktop with ~1.5-2.5% local typing/cursor dirty region per frame.
    TinyDirty,
    /// Dense colored 1px text/code viewport scrolling vertically by 20 px/frame.
    CodeScroll,
    /// Split desktop: crisp static dark IDE on left, animated gradient/texture/cards on right.
    MixedDesktop,
    /// 100% pixels changing every frame with rich multi-frequency texture + crisp 1px overlay.
    FullMotionHighEntropy,
}

impl BenchScenario {
    pub const ALL: [BenchScenario; 4] = [
        BenchScenario::TinyDirty,
        BenchScenario::CodeScroll,
        BenchScenario::MixedDesktop,
        BenchScenario::FullMotionHighEntropy,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            BenchScenario::TinyDirty => "tiny_dirty",
            BenchScenario::CodeScroll => "code_scroll",
            BenchScenario::MixedDesktop => "mixed_desktop",
            BenchScenario::FullMotionHighEntropy => "full_motion_high_entropy",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tiny_dirty" | "tiny-dirty" => Some(BenchScenario::TinyDirty),
            "code_scroll" | "code-scroll" => Some(BenchScenario::CodeScroll),
            "mixed_desktop" | "mixed-desktop" => Some(BenchScenario::MixedDesktop),
            "full_motion_high_entropy" | "full-motion-high-entropy" | "full_motion" => {
                Some(BenchScenario::FullMotionHighEntropy)
            }
            _ => None,
        }
    }
}

/// Exact RGB channel-wise pixel error statistics between reference and candidate BGRA frames.
/// Alpha channel is ignored (`B, G, R` only).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PixelErrorStats {
    pub bit_exact: bool,
    pub mae: f64,
    pub max_channel_err: u8,
    pub diff_pixels: usize,
    pub total_pixels: usize,
}

/// Computes exact RGB pixel error metrics between tightly packed `reference` and `candidate` BGRA buffers.
pub fn compute_pixel_error_stats(
    reference: &[u8],
    candidate: &[u8],
    width: u32,
    height: u32,
) -> PixelErrorStats {
    let total_pixels = (width as usize).saturating_mul(height as usize);
    let expected_bytes = total_pixels.saturating_mul(4);
    assert!(
        reference.len() >= expected_bytes && candidate.len() >= expected_bytes,
        "BGRA buffer smaller than {width}x{height}x4"
    );
    if total_pixels == 0 {
        return PixelErrorStats {
            bit_exact: true,
            mae: 0.0,
            max_channel_err: 0,
            diff_pixels: 0,
            total_pixels: 0,
        };
    }

    let mut abs_sum: u64 = 0;
    let mut max_err: u8 = 0;
    let mut diff_pixels: usize = 0;

    for (rp, cp) in reference[..expected_bytes]
        .chunks_exact(4)
        .zip(candidate[..expected_bytes].chunks_exact(4))
    {
        let db = rp[0].abs_diff(cp[0]);
        let dg = rp[1].abs_diff(cp[1]);
        let dr = rp[2].abs_diff(cp[2]);
        let px_max = db.max(dg).max(dr);
        if px_max != 0 {
            diff_pixels += 1;
            if px_max > max_err {
                max_err = px_max;
            }
            abs_sum += u64::from(db) + u64::from(dg) + u64::from(dr);
        }
    }

    PixelErrorStats {
        bit_exact: diff_pixels == 0,
        mae: (abs_sum as f64) / (3.0 * total_pixels as f64),
        max_channel_err: max_err,
        diff_pixels,
        total_pixels,
    }
}

/// Stateful deterministic BGRA frame generator for a single `(scenario, width, height)`.
/// Precomputes static canvas textures once so per-frame generation is fast and constant-memory.
pub struct CorpusGenerator {
    scenario: BenchScenario,
    width: u32,
    height: u32,
    base_bgra: Vec<u8>,
    scroll_canvas: Vec<u8>,
    scroll_canvas_h: u32,
}

impl CorpusGenerator {
    pub fn new(scenario: BenchScenario, width: u32, height: u32) -> Self {
        let base_bgra = build_dense_desktop_base(width, height);
        let (scroll_canvas, scroll_canvas_h) = if scenario == BenchScenario::CodeScroll {
            let canvas_h = height.saturating_mul(2).max(512);
            (build_dense_code_scroll_canvas(width, canvas_h), canvas_h)
        } else {
            (Vec::new(), 0)
        };

        Self {
            scenario,
            width,
            height,
            base_bgra,
            scroll_canvas,
            scroll_canvas_h,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn scenario(&self) -> BenchScenario {
        self.scenario
    }

    /// Writes frame `frame_idx` (tightly packed BGRA, alpha=255) into `out`.
    pub fn write_frame(&self, frame_idx: usize, out: &mut Vec<u8>) {
        let byte_len = (self.width as usize) * (self.height as usize) * 4;
        out.resize(byte_len, 0);

        match self.scenario {
            BenchScenario::TinyDirty => self.write_tiny_dirty(frame_idx, out),
            BenchScenario::CodeScroll => self.write_code_scroll(frame_idx, out),
            BenchScenario::MixedDesktop => self.write_mixed_desktop(frame_idx, out),
            BenchScenario::FullMotionHighEntropy => self.write_full_motion(frame_idx, out),
        }
    }

    fn write_tiny_dirty(&self, frame_idx: usize, out: &mut [u8]) {
        out.copy_from_slice(&self.base_bgra);
        let w = self.width;
        let h = self.height;

        // 1) Blinking / advancing typing cursor + active token highlight (~0.8% pixels)
        let line_y = ((h / 4) + ((frame_idx as u32 / 12) % 8) * 24).min(h.saturating_sub(40));
        let cursor_x = (w / 2 + 80 + ((frame_idx as u32 * 12) % 240)).min(w.saturating_sub(32));
        let patch_w = 180.min(w.saturating_sub(w / 2 + 60));
        fill_rect(
            out,
            w,
            h,
            w / 2 + 60,
            line_y,
            patch_w,
            18,
            [38, 32, 26, 255],
        );
        let token = match frame_idx % 4 {
            0 => "LET DELTA = X0 + Y1;",
            1 => "FN ENCODE_TILE(R);",
            2 => "IF DIRTY { WRITE(); }",
            _ => "RET OK(PIXELS_EXACT);",
        };
        draw_text_5x7(
            out,
            w,
            h,
            w / 2 + 66,
            line_y + 4,
            1,
            token,
            [130, 235, 160, 255],
        );
        if frame_idx % 2 == 0 {
            fill_rect(out, w, h, cursor_x, line_y + 2, 2, 14, [245, 220, 110, 255]);
        }

        // 2) Small moving progress indicator in status bar (~0.8% pixels)
        let bar_y = h.saturating_sub(24);
        let bar_w = (w / 14).max(32);
        let bar_x = ((frame_idx as u32 * 16) % w.max(1)).min(w.saturating_sub(bar_w));
        fill_rect(out, w, h, 0, bar_y, w, 16, [24, 22, 20, 255]);
        fill_rect(out, w, h, bar_x, bar_y + 2, bar_w, 12, [65, 205, 95, 255]);
    }

    fn write_code_scroll(&self, frame_idx: usize, out: &mut [u8]) {
        out.copy_from_slice(&self.base_bgra);
        let w = self.width;
        let h = self.height;
        let top_chrome = 48u32.min(h / 8);
        let bot_chrome = 32u32.min(h / 8);
        let left_chrome = 240u32.min(w / 5);
        let right_margin = 16u32.min(w / 16);

        let vp_x = left_chrome;
        let vp_w = w.saturating_sub(left_chrome + right_margin);
        let vp_h = h.saturating_sub(top_chrome + bot_chrome);
        if vp_w == 0 || vp_h == 0 || self.scroll_canvas_h == 0 {
            return;
        }

        let scroll_step = 20u32;
        let offset_y = ((frame_idx as u32).saturating_mul(scroll_step)) % self.scroll_canvas_h;
        let row_bytes = (vp_w as usize) * 4;
        let src_stride = (w as usize) * 4;
        let dst_stride = (w as usize) * 4;

        for dy in 0..vp_h {
            let sy = (offset_y + dy) % self.scroll_canvas_h;
            let src_off = (sy as usize) * src_stride + (vp_x as usize) * 4;
            let dst_off = ((top_chrome + dy) as usize) * dst_stride + (vp_x as usize) * 4;
            out[dst_off..dst_off + row_bytes]
                .copy_from_slice(&self.scroll_canvas[src_off..src_off + row_bytes]);
        }
    }

    fn write_mixed_desktop(&self, frame_idx: usize, out: &mut [u8]) {
        out.copy_from_slice(&self.base_bgra);
        let w = self.width as usize;
        let h = self.height as usize;
        let split_x = w / 2;
        let t = frame_idx as u32;

        // Right half: animated multi-hue smooth gradient + fine 2px grid + sliding crisp UI card
        let row_stride = w * 4;
        for y in 40..h.saturating_sub(32) {
            let row = &mut out[y * row_stride..(y + 1) * row_stride];
            let y_u32 = y as u32;
            for x in split_x..w {
                let x_u32 = (x - split_x) as u32;
                let r = ((x_u32.wrapping_mul(3) + t.wrapping_mul(5)) & 0xFF) as u8;
                let g = ((y_u32.wrapping_mul(2) + t.wrapping_mul(3)) & 0xFF) as u8;
                let b = (((x_u32 ^ y_u32).wrapping_add(t.wrapping_mul(7))) & 0xFF) as u8;
                let idx = x * 4;
                row[idx] = b;
                row[idx + 1] = g;
                row[idx + 2] = r;
                row[idx + 3] = 255;
            }
        }

        // Overlay a sharp moving UI card with 1px border and colored text inside right half
        let half_w = self.width / 2;
        let card_w = (self.width / 4)
            .max(64)
            .min(half_w.saturating_sub(32))
            .max(1);
        let card_h = 120u32.min(self.height / 3).max(16);
        let x_span = half_w.saturating_sub(card_w + 24).max(1);
        let y_span = self.height.saturating_sub(card_h + 110).max(1);
        let card_x = half_w + 16 + ((t * 7) % x_span);
        let card_y = 72 + ((t * 3) % y_span);
        fill_rect(out, self.width, self.height, card_x, card_y, card_w, card_h, [24, 28, 36, 255]);
        fill_rect(out, self.width, self.height, card_x, card_y, card_w, 1, [240, 240, 240, 255]);
        fill_rect(
            out,
            self.width,
            self.height,
            card_x,
            card_y + card_h - 1,
            card_w,
            1,
            [240, 240, 240, 255],
        );
        draw_text_5x7(
            out,
            self.width,
            self.height,
            card_x + 12,
            card_y + 18,
            1,
            "MIXED DESKTOP STREAM",
            [90, 230, 255, 255],
        );
        draw_text_5x7(
            out,
            self.width,
            self.height,
            card_x + 12,
            card_y + 40,
            1,
            "1PX STROKE + MOTION",
            [255, 110, 120, 255],
        );
    }

    fn write_full_motion(&self, frame_idx: usize, out: &mut [u8]) {
        let w = self.width as usize;
        let h = self.height as usize;
        let t = (frame_idx as u32).wrapping_add(1);

        // Full-frame high-entropy deterministic pixel synthesis (every pixel changes every frame)
        for y in 0..h {
            let row = &mut out[y * w * 4..(y + 1) * w * 4];
            let y32 = y as u32;
            let row_hash = splitmix32(y32.wrapping_mul(0x9E37_79B9) ^ t.wrapping_mul(0x85EB_CA6B));
            for x in 0..w {
                let x32 = x as u32;
                let hval = splitmix32(
                    row_hash
                        ^ x32.wrapping_mul(0xC2B2_AE35)
                        ^ t.rotate_left((x32 & 15) as u32),
                );
                // Mix structured multi-frequency color waves with pseudo-random fine texture
                // so lossless compressors cannot collapse it to RLE while still keeping rich color.
                let wave_b = ((x32.wrapping_add(t.wrapping_mul(3))) ^ y32) as u8;
                let wave_g = ((y32.wrapping_mul(3).wrapping_add(t.wrapping_mul(5))) & 0xFF) as u8;
                let wave_r = ((x32.wrapping_mul(5).wrapping_sub(y32).wrapping_add(t.wrapping_mul(7))) & 0xFF) as u8;
                let noise_b = (hval & 0x3F) as u8;
                let noise_g = ((hval >> 8) & 0x3F) as u8;
                let noise_r = ((hval >> 16) & 0x3F) as u8;

                let idx = x * 4;
                row[idx] = (wave_b & 0xC0) | noise_b;
                row[idx + 1] = (wave_g & 0xC0) | noise_g;
                row[idx + 2] = (wave_r & 0xC0) | noise_r;
                row[idx + 3] = 255;
            }
        }

        // Add crisp 1px colored text badge moving across the frame so stroke_retention stays meaningful
        let box_w = 280u32.min(self.width / 3).max(64).min(self.width);
        let box_h = 60u32.min(self.height / 4).max(32).min(self.height);
        let box_x = 16 + ((t * 11) % self.width.saturating_sub(box_w + 32).max(1));
        let box_y = 16 + ((t * 7) % self.height.saturating_sub(box_h + 32).max(1));
        fill_rect(out, self.width, self.height, box_x, box_y, box_w, box_h, [20, 22, 28, 255]);
        fill_rect(out, self.width, self.height, box_x, box_y, box_w, 1, [255, 255, 255, 255]);
        draw_text_5x7(
            out,
            self.width,
            self.height,
            box_x + 12,
            box_y + 16,
            1,
            "HIGH ENTROPY BENCHMARK",
            [80, 250, 140, 255],
        );
        draw_text_5x7(
            out,
            self.width,
            self.height,
            box_x + 12,
            box_y + 34,
            1,
            "1PX STROKE RETENTION",
            [70, 90, 255, 255],
        );
    }
}

#[inline(always)]
fn splitmix32(mut x: u32) -> u32 {
    x = x.wrapping_add(0x9E37_79B9);
    x = (x ^ (x >> 16)).wrapping_mul(0x85EB_CA6B);
    x = (x ^ (x >> 13)).wrapping_mul(0xC2B2_AE35);
    x ^ (x >> 16)
}

fn build_dense_desktop_base(width: u32, height: u32) -> Vec<u8> {
    let mut buf = FineTextCapturer::new(width, height).base_bgra().to_vec();
    // Fill lower half with realistic syntax-highlighted code/UI lines so 1080p/1440p frames
    // aren't mostly empty flat background.
    let lines: [(&str, [u8; 4]); 8] = [
        ("IMPL VIDEOENCODER FOR LOSSLESSTILECODEC {", [195, 210, 225, 255]),
        ("  LET DIRTY = SCAN_TILES_32X32(CURR, PREV);", [110, 215, 255, 255]),
        ("  IF SCROLL_DY != 0 { EMIT_MOVERECT(DY); }", [125, 240, 145, 255]),
        ("  ASSERT_EQ!(MAE, 0.0); // BIT-EXACT RGB", [95, 115, 255, 255]),
        ("  FN ENCODE_ROW(&MUT SELF, ROW: &[U32]) {", [245, 210, 95, 255]),
        ("    MATCH DELTA { -2..=1 => DIFF_BYTE(), }", [220, 160, 245, 255]),
        ("  } // PARETO: LATENCY VS BITRATE VS MAE", [150, 165, 180, 255]),
        ("}", [195, 210, 225, 255]),
    ];

    let mut y = 680u32;
    let mut row_num = 0usize;
    while y + 16 < height.saturating_sub(32) {
        let (txt, dark_color) = lines[row_num % lines.len()];
        let light_color = [
            (dark_color[0] / 2).min(160),
            (dark_color[1] / 2).min(140),
            (dark_color[2] / 2).min(180),
            255,
        ];
        draw_text_5x7(&mut buf, width, height, 40, y, 1, txt, light_color);
        draw_text_5x7(
            &mut buf,
            width,
            height,
            width / 2 + 40,
            y,
            1,
            txt,
            dark_color,
        );
        y += 18;
        row_num += 1;
    }

    // Top chrome header bar
    fill_rect(&mut buf, width, height, 0, 0, width, 36, [36, 34, 32, 255]);
    draw_text_5x7(
        &mut buf,
        width,
        height,
        20,
        12,
        1,
        "LOCALDESK IDE :: PARETO LOSSLESS BENCHMARK CORPUS",
        [235, 235, 235, 255],
    );
    buf
}

fn build_dense_code_scroll_canvas(width: u32, canvas_h: u32) -> Vec<u8> {
    let mut buf = vec![0u8; (width as usize) * (canvas_h as usize) * 4];
    fill_rect(&mut buf, width, canvas_h, 0, 0, width, canvas_h, [28, 24, 21, 255]);

    let snippets: [(&str, [u8; 4]); 10] = [
        ("001  PUB FN BENCH_CODEC(CORPUS: &CORPUS) -> RESULT<ROW> {", [235, 235, 240, 255]),
        ("002    LET T0 = INSTANT::NOW();", [120, 210, 255, 255]),
        ("003    LET PKT = CODEC.ENCODE_FRAME(BGRA, IDX)?;", [140, 245, 145, 255]),
        ("004    LET DEC = CODEC.DECODE_FRAME(&PKT, &MUT OUT)?;", [255, 185, 95, 255]),
        ("005    LET ERR = COMPUTE_PIXEL_ERROR_STATS(BGRA, &OUT);", [105, 115, 255, 255]),
        ("006    // ZERO-COPY GPU TILE KERNEL (32X32 WARP-PER-TILE)", [155, 165, 175, 255]),
        ("007    IF ERR.BIT_EXACT { PASS += 1; }", [115, 245, 180, 255]),
        ("008    ELSE { RECORD_PSNR_AND_STROKE(BGRA, &OUT); }", [245, 130, 215, 255]),
        ("009    METRICS.PUSH(ENC_US, DEC_US, PKT.LEN());", [245, 230, 105, 255]),
        ("010  }", [235, 235, 240, 255]),
    ];

    let mut y = 8u32;
    let mut idx = 0usize;
    while y + 14 < canvas_h {
        let (text, color) = snippets[idx % snippets.len()];
        let left_chrome = 240u32.min(width / 5);
        // Left column + right column inside viewport so high-width (1440p) also stays dense
        draw_text_5x7(&mut buf, width, canvas_h, left_chrome + 16, y, 1, text, color);
        if width > 1280 {
            draw_text_5x7(
                &mut buf,
                width,
                canvas_h,
                width / 2 + 120,
                y,
                1,
                text,
                color,
            );
        }
        // Subtle 1px horizontal divider every 10 lines
        if idx % 10 == 9 {
            let div_w = width.saturating_sub(left_chrome + 20);
            fill_rect(&mut buf, width, canvas_h, left_chrome, y + 11, div_w, 1, [55, 58, 66, 255]);
        }
        y += 16;
        idx += 1;
    }
    buf
}

fn fill_rect(
    buf: &mut [u8],
    img_w: u32,
    img_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    bgra: [u8; 4],
) {
    let x_end = x.saturating_add(w).min(img_w);
    let y_end = y.saturating_add(h).min(img_h);
    if x >= x_end || y >= y_end {
        return;
    }
    let px_val = u32::from_le_bytes(bgra);
    let row_stride = img_w as usize;
    for py in y..y_end {
        let row_off = (py as usize) * row_stride;
        for px in x..x_end {
            let idx = (row_off + px as usize) * 4;
            buf[idx..idx + 4].copy_from_slice(&px_val.to_le_bytes());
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
                    fill_rect(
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
        '<' => [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
        '>' => [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        '{' => [0b00110, 0b00100, 0b00100, 0b01000, 0b00100, 0b00100, 0b00110],
        '}' => [0b01100, 0b00100, 0b00100, 0b00010, 0b00100, 0b00100, 0b01100],
        '&' => [0b01100, 0b10010, 0b10100, 0b01000, 0b10101, 0b10010, 0b01101],
        '=' => [0b00000, 0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        '|' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        '?' => [0b01110, 0b10001, 0b00001, 0b00110, 0b00100, 0b00000, 0b00100],
        _ => [0b00000; 7],
    }
}
