//! DXGI pointer metadata and conversion to an RGBA cursor bitmap.

/// DXGI hardware cursor bitmap encoding format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerShapeKind {
    Monochrome,
    Color,
    MaskedColor,
}

/// Captured cursor bitmap metadata and raw pixel/mask bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerShape {
    pub kind: PointerShapeKind,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub data: Vec<u8>,
}

/// Current remote pointer overlay state (top-left coordinates on the captured monitor).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PointerState {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape: Option<PointerShape>,
}

/// Tightly packed RGBA8888 cursor bitmap produced from a [`PointerShape`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertedCursorBitmap {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub rgba: Vec<u8>,
}

/// Converts a DXGI hardware cursor bitmap into tightly packed RGBA8888 pixels and clamped hotspot
/// for out-of-band client-side rendering.
pub fn pointer_shape_to_rgba(shape: &PointerShape) -> Option<ConvertedCursorBitmap> {
    const MAX_DIM: u32 = 256;
    const MAX_BYTES: usize = (MAX_DIM as usize) * (MAX_DIM as usize) * 4;
    let cursor_w = shape.width;
    let cursor_h = match shape.kind {
        PointerShapeKind::Monochrome => shape.height / 2,
        PointerShapeKind::Color | PointerShapeKind::MaskedColor => shape.height,
    };
    if cursor_w == 0 || cursor_h == 0 || cursor_w > MAX_DIM || cursor_h > MAX_DIM {
        return None;
    }

    let w = cursor_w as usize;
    let h = cursor_h as usize;
    let pitch = shape.pitch as usize;
    if pitch == 0 {
        return None;
    }
    let out_len = w.checked_mul(h)?.checked_mul(4)?;
    if out_len > MAX_BYTES {
        return None;
    }

    let mut rgba = vec![0u8; out_len];
    match shape.kind {
        PointerShapeKind::Color => {
            if shape.data.len() < h.saturating_mul(pitch) || pitch < w * 4 {
                return None;
            }
            for cy in 0..h {
                let src_row = cy * pitch;
                let dst_row = cy * w * 4;
                for cx in 0..w {
                    let sp = src_row + cx * 4;
                    let dp = dst_row + cx * 4;
                    rgba[dp] = shape.data[sp + 2];
                    rgba[dp + 1] = shape.data[sp + 1];
                    rgba[dp + 2] = shape.data[sp];
                    rgba[dp + 3] = shape.data[sp + 3];
                }
            }
        }
        PointerShapeKind::MaskedColor => {
            if shape.data.len() < h.saturating_mul(pitch) || pitch < w * 4 {
                return None;
            }
            for cy in 0..h {
                let src_row = cy * pitch;
                let dst_row = cy * w * 4;
                for cx in 0..w {
                    let sp = src_row + cx * 4;
                    let dp = dst_row + cx * 4;
                    let b = shape.data[sp];
                    let g = shape.data[sp + 1];
                    let r = shape.data[sp + 2];
                    let mask_flag = shape.data[sp + 3];
                    if mask_flag == 0 {
                        rgba[dp] = r;
                        rgba[dp + 1] = g;
                        rgba[dp + 2] = b;
                        rgba[dp + 3] = 255;
                    } else if (r | g | b) == 0 {
                        rgba[dp] = 0;
                        rgba[dp + 1] = 0;
                        rgba[dp + 2] = 0;
                        rgba[dp + 3] = 0;
                    } else {
                        rgba[dp] = r ^ 0xFF;
                        rgba[dp + 1] = g ^ 0xFF;
                        rgba[dp + 2] = b ^ 0xFF;
                        rgba[dp + 3] = 255;
                    }
                }
            }
        }
        PointerShapeKind::Monochrome => {
            let xor_offset = h.saturating_mul(pitch);
            if shape.data.len() < xor_offset.saturating_mul(2) || pitch < w.div_ceil(8) {
                return None;
            }
            let mut xor_pixels = vec![false; w * h];
            for cy in 0..h {
                let and_row = cy * pitch;
                let xor_row = xor_offset + cy * pitch;
                let dst_row = cy * w * 4;
                for cx in 0..w {
                    let byte_idx = cx >> 3;
                    let bit_mask = 0x80u8 >> (cx & 7);
                    let and_bit = (shape.data[and_row + byte_idx] & bit_mask) != 0;
                    let xor_bit = (shape.data[xor_row + byte_idx] & bit_mask) != 0;
                    let dp = dst_row + cx * 4;
                    match (and_bit, xor_bit) {
                        (true, false) => {}
                        (false, false) => {
                            rgba[dp] = 0;
                            rgba[dp + 1] = 0;
                            rgba[dp + 2] = 0;
                            rgba[dp + 3] = 255;
                        }
                        (false, true) => {
                            rgba[dp] = 255;
                            rgba[dp + 1] = 255;
                            rgba[dp + 2] = 255;
                            rgba[dp + 3] = 255;
                        }
                        (true, true) => {
                            rgba[dp] = 0;
                            rgba[dp + 1] = 0;
                            rgba[dp + 2] = 0;
                            rgba[dp + 3] = 255;
                            xor_pixels[cy * w + cx] = true;
                        }
                    }
                }
            }
            // Add a crisp 1px white outline halo around transparent neighbors of XOR pixels
            // (e.g. Windows monochrome I-beam) so it stays visible on dark backgrounds.
            for cy in 0..h {
                for cx in 0..w {
                    let idx = cy * w + cx;
                    let dp = idx * 4;
                    if rgba[dp + 3] != 0 {
                        continue;
                    }
                    let has_xor_neighbor = (cx > 0 && xor_pixels[idx - 1])
                        || (cx + 1 < w && xor_pixels[idx + 1])
                        || (cy > 0 && xor_pixels[idx - w])
                        || (cy + 1 < h && xor_pixels[idx + w]);
                    if has_xor_neighbor {
                        rgba[dp] = 255;
                        rgba[dp + 1] = 255;
                        rgba[dp + 2] = 255;
                        rgba[dp + 3] = 220;
                    }
                }
            }
        }
    }

    let hotspot_x = shape.hotspot_x.clamp(0, cursor_w.saturating_sub(1) as i32);
    let hotspot_y = shape.hotspot_y.clamp(0, cursor_h.saturating_sub(1) as i32);
    Some(ConvertedCursorBitmap {
        width: cursor_w,
        height: cursor_h,
        hotspot_x,
        hotspot_y,
        rgba,
    })
}

#[cfg(test)]
#[test]
fn pbt_cursor_bitmap() {
    crate::pbt::check(|c| {
        let width = 1 + c.at(0) as u32 % 256;
        let mut shape = PointerShape {
            kind: PointerShapeKind::Color,
            width,
            height: 1,
            pitch: width * 4,
            hotspot_x: c.at(1) as i32,
            hotspot_y: c.at(2) as i32,
            data: (c.at(3) as u32).to_le_bytes().repeat(width as usize),
        };
        let cursor = pointer_shape_to_rgba(&shape).unwrap();
        assert_eq!(cursor.hotspot_x, shape.hotspot_x.clamp(0, width as i32 - 1));
        assert_eq!(cursor.hotspot_y, 0);
        shape.data.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.swap(0, 2));
        assert_eq!(cursor.rgba, shape.data);
        shape.data.pop();
        assert!(pointer_shape_to_rgba(&shape).is_none());
    });
}
