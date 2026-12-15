use std::time::Instant;

use anyhow::{bail, Result};
use localdesk_proto::VideoCodec;

use super::ffmpeg_codecs::{DecodedBenchStats, EncodedBenchFrame, LosslessBenchCodec};

const TILE_DIM: usize = 32;
const MAGIC: [u8; 4] = *b"LDRT";

const TILE_SOLID: u8 = 0;
const TILE_QOI: u8 = 1;
const TILE_RAW: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollMoveRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub dy: i16,
}

/// Pure-Rust BGRA bit-exact (`MAE=0`) dirty-tile (`32x32`) + vertical `MoveRect` scroll
/// + QOI-tile lossless codec. Zero external dependencies.
pub struct RustDirtyTileCodec {
    width: u32,
    height: u32,
    tiles_x: usize,
    tiles_y: usize,
    enc_prev: Vec<u8>,
    dec_recon: Vec<u8>,
    has_prev_enc: bool,
    has_prev_dec: bool,
    prev_row_hashes: Vec<u64>,
    curr_row_hashes: Vec<u64>,
    dirty_tile_ids: Vec<usize>,
    last_scroll_detected: Option<ScrollMoveRect>,
}

impl RustDirtyTileCodec {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            bail!("dimensions must be non-zero");
        }
        let w = width as usize;
        let h = height as usize;
        let byte_len = w * h * 4;
        let tiles_x = w.div_ceil(TILE_DIM);
        let tiles_y = h.div_ceil(TILE_DIM);
        Ok(Self {
            width,
            height,
            tiles_x,
            tiles_y,
            enc_prev: vec![0u8; byte_len],
            dec_recon: vec![0u8; byte_len],
            has_prev_enc: false,
            has_prev_dec: false,
            prev_row_hashes: vec![0u64; h],
            curr_row_hashes: vec![0u64; h],
            dirty_tile_ids: Vec::with_capacity(tiles_x * tiles_y),
            last_scroll_detected: None,
        })
    }

    pub fn last_scroll_detected(&self) -> Option<ScrollMoveRect> {
        self.last_scroll_detected
    }

    fn detect_scroll(&mut self, curr: &[u8]) -> Option<ScrollMoveRect> {
        let w = self.width as usize;
        let h = self.height as usize;
        if !self.has_prev_enc || h < 128 || w < 128 {
            return None;
        }

        // Hash a central-right strip `[w*3/8 .. w*5/8]` for every row.
        let strip_x0 = (w * 3) / 8;
        let strip_x1 = ((w * 5) / 8).max(strip_x0 + 16).min(w);
        let strip_off = strip_x0 * 4;
        let strip_bytes = (strip_x1 - strip_x0) * 4;
        let row_stride = w * 4;

        let mut static_rows = 0usize;
        for y in 0..h {
            let row = &curr[y * row_stride + strip_off..y * row_stride + strip_off + strip_bytes];
            let hash = fast_hash64(row);
            self.curr_row_hashes[y] = hash;
            if hash == self.prev_row_hashes[y] {
                static_rows += 1;
            }
        }

        // Fast-path skip when screen is mostly static (e.g. TinyDirty).
        if static_rows * 100 >= h * 80 {
            return None;
        }

        // Search candidate vertical shifts `dy in -64..=64` (step 1).
        // `curr[y]` came from `prev[y - dy]`.
        let y_probe_start = h / 8;
        let y_probe_end = (h * 7) / 8;
        let mut best_dy: i32 = 0;
        let mut best_matches: usize = 0;

        for dy in -64i32..=64i32 {
            if dy == 0 {
                continue;
            }
            let mut matches = 0usize;
            // Probe every 2nd row for quick candidate scoring.
            let mut y = y_probe_start;
            while y < y_probe_end {
                let py = y as i32 - dy;
                if py >= 0 && (py as usize) < h && self.curr_row_hashes[y] == self.prev_row_hashes[py as usize] {
                    matches += 1;
                }
                y += 2;
            }
            if matches > best_matches {
                best_matches = matches;
                best_dy = dy;
            }
        }

        let probe_total = (y_probe_end - y_probe_start).div_ceil(2);
        if best_dy == 0 || best_matches * 4 < probe_total || best_matches <= static_rows / 4 {
            return None;
        }

        // Refine exact vertical interval [best_y0 .. best_y1) across all rows.
        let mut run_start = 0usize;
        let mut run_len = 0usize;
        let mut best_y0 = 0usize;
        let mut best_y_len = 0usize;
        let mut gap = 0usize;
        for y in 0..h {
            let py = y as i32 - best_dy;
            let matched = py >= 0
                && (py as usize) < h
                && self.curr_row_hashes[y] == self.prev_row_hashes[py as usize];
            if matched {
                if run_len == 0 {
                    run_start = y;
                }
                run_len = y - run_start + 1;
                gap = 0;
                if run_len > best_y_len {
                    best_y0 = run_start;
                    best_y_len = run_len;
                }
            } else if run_len > 0 {
                gap += 1;
                if gap > 16 {
                    run_len = 0;
                }
            }
        }

        if best_y_len < 64 {
            return None;
        }

        // Refine horizontal bounds across 5 sample rows inside [best_y0 .. best_y0 + best_y_len).
        let mut x0 = strip_x0;
        let mut x1 = strip_x1;
        let sample_rows = [
            best_y0 + best_y_len / 6,
            best_y0 + best_y_len / 3,
            best_y0 + best_y_len / 2,
            best_y0 + (best_y_len * 2) / 3,
            best_y0 + (best_y_len * 5) / 6,
        ];
        // Expand left and right while majority of sample rows match `prev[y - dy, x]`.
        while x0 > 0 {
            let nx = x0 - 1;
            let mut eq = 0usize;
            for &sy in &sample_rows {
                let py = (sy as i32 - best_dy) as usize;
                let co = (sy * w + nx) * 4;
                let po = (py * w + nx) * 4;
                if curr[co..co + 3] == self.enc_prev[po..po + 3] {
                    eq += 1;
                }
            }
            if eq >= 3 {
                x0 = nx;
            } else {
                break;
            }
        }
        while x1 < w {
            let mut eq = 0usize;
            for &sy in &sample_rows {
                let py = (sy as i32 - best_dy) as usize;
                let co = (sy * w + x1) * 4;
                let po = (py * w + x1) * 4;
                if curr[co..co + 3] == self.enc_prev[po..po + 3] {
                    eq += 1;
                }
            }
            if eq >= 3 {
                x1 += 1;
            } else {
                break;
            }
        }

        // Clamp y0..y1 so source `y - dy` is strictly inside [0..h)
        let mut y0 = best_y0;
        let mut y1 = best_y0 + best_y_len;
        if best_dy > 0 {
            y0 = y0.max(best_dy as usize);
        } else {
            y1 = y1.min(h.saturating_sub((-best_dy) as usize));
        }
        if y1 <= y0 + 32 || x1 <= x0 + 32 {
            return None;
        }

        Some(ScrollMoveRect {
            x: x0 as u16,
            y: y0 as u16,
            w: (x1 - x0) as u16,
            h: (y1 - y0) as u16,
            dy: best_dy as i16,
        })
    }
}

impl LosslessBenchCodec for RustDirtyTileCodec {
    fn name(&self) -> &'static str {
        "rust_dirty_tile_scroll"
    }

    fn fidelity_class(&self) -> &'static str {
        "rgb_bit_exact"
    }

    fn codec_kind(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn encode_frame(&mut self, bgra: &[u8], frame_idx: usize) -> Result<EncodedBenchFrame> {
        let w = self.width as usize;
        let h = self.height as usize;
        if bgra.len() < w * h * 4 {
            bail!("input BGRA buffer too small");
        }
        let t0 = Instant::now();

        let is_keyframe = !self.has_prev_enc || frame_idx == 0;
        let scroll = if is_keyframe {
            // Initialize curr_row_hashes for next frame
            let strip_x0 = (w * 3) / 8;
            let strip_x1 = ((w * 5) / 8).max(strip_x0 + 16).min(w);
            let strip_off = strip_x0 * 4;
            let strip_bytes = (strip_x1 - strip_x0) * 4;
            for y in 0..h {
                let row = &bgra[y * w * 4 + strip_off..y * w * 4 + strip_off + strip_bytes];
                self.curr_row_hashes[y] = fast_hash64(row);
            }
            None
        } else {
            let s = self.detect_scroll(bgra);
            if let Some(mv) = s {
                apply_scroll_move_rect(&mut self.enc_prev, w, h, mv);
            }
            s
        };
        self.last_scroll_detected = scroll;

        // Collect dirty tile IDs
        self.dirty_tile_ids.clear();
        if is_keyframe {
            self.dirty_tile_ids.extend(0..(self.tiles_x * self.tiles_y));
        } else {
            let prev = &self.enc_prev;
            let tiles_x = self.tiles_x;
            let tiles_y = self.tiles_y;
            for ty in 0..tiles_y {
                let y0 = ty * TILE_DIM;
                let y1 = (y0 + TILE_DIM).min(h);
                for tx in 0..tiles_x {
                    let x0 = tx * TILE_DIM;
                    let x1 = (x0 + TILE_DIM).min(w);
                    let row_bytes = (x1 - x0) * 4;
                    let mut dirty = false;
                    for y in y0..y1 {
                        let off = (y * w + x0) * 4;
                        if bgra[off..off + row_bytes] != prev[off..off + row_bytes] {
                            dirty = true;
                            break;
                        }
                    }
                    if dirty {
                        self.dirty_tile_ids.push(ty * tiles_x + tx);
                    }
                }
            }
        }

        // Encode dirty tiles (multi-threaded when >= 32 dirty tiles)
        let encoded_tiles: Vec<Vec<u8>> = if self.dirty_tile_ids.len() >= 32 {
            let threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8);
            let chunk_len = self.dirty_tile_ids.len().div_ceil(threads);
            let tiles_x = self.tiles_x;
            std::thread::scope(|s| {
                let mut handles = Vec::new();
                for chunk in self.dirty_tile_ids.chunks(chunk_len) {
                    handles.push(s.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        for &tid in chunk {
                            out.push(encode_single_tile(bgra, w, h, tiles_x, tid));
                        }
                        out
                    }));
                }
                let mut merged = Vec::with_capacity(self.dirty_tile_ids.len());
                for hnd in handles {
                    merged.extend(hnd.join().expect("tile encode thread"));
                }
                merged
            })
        } else {
            self.dirty_tile_ids
                .iter()
                .map(|&tid| encode_single_tile(bgra, w, h, self.tiles_x, tid))
                .collect()
        };

        // Serialize wire frame:
        // [MAGIC: 4][flags: 1 (bit0=keyframe, bit1=has_scroll)][w: u16][h: u16][dirty_count: u32]
        // [optional ScrollMoveRect: x(u16),y(u16),w(u16),h(u16),dy(i16)]
        // For each dirty tile: [tile_id: u32][mode: u8][payload_len: u16][payload...]
        let total_payload: usize = encoded_tiles.iter().map(|t| 7 + t.len()).sum();
        let mut packet = Vec::with_capacity(24 + total_payload);
        packet.extend_from_slice(&MAGIC);
        let flags: u8 = (u8::from(is_keyframe)) | (u8::from(scroll.is_some()) << 1);
        packet.push(flags);
        packet.extend_from_slice(&(self.width as u16).to_le_bytes());
        packet.extend_from_slice(&(self.height as u16).to_le_bytes());
        packet.extend_from_slice(&(self.dirty_tile_ids.len() as u32).to_le_bytes());
        if let Some(mv) = scroll {
            packet.extend_from_slice(&mv.x.to_le_bytes());
            packet.extend_from_slice(&mv.y.to_le_bytes());
            packet.extend_from_slice(&mv.w.to_le_bytes());
            packet.extend_from_slice(&mv.h.to_le_bytes());
            packet.extend_from_slice(&mv.dy.to_le_bytes());
        }
        for (&tid, tile_bytes) in self.dirty_tile_ids.iter().zip(encoded_tiles.iter()) {
            packet.extend_from_slice(&(tid as u32).to_le_bytes());
            packet.extend_from_slice(tile_bytes);
        }

        // Update encoder reference frame
        self.enc_prev.copy_from_slice(&bgra[..w * h * 4]);
        self.prev_row_hashes.copy_from_slice(&self.curr_row_hashes);
        self.has_prev_enc = true;

        let encode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(EncodedBenchFrame {
            payload: packet,
            encode_us,
            gpu_only_encode_us: None,
            is_keyframe,
        })
    }

    fn decode_frame(&mut self, payload: &[u8], out_bgra: &mut [u8]) -> Result<DecodedBenchStats> {
        let w = self.width as usize;
        let h = self.height as usize;
        let t0 = Instant::now();

        if payload.len() < 13 || payload[0..4] != MAGIC {
            bail!("invalid rust_dirty_tile_scroll header");
        }
        let flags = payload[4];
        let _is_keyframe = (flags & 1) != 0;
        let has_scroll = (flags & 2) != 0;
        let pkt_w = u16::from_le_bytes([payload[5], payload[6]]) as usize;
        let pkt_h = u16::from_le_bytes([payload[7], payload[8]]) as usize;
        if pkt_w != w || pkt_h != h {
            bail!("packet dimensions {pkt_w}x{pkt_h} mismatch decoder {w}x{h}");
        }
        let dirty_count = u32::from_le_bytes([payload[9], payload[10], payload[11], payload[12]]) as usize;
        let mut cursor = 13usize;

        if has_scroll {
            if payload.len() < cursor + 10 {
                bail!("truncated ScrollMoveRect in rust_dirty_tile_scroll");
            }
            let mv = ScrollMoveRect {
                x: u16::from_le_bytes([payload[cursor], payload[cursor + 1]]),
                y: u16::from_le_bytes([payload[cursor + 2], payload[cursor + 3]]),
                w: u16::from_le_bytes([payload[cursor + 4], payload[cursor + 5]]),
                h: u16::from_le_bytes([payload[cursor + 6], payload[cursor + 7]]),
                dy: i16::from_le_bytes([payload[cursor + 8], payload[cursor + 9]]),
            };
            cursor += 10;
            if self.has_prev_dec {
                apply_scroll_move_rect(&mut self.dec_recon, w, h, mv);
            }
        }

        // Parse tile slice descriptors: (tile_id, mode, tile_data_slice)
        let mut tiles: Vec<(usize, u8, &[u8])> = Vec::with_capacity(dirty_count);
        for _ in 0..dirty_count {
            if payload.len() < cursor + 7 {
                bail!("truncated tile header in rust_dirty_tile_scroll");
            }
            let tid = u32::from_le_bytes([
                payload[cursor],
                payload[cursor + 1],
                payload[cursor + 2],
                payload[cursor + 3],
            ]) as usize;
            let mode = payload[cursor + 4];
            let tlen = u16::from_le_bytes([payload[cursor + 5], payload[cursor + 6]]) as usize;
            cursor += 7;
            if payload.len() < cursor + tlen {
                bail!("truncated tile payload in rust_dirty_tile_scroll");
            }
            tiles.push((tid, mode, &payload[cursor..cursor + tlen]));
            cursor += tlen;
        }

        let tiles_x = self.tiles_x;
        let tiles_y = self.tiles_y;
        if tiles.len() >= 32 {
            // Group by tile-row (`ty`) so each horizontal band of `dec_recon` is uniquely owned.
            let mut by_row: Vec<Vec<(usize, u8, &[u8])>> = vec![Vec::new(); tiles_y];
            for (tid, mode, data) in tiles {
                let ty = tid / tiles_x;
                if ty >= tiles_y {
                    bail!("tile_id {tid} out of bounds");
                }
                by_row[ty].push((tid, mode, data));
            }
            let band_bytes = TILE_DIM * w * 4;
            let threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .clamp(1, 8);
            let tile_rows_per_chunk = tiles_y.div_ceil(threads);
            let byte_chunk = tile_rows_per_chunk * band_bytes;
            std::thread::scope(|s| -> Result<()> {
                let mut handles = Vec::new();
                for (chunk_idx, (recon_band, row_group)) in self
                    .dec_recon
                    .chunks_mut(byte_chunk)
                    .zip(by_row.chunks(tile_rows_per_chunk))
                    .enumerate()
                {
                    let start_ty = chunk_idx * tile_rows_per_chunk;
                    let base_y = start_ty * TILE_DIM;
                    let band_h = recon_band.len() / (w * 4);
                    handles.push(s.spawn(move || -> Result<()> {
                        for row_tiles in row_group {
                            for &(tid, mode, data) in row_tiles {
                                let tx = tid % tiles_x;
                                let ty = tid / tiles_x;
                                let x0 = tx * TILE_DIM;
                                let y0_local = ty * TILE_DIM - base_y;
                                let tw = TILE_DIM.min(w - x0);
                                let th = TILE_DIM.min(band_h - y0_local);
                                decode_single_tile_into_band(
                                    recon_band,
                                    w,
                                    x0,
                                    y0_local,
                                    tw,
                                    th,
                                    mode,
                                    data,
                                )?;
                            }
                        }
                        Ok(())
                    }));
                }
                for hnd in handles {
                    hnd.join().expect("tile decode thread")?;
                }
                Ok(())
            })?;
        } else {
            for (tid, mode, data) in tiles {
                let tx = tid % tiles_x;
                let ty = tid / tiles_x;
                if ty >= tiles_y {
                    bail!("tile_id {tid} out of bounds");
                }
                let x0 = tx * TILE_DIM;
                let y0 = ty * TILE_DIM;
                let tw = TILE_DIM.min(w - x0);
                let th = TILE_DIM.min(h - y0);
                decode_single_tile_into_band(
                    &mut self.dec_recon,
                    w,
                    x0,
                    y0,
                    tw,
                    th,
                    mode,
                    data,
                )?;
            }
        }

        self.has_prev_dec = true;
        out_bgra[..w * h * 4].copy_from_slice(&self.dec_recon);

        let decode_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        Ok(DecodedBenchStats {
            decode_us,
            gpu_only_decode_us: None,
            backend: "rust-cpu-tile".to_string(),
            decoded_pix_fmt: "bgra32".to_string(),
        })
    }
}

#[inline]
fn fast_hash64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for chunk in bytes.chunks_exact(8) {
        let v = u64::from_le_bytes(chunk.try_into().unwrap());
        h ^= v;
        h = h.wrapping_mul(0x100000001b3);
    }
    for &b in bytes.chunks_exact(8).remainder() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn apply_scroll_move_rect(buf: &mut [u8], w: usize, h: usize, mv: ScrollMoveRect) {
    let x0 = (mv.x as usize).min(w);
    let y0 = (mv.y as usize).min(h);
    let mw = (mv.w as usize).min(w - x0);
    let mh = (mv.h as usize).min(h - y0);
    let dy = mv.dy as isize;
    if mw == 0 || mh == 0 || dy == 0 {
        return;
    }
    let row_bytes = mw * 4;
    let stride = w * 4;
    if dy < 0 {
        // dst row `y` reads from `y - dy = y + |dy|` (higher row index) -> iterate forward.
        let shift = (-dy) as usize;
        for i in 0..mh {
            let dst_y = y0 + i;
            let src_y = dst_y + shift;
            if src_y >= h {
                break;
            }
            let src_off = src_y * stride + x0 * 4;
            let dst_off = dst_y * stride + x0 * 4;
            buf.copy_within(src_off..src_off + row_bytes, dst_off);
        }
    } else {
        // dst row `y` reads from `y - dy` (lower row index) -> iterate backward.
        let shift = dy as usize;
        for i in (0..mh).rev() {
            let dst_y = y0 + i;
            if dst_y < shift {
                continue;
            }
            let src_y = dst_y - shift;
            let src_off = src_y * stride + x0 * 4;
            let dst_off = dst_y * stride + x0 * 4;
            buf.copy_within(src_off..src_off + row_bytes, dst_off);
        }
    }
}

/// Returns `[mode: u8, len_le: u16, payload...]`.
fn encode_single_tile(bgra: &[u8], w: usize, h: usize, tiles_x: usize, tid: usize) -> Vec<u8> {
    let tx = tid % tiles_x;
    let ty = tid / tiles_x;
    let x0 = tx * TILE_DIM;
    let y0 = ty * TILE_DIM;
    let tw = TILE_DIM.min(w - x0);
    let th = TILE_DIM.min(h - y0);
    let first_off = (y0 * w + x0) * 4;
    let (fb, fg, fr) = (bgra[first_off], bgra[first_off + 1], bgra[first_off + 2]);

    // Check solid tile fast
    let mut is_solid = true;
    for y in y0..(y0 + th) {
        let row_off = (y * w + x0) * 4;
        for x in 0..tw {
            let off = row_off + x * 4;
            if bgra[off] != fb || bgra[off + 1] != fg || bgra[off + 2] != fr {
                is_solid = false;
                break;
            }
        }
        if !is_solid {
            break;
        }
    }
    if is_solid {
        return vec![TILE_SOLID, 3, 0, fb, fg, fr];
    }

    let raw_len = tw * th * 3;
    let mut qoi_buf = Vec::with_capacity(3 + raw_len);
    qoi_buf.extend_from_slice(&[TILE_QOI, 0, 0]);

    let mut index = [(0u8, 0u8, 0u8); 64];
    let mut prev = (0u8, 0u8, 0u8);
    let mut run: u8 = 0;

    for y in y0..(y0 + th) {
        let row_off = (y * w + x0) * 4;
        for x in 0..tw {
            let off = row_off + x * 4;
            let px = (bgra[off], bgra[off + 1], bgra[off + 2]); // (B, G, R)
            if px == prev {
                run += 1;
                if run == 62 {
                    qoi_buf.push(0xC0 | (run - 1));
                    run = 0;
                }
            } else {
                if run > 0 {
                    qoi_buf.push(0xC0 | (run - 1));
                    run = 0;
                }
                let hash = ((px.2 as usize) * 3 + (px.1 as usize) * 5 + (px.0 as usize) * 7 + 255 * 11) & 63;
                if index[hash] == px {
                    qoi_buf.push(hash as u8);
                } else {
                    index[hash] = px;
                    let db = (px.0 as i16) - (prev.0 as i16);
                    let dg = (px.1 as i16) - (prev.1 as i16);
                    let dr = (px.2 as i16) - (prev.2 as i16);
                    if (-2..=1).contains(&dr) && (-2..=1).contains(&dg) && (-2..=1).contains(&db) {
                        qoi_buf.push(
                            0x40 | (((dr + 2) as u8) << 4)
                                | (((dg + 2) as u8) << 2)
                                | ((db + 2) as u8),
                        );
                    } else {
                        let dr_dg = dr - dg;
                        let db_dg = db - dg;
                        if (-32..=31).contains(&dg)
                            && (-8..=7).contains(&dr_dg)
                            && (-8..=7).contains(&db_dg)
                        {
                            qoi_buf.push(0x80 | ((dg + 32) as u8));
                            qoi_buf.push((((dr_dg + 8) as u8) << 4) | ((db_dg + 8) as u8));
                        } else {
                            qoi_buf.push(0xFE);
                            qoi_buf.push(px.0);
                            qoi_buf.push(px.1);
                            qoi_buf.push(px.2);
                        }
                    }
                }
                prev = px;
            }
            if qoi_buf.len() >= 3 + raw_len {
                break;
            }
        }
        if qoi_buf.len() >= 3 + raw_len {
            break;
        }
    }
    if run > 0 {
        qoi_buf.push(0xC0 | (run - 1));
    }

    let qoi_payload_len = qoi_buf.len() - 3;
    if qoi_payload_len < raw_len {
        let len_le = (qoi_payload_len as u16).to_le_bytes();
        qoi_buf[1] = len_le[0];
        qoi_buf[2] = len_le[1];
        return qoi_buf;
    }

    let mut raw_buf = Vec::with_capacity(3 + raw_len);
    raw_buf.push(TILE_RAW);
    raw_buf.extend_from_slice(&(raw_len as u16).to_le_bytes());
    for y in y0..(y0 + th) {
        let row_off = (y * w + x0) * 4;
        for x in 0..tw {
            let off = row_off + x * 4;
            raw_buf.push(bgra[off]);
            raw_buf.push(bgra[off + 1]);
            raw_buf.push(bgra[off + 2]);
        }
    }
    raw_buf
}

fn decode_single_tile_into_band(
    band: &mut [u8],
    w: usize,
    x0: usize,
    y0: usize,
    tw: usize,
    th: usize,
    mode: u8,
    data: &[u8],
) -> Result<()> {
    match mode {
        TILE_SOLID => {
            if data.len() != 3 {
                bail!("invalid TILE_SOLID payload len {}", data.len());
            }
            let px = [data[0], data[1], data[2], 255];
            for y in y0..(y0 + th) {
                let row_off = (y * w + x0) * 4;
                for x in 0..tw {
                    band[row_off + x * 4..row_off + x * 4 + 4].copy_from_slice(&px);
                }
            }
        }
        TILE_RAW => {
            let expected = tw * th * 3;
            if data.len() != expected {
                bail!("invalid TILE_RAW len {} != {expected}", data.len());
            }
            let mut si = 0usize;
            for y in y0..(y0 + th) {
                let row_off = (y * w + x0) * 4;
                for x in 0..tw {
                    let off = row_off + x * 4;
                    band[off] = data[si];
                    band[off + 1] = data[si + 1];
                    band[off + 2] = data[si + 2];
                    band[off + 3] = 255;
                    si += 3;
                }
            }
        }
        TILE_QOI => {
            let mut index = [(0u8, 0u8, 0u8); 64];
            let mut prev = (0u8, 0u8, 0u8);
            let mut run = 0usize;
            let mut si = 0usize;
            for y in y0..(y0 + th) {
                let row_off = (y * w + x0) * 4;
                for x in 0..tw {
                    if run > 0 {
                        run -= 1;
                    } else {
                        if si >= data.len() {
                            bail!("truncated TILE_QOI stream");
                        }
                        let b1 = data[si];
                        si += 1;
                        if b1 == 0xFE {
                            if si + 3 > data.len() {
                                bail!("truncated TILE_QOI RGB literal");
                            }
                            prev = (data[si], data[si + 1], data[si + 2]);
                            si += 3;
                        } else {
                            match b1 & 0xC0 {
                                0x00 => {
                                    prev = index[(b1 & 63) as usize];
                                }
                                0x40 => {
                                    let dr = ((b1 >> 4) & 3) as i16 - 2;
                                    let dg = ((b1 >> 2) & 3) as i16 - 2;
                                    let db = (b1 & 3) as i16 - 2;
                                    prev = (
                                        (prev.0 as i16 + db) as u8,
                                        (prev.1 as i16 + dg) as u8,
                                        (prev.2 as i16 + dr) as u8,
                                    );
                                }
                                0x80 => {
                                    if si >= data.len() {
                                        bail!("truncated TILE_QOI luma op");
                                    }
                                    let b2 = data[si];
                                    si += 1;
                                    let dg = (b1 & 63) as i16 - 32;
                                    let dr_dg = ((b2 >> 4) & 15) as i16 - 8;
                                    let db_dg = (b2 & 15) as i16 - 8;
                                    prev = (
                                        (prev.0 as i16 + dg + db_dg) as u8,
                                        (prev.1 as i16 + dg) as u8,
                                        (prev.2 as i16 + dg + dr_dg) as u8,
                                    );
                                }
                                0xC0 => {
                                    run = (b1 & 63) as usize;
                                }
                                _ => unreachable!(),
                            }
                        }
                        let hash = ((prev.2 as usize) * 3
                            + (prev.1 as usize) * 5
                            + (prev.0 as usize) * 7
                            + 255 * 11)
                            & 63;
                        index[hash] = prev;
                    }
                    let off = row_off + x * 4;
                    band[off] = prev.0;
                    band[off + 1] = prev.1;
                    band[off + 2] = prev.2;
                    band[off + 3] = 255;
                }
            }
        }
        other => bail!("unknown rust tile mode {other}"),
    }
    Ok(())
}
