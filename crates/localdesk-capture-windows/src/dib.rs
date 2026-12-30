//! Clipboard bitmap conversion and pitch-aware BGRA row copying.

use anyhow::{anyhow, bail, Result};

const MAX_DIB_DIM: u32 = 8192;
const MAX_DIB_PIXELS: usize = 33_554_432;
pub(super) const MAX_CF_DIB_BYTES: usize = MAX_DIB_PIXELS * 4 + 1024;
const BI_RGB_COMP: u32 = 0;
const BI_BITFIELDS_COMP: u32 = 3;

/// Encodes tightly packed `BGRA` pixels as a Windows `CF_DIB` (`BITMAPINFOHEADER` + bottom-up 32bpp).
pub fn bgra_to_cf_dib(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 || width > MAX_DIB_DIM || height > MAX_DIB_DIM {
        bail!("CF_DIB dimensions {width}x{height} out of bounds (1..={MAX_DIB_DIM})");
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("CF_DIB pixel count overflow"))?;
    if pixels > MAX_DIB_PIXELS {
        bail!("CF_DIB pixel count {pixels} exceeds maximum {MAX_DIB_PIXELS}");
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| anyhow!("CF_DIB row bytes overflow"))?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("CF_DIB byte size overflow"))?;
    if bgra.len() != expected {
        bail!(
            "BGRA buffer length {} does not match {}x{}x4 ({expected})",
            bgra.len(),
            width,
            height
        );
    }

    let mut out = Vec::with_capacity(40 + expected);
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (>0 = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&BI_RGB_COMP.to_le_bytes()); // biCompression
    out.extend_from_slice(&(expected as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    for y in (0..height as usize).rev() {
        out.extend_from_slice(&bgra[y * row_bytes..(y + 1) * row_bytes]);
    }
    Ok(out)
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16> {
    let slice: [u8; 2] = bytes
        .get(off..off + 2)
        .ok_or_else(|| anyhow!("truncated CF_DIB header at offset {off}"))?
        .try_into()?;
    Ok(u16::from_le_bytes(slice))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32> {
    let slice: [u8; 4] = bytes
        .get(off..off + 4)
        .ok_or_else(|| anyhow!("truncated CF_DIB header at offset {off}"))?
        .try_into()?;
    Ok(u32::from_le_bytes(slice))
}

fn read_i32_le(bytes: &[u8], off: usize) -> Result<i32> {
    let slice: [u8; 4] = bytes
        .get(off..off + 4)
        .ok_or_else(|| anyhow!("truncated CF_DIB header at offset {off}"))?
        .try_into()?;
    Ok(i32::from_le_bytes(slice))
}

fn extract_masked_channel(val: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let shifted_mask = mask >> shift;
    let bits = shifted_mask.count_ones();
    if bits == 0 || bits > 16 {
        return 0;
    }
    let extracted = (val & mask) >> shift;
    if bits == 8 {
        extracted as u8
    } else {
        ((extracted.saturating_mul(255) + (shifted_mask / 2)) / shifted_mask).min(255) as u8
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DibBitDepth {
    Bpp24 = 24,
    Bpp32 = 32,
}

/// Decodes a Windows `CF_DIB` (`BITMAPINFOHEADER` / V4 / V5, 24bpp or 32bpp, bottom-up or top-down)
/// into tightly packed `(width, height, bgra)`.
pub fn cf_dib_to_bgra(dib: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    if dib.len() < 40 || dib.len() > MAX_CF_DIB_BYTES {
        bail!("CF_DIB length {} out of bounds", dib.len());
    }
    let bi_size = read_u32_le(dib, 0)? as usize;
    if bi_size < 40 || bi_size > dib.len() {
        bail!("invalid CF_DIB header size {bi_size}");
    }
    let raw_w = read_i32_le(dib, 4)?;
    let raw_h = read_i32_le(dib, 8)?;
    if raw_w <= 0 || raw_h == 0 || raw_h == i32::MIN {
        bail!("invalid CF_DIB dimensions {raw_w}x{raw_h}");
    }
    let width = raw_w as u32;
    let top_down = raw_h < 0;
    let height = raw_h.unsigned_abs();
    if width > MAX_DIB_DIM || height > MAX_DIB_DIM {
        bail!("CF_DIB dimensions {width}x{height} exceed {MAX_DIB_DIM}");
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("CF_DIB pixel count overflow"))?;
    if pixels > MAX_DIB_PIXELS {
        bail!("CF_DIB pixel count {pixels} exceeds {MAX_DIB_PIXELS}");
    }

    let planes = read_u16_le(dib, 12)?;
    if planes != 1 {
        bail!("unsupported CF_DIB plane count {planes}");
    }
    let depth = match read_u16_le(dib, 14)? {
        24 => DibBitDepth::Bpp24,
        32 => DibBitDepth::Bpp32,
        bpp => bail!("unsupported CF_DIB bits-per-pixel {bpp}"),
    };
    let compression = read_u32_le(dib, 16)?;
    if compression != BI_RGB_COMP
        && !(compression == BI_BITFIELDS_COMP && depth == DibBitDepth::Bpp32)
    {
        bail!(
            "unsupported CF_DIB compression {compression} for {}bpp",
            depth as u16
        );
    }

    let clr_used = read_u32_le(dib, 32)? as usize;
    let palette_bytes = clr_used
        .checked_mul(4)
        .ok_or_else(|| anyhow!("CF_DIB palette overflow"))?;

    let (pixel_offset, masks) = if compression == BI_BITFIELDS_COMP {
        if bi_size == 40 {
            let mask_end = bi_size
                .checked_add(12)
                .ok_or_else(|| anyhow!("CF_DIB mask offset overflow"))?;
            if mask_end > dib.len() {
                bail!("truncated CF_DIB BI_BITFIELDS masks");
            }
            let r = read_u32_le(dib, 40)?;
            let g = read_u32_le(dib, 44)?;
            let b = read_u32_le(dib, 48)?;
            let off = mask_end
                .checked_add(palette_bytes)
                .ok_or_else(|| anyhow!("CF_DIB pixel offset overflow"))?;
            (off, Some((r, g, b, 0u32)))
        } else if bi_size >= 56 {
            let r = read_u32_le(dib, 40)?;
            let g = read_u32_le(dib, 44)?;
            let b = read_u32_le(dib, 48)?;
            let a = read_u32_le(dib, 52)?;
            let off = bi_size
                .checked_add(palette_bytes)
                .ok_or_else(|| anyhow!("CF_DIB pixel offset overflow"))?;
            (off, Some((r, g, b, a)))
        } else {
            bail!("unsupported CF_DIB header size {bi_size} for BI_BITFIELDS");
        }
    } else {
        let off = bi_size
            .checked_add(palette_bytes)
            .ok_or_else(|| anyhow!("CF_DIB pixel offset overflow"))?;
        (off, None)
    };

    let bytes_per_pixel = (depth as usize) / 8;
    let unpadded_row = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| anyhow!("CF_DIB row bytes overflow"))?;
    let src_stride = (unpadded_row + 3) & !3;
    let needed = pixel_offset
        .checked_add(
            src_stride
                .checked_mul(height as usize)
                .ok_or_else(|| anyhow!("CF_DIB image bytes overflow"))?,
        )
        .ok_or_else(|| anyhow!("CF_DIB total length overflow"))?;
    if dib.len() < needed {
        bail!(
            "truncated CF_DIB pixel buffer: got {}, need {needed}",
            dib.len()
        );
    }

    let w = width as usize;
    let h = height as usize;
    let dst_row_bytes = w * 4;
    let mut out = vec![0u8; h * dst_row_bytes];
    let mut saw_nonzero_alpha = false;

    for dst_y in 0..h {
        let src_y = if top_down { dst_y } else { h - 1 - dst_y };
        let src_row = &dib[pixel_offset + src_y * src_stride..pixel_offset + (src_y + 1) * src_stride];
        let dst_row = &mut out[dst_y * dst_row_bytes..(dst_y + 1) * dst_row_bytes];
        match depth {
            DibBitDepth::Bpp24 => {
                for x in 0..w {
                    let s = x * 3;
                    let d = x * 4;
                    dst_row[d] = src_row[s];
                    dst_row[d + 1] = src_row[s + 1];
                    dst_row[d + 2] = src_row[s + 2];
                    dst_row[d + 3] = 255;
                }
            }
            DibBitDepth::Bpp32 => {
                if let Some((rm, gm, bm, am)) = masks {
                    for x in 0..w {
                        let s = x * 4;
                        let d = x * 4;
                        let px = u32::from_le_bytes([
                            src_row[s],
                            src_row[s + 1],
                            src_row[s + 2],
                            src_row[s + 3],
                        ]);
                        let a = if am != 0 {
                            let av = extract_masked_channel(px, am);
                            if av != 0 {
                                saw_nonzero_alpha = true;
                            }
                            av
                        } else {
                            255
                        };
                        dst_row[d] = extract_masked_channel(px, bm);
                        dst_row[d + 1] = extract_masked_channel(px, gm);
                        dst_row[d + 2] = extract_masked_channel(px, rm);
                        dst_row[d + 3] = a;
                    }
                    if am == 0 {
                        saw_nonzero_alpha = true;
                    }
                } else {
                    dst_row.copy_from_slice(&src_row[..dst_row_bytes]);
                    if !saw_nonzero_alpha {
                        for px in dst_row.as_chunks::<4>().0 {
                            if px[3] != 0 {
                                saw_nonzero_alpha = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    if depth == DibBitDepth::Bpp32 && !saw_nonzero_alpha {
        for px in out.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    Ok((width, height, out))
}

/// # Safety
/// The mapping must expose one readable row per destination row, disjoint from dst.
/// Padding between rows need not be initialized.
#[cfg(any(target_os = "windows", test))]
pub(super) unsafe fn copy_staging_rows(src: *const u8, pitch: usize, row_bytes: usize, dst: &mut [u8]) -> Result<()> {
    if src.is_null() || row_bytes == 0 || pitch < row_bytes || !dst.len().is_multiple_of(row_bytes) {
        bail!("invalid staging texture layout");
    }
    for (y, row) in dst.chunks_exact_mut(row_bytes).enumerate() {
        // SAFETY: only the mapped pixel bytes are read, never the row padding.
        let pixels = unsafe { std::slice::from_raw_parts(src.add(y * pitch), row_bytes) };
        row.copy_from_slice(pixels);
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn pbt_dib_bounds() {
    crate::pbt::check(|c| {
        let w = 1 + c.at(0) as u32 % 16;
        let h = 1 + c.at(1) as u32 % 16;
        let mut raw = vec![c.at(2) as u8; (w * h * 4) as usize];
        raw[0] = 3;
        raw[3] = 255;
        let data = bgra_to_cf_dib(w, h, &raw).unwrap();
        assert_eq!(cf_dib_to_bgra(&data).unwrap(), (w, h, raw));
        assert!(cf_dib_to_bgra(&data[..data.len() - 1]).is_err());
    });
}
