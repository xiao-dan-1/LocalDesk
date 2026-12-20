//! Windows desktop capture (DXGI Desktop Duplication) and input injection (`SendInput`).

use anyhow::{anyhow, bail, Result};
use localdesk_core::{input_pixel, InputBlockStatus};

/// Windows Mandatory Integrity Control (MIC) integrity level RID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WindowsIntegrityLevel(pub u32);

impl WindowsIntegrityLevel {
    pub const UNTRUSTED: Self = Self(0x0000);
    pub const LOW: Self = Self(0x1000);
    pub const MEDIUM: Self = Self(0x2000);
    pub const MEDIUM_PLUS: Self = Self(0x2100);
    pub const HIGH: Self = Self(0x3000);
    pub const SYSTEM: Self = Self(0x4000);
    pub const PROTECTED: Self = Self(0x5000);

    pub fn is_elevated_or_higher(self) -> bool {
        self.0 >= Self::HIGH.0
    }

    pub fn short_label(self) -> &'static str {
        if self.0 >= Self::PROTECTED.0 {
            "Protected"
        } else if self.0 >= Self::SYSTEM.0 {
            "System"
        } else if self.0 >= Self::HIGH.0 {
            "High"
        } else if self.0 >= Self::MEDIUM_PLUS.0 {
            "Medium+"
        } else if self.0 >= Self::MEDIUM.0 {
            "Medium"
        } else if self.0 >= Self::LOW.0 {
            "Low"
        } else {
            "Untrusted"
        }
    }
}

impl std::fmt::Display for WindowsIntegrityLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (0x{:04X})", self.short_label(), self.0)
    }
}

/// Privilege inspection result for a target window's owning process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetProcessPrivilege {
    Known(WindowsIntegrityLevel),
    AccessDenied,
    Unavailable,
}

/// Active Windows input desktop probe result (`Default` vs Secure Desktop).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputDesktopProbe {
    DefaultDesktop,
    NonDefaultDesktop(String),
    AccessDenied,
    Failed(u32),
}

/// Observed process name and privilege level for a window (foreground or under cursor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPrivilegeObservation {
    pub process_name: Option<String>,
    pub privilege: TargetProcessPrivilege,
}

/// Windows Host privilege and input desktop readiness summary for `localdesk doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsDoctorReport {
    pub integrity_level: Option<WindowsIntegrityLevel>,
    pub input_desktop: InputDesktopProbe,
}

/// Sanitizes an arbitrary label to printable ASCII (`0x20..=0x7E`) for OSD/log safety.
pub fn sanitize_ascii_label(raw: &str, max_len: usize) -> String {
    if max_len == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut last_was_q = false;
    for ch in raw.trim().chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii() && !ch.is_ascii_control() {
            out.push(ch);
            last_was_q = false;
        } else if !last_was_q {
            out.push('?');
            last_was_q = true;
        }
    }
    out.trim().to_string()
}

/// Pure classifier determining whether Windows UIPI or a Secure Desktop is blocking `SendInput`.
pub fn evaluate_windows_input_block(
    self_il: Option<WindowsIntegrityLevel>,
    desktop: &InputDesktopProbe,
    foreground: Option<&WindowPrivilegeObservation>,
    under_cursor: Option<&WindowPrivilegeObservation>,
    recent_send_input_zero_err: Option<u32>,
) -> InputBlockStatus {
    match desktop {
        InputDesktopProbe::AccessDenied => {
            return InputBlockStatus {
                blocked: true,
                reason: "Secure Desktop (UAC/Winlogon) blocks input".to_string(),
            };
        }
        InputDesktopProbe::NonDefaultDesktop(name) => {
            let clean = sanitize_ascii_label(name, 20);
            let reason = if clean.is_empty() {
                "Secure Desktop (UAC/Winlogon) blocks input".to_string()
            } else {
                format!("Secure Desktop ({clean}) blocks input")
            };
            return InputBlockStatus {
                blocked: true,
                reason,
            };
        }
        InputDesktopProbe::DefaultDesktop | InputDesktopProbe::Failed(_) => {}
    }

    if let Some(host_il) = self_il {
        for obs in [foreground, under_cursor].into_iter().flatten() {
            let proc_label = obs
                .process_name
                .as_deref()
                .map(|s| sanitize_ascii_label(s, 20))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "elevated app".to_string());
            match obs.privilege {
                TargetProcessPrivilege::Known(target_il) if target_il.0 > host_il.0 => {
                    return InputBlockStatus {
                        blocked: true,
                        reason: format!(
                            "UIPI: {proc_label} ({} IL) > Host ({} IL)",
                            target_il.short_label(),
                            host_il.short_label()
                        ),
                    };
                }
                TargetProcessPrivilege::AccessDenied
                    if host_il.0 < WindowsIntegrityLevel::SYSTEM.0 =>
                {
                    return InputBlockStatus {
                        blocked: true,
                        reason: format!(
                            "UIPI: {proc_label} (higher IL) > Host ({} IL)",
                            host_il.short_label()
                        ),
                    };
                }
                TargetProcessPrivilege::Known(_)
                | TargetProcessPrivilege::AccessDenied
                | TargetProcessPrivilege::Unavailable => {}
            }
        }
    }

    if let Some(err) = recent_send_input_zero_err {
        return InputBlockStatus {
            blocked: true,
            reason: format!("SendInput blocked by Windows (err={err})"),
        };
    }

    InputBlockStatus::default()
}

const MAX_DIB_DIM: u32 = 8192;
const MAX_DIB_PIXELS: usize = 33_554_432;
const MAX_CF_DIB_BYTES: usize = MAX_DIB_PIXELS * 4 + 1024;
const BI_RGB_COMP: u32 = 0;
const BI_BITFIELDS_COMP: u32 = 3;

#[cfg(any(target_os = "windows", test))]
fn parse_d3d11_zerocopy_env(val: Option<&str>) -> bool {
    let Some(raw) = val else {
        return true;
    };
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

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
    let bpp = read_u16_le(dib, 14)?;
    if bpp != 24 && bpp != 32 {
        bail!("unsupported CF_DIB bits-per-pixel {bpp}");
    }
    let compression = read_u32_le(dib, 16)?;
    if compression != BI_RGB_COMP && !(compression == BI_BITFIELDS_COMP && bpp == 32) {
        bail!("unsupported CF_DIB compression {compression} for {bpp}bpp");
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

    let bytes_per_pixel = (bpp as usize) / 8;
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
        match bpp {
            24 => {
                for x in 0..w {
                    let s = x * 3;
                    let d = x * 4;
                    dst_row[d] = src_row[s];
                    dst_row[d + 1] = src_row[s + 1];
                    dst_row[d + 2] = src_row[s + 2];
                    dst_row[d + 3] = 255;
                }
            }
            32 => {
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
                        for px in dst_row.chunks_exact(4) {
                            if px[3] != 0 {
                                saw_nonzero_alpha = true;
                                break;
                            }
                        }
                    }
                }
            }
            _ => unreachable!(),
        }
    }

    if bpp == 32 && !saw_nonzero_alpha {
        for px in out.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    Ok((width, height, out))
}

/// Virtual-screen rectangle (`left`, `top`, `width`, `height`) of the captured monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// Metadata describing an attached DXGI desktop output monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub adapter_name: String,
    pub bounds: MonitorBounds,
    pub is_primary: bool,
}

fn format_available_monitors(monitors: &[MonitorInfo]) -> String {
    monitors
        .iter()
        .map(|m| {
            format!(
                "[{}] {} ({}x{}@{},{}{})",
                m.index,
                m.name,
                m.bounds.width,
                m.bounds.height,
                m.bounds.left,
                m.bounds.top,
                if m.is_primary { ",primary" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Selects a monitor index from `monitors` given an optional `--monitor` selector
/// (`None`, `"primary"`, numeric index `"0"`, or device/adapter name substring).
pub fn select_monitor_index(
    monitors: &[MonitorInfo],
    selector: Option<&str>,
) -> Result<usize, String> {
    if monitors.is_empty() {
        return Err(
            "no attached desktop monitor found via DXGI (check interactive Session 1)".to_string(),
        );
    }

    let trimmed = selector.map(str::trim).filter(|s| !s.is_empty());
    match trimmed {
        None => {}
        Some(s) if s.eq_ignore_ascii_case("primary") => {}
        Some(s) => {
            if let Ok(idx) = s.parse::<usize>() {
                return monitors
                    .iter()
                    .position(|m| m.index == idx)
                    .ok_or_else(|| {
                        format!(
                            "DXGI monitor index {idx} out of range (available: {})",
                            format_available_monitors(monitors)
                        )
                    });
            }

            if let Some(pos) = monitors.iter().position(|m| {
                m.name.eq_ignore_ascii_case(s)
                    || m.name
                        .strip_prefix("\\\\.\\")
                        .is_some_and(|short| short.eq_ignore_ascii_case(s))
            }) {
                return Ok(pos);
            }

            let needle = s.to_ascii_lowercase();
            if let Some(pos) = monitors.iter().position(|m| {
                m.name.to_ascii_lowercase().contains(&needle)
                    || m.adapter_name.to_ascii_lowercase().contains(&needle)
            }) {
                return Ok(pos);
            }

            return Err(format!(
                "DXGI monitor '{s}' not found (available: {})",
                format_available_monitors(monitors)
            ));
        }
    }

    let mut best_pos = 0usize;
    for (pos, m) in monitors.iter().enumerate().skip(1) {
        let prev = &monitors[best_pos];
        let area = u64::from(m.bounds.width) * u64::from(m.bounds.height);
        let prev_area = u64::from(prev.bounds.width) * u64::from(prev.bounds.height);
        if (m.is_primary && !prev.is_primary) || (m.is_primary == prev.is_primary && area > prev_area)
        {
            best_pos = pos;
        }
    }
    Ok(best_pos)
}

fn virtual_absolute(pixel: u32, monitor_origin: i32, origin: i32, size: i32) -> i32 {
    const UNITS: u64 = 1 << 16;
    let span = size.max(1);
    let offset = i64::from(monitor_origin) - i64::from(origin) + i64::from(pixel);
    let p = offset.clamp(0, i64::from(span - 1)) as u64;

    // SendInput lands at floor(code * span / 65536). Pick the middle code
    // in this pixel's interval, including when only one code maps to it.
    let first = |index: u64| (index * UNITS).div_ceil(span as u64);
    first(p).midpoint(first(p + 1)).min(UNITS - 1) as i32
}

/// Map a monitor-relative input position to `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn monitor_norm_to_virtual_abs(
    nx: f32,
    ny: f32,
    mon: MonitorBounds,
    vscreen: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (vx, vy, vw, vh) = vscreen;
    (
        virtual_absolute(input_pixel(nx, mon.width), mon.left, vx, vw),
        virtual_absolute(input_pixel(ny, mon.height), mon.top, vy, vh),
    )
}

/// Gate controlling initial desktop GDI fallback emission when DXGI starts with
/// `WAIT_TIMEOUT` or pointer-only updates before the first `LastPresentTime != 0` frame.
#[derive(Debug, Default)]
pub struct DxgiInitialFrameGate {
    pending_initial_frame: bool,
    clean_bgra: Option<Vec<u8>>,
}

impl DxgiInitialFrameGate {
    pub fn new(clean_bgra: Option<Vec<u8>>) -> Self {
        Self {
            pending_initial_frame: true,
            clean_bgra,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.pending_initial_frame
    }

    pub fn on_real_frame(&mut self) {
        self.pending_initial_frame = false;
        self.clean_bgra = None;
    }

    pub fn take_fallback_if_pending(&mut self) -> Option<Vec<u8>> {
        if !self.pending_initial_frame {
            return None;
        }
        self.pending_initial_frame = false;
        self.clean_bgra.take()
    }
}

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

/// Win32 virtual-key codes inspected by the keyboard-grab hook state machine.
pub const WIN_VK_TAB: u32 = 0x09;
pub const WIN_VK_ESCAPE: u32 = 0x1B;
pub const WIN_VK_LWIN: u32 = 0x5B;
pub const WIN_VK_RWIN: u32 = 0x5C;
pub const WIN_VK_LCONTROL: u32 = 0xA2;
pub const WIN_VK_RCONTROL: u32 = 0xA3;
pub const WIN_VK_LMENU: u32 = 0xA4;
pub const WIN_VK_RMENU: u32 = 0xA5;

/// USB HID keycodes synthesized by the Windows keyboard-grab hook.
pub const WIN_HID_ESCAPE: u32 = 0x29;
pub const WIN_HID_TAB: u32 = 0x2B;
pub const WIN_HID_LEFT_GUI: u32 = 0xE3;
pub const WIN_HID_RIGHT_GUI: u32 = 0xE7;

/// Windows AltGr synthesizes an LCtrl event with `scanCode == 0x21D` before RAlt.
pub const WIN_ALTGR_FAKE_LCTRL_SCAN: u16 = 0x21D;

/// Normalized event payload fed into [`WinKeyGrabState::handle_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawWinKeyEvent {
    pub vk_code: u32,
    pub scan_code: u16,
    pub alt_down: bool,
    pub pressed: bool,
    pub hid: Option<u32>,
}

/// Decision returned by [`WinKeyGrabState::handle_event`] for a `WH_KEYBOARD_LL` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKeyAction {
    /// Let Windows process the key normally (and let SDL2 see it).
    PassThrough,
    /// Swallow the key from the local OS and forward `(hid, pressed)` to the remote host.
    SwallowAndForward { hid: u32, pressed: bool },
    /// Swallow the key silently (e.g. OS key-repeat while a grabbed system key is held).
    SwallowSilent,
    /// Foreground focus no longer matches the Viewer while grabbed keys were active;
    /// pass the event through and trigger remote `ReleaseAll`.
    PassThroughAndRelease,
}

/// Zero-allocation state machine deciding which keys a foreground-scoped Windows
/// `WH_KEYBOARD_LL` hook intercepts vs passes through while Keyboard Grab is active.
#[derive(Debug)]
pub struct WinKeyGrabState {
    held_gui: u8,
    held_alt: u8,
    held_ctrl: u8,
    swallowed_non_gui: [u32; 32],
    swallowed_len: usize,
}

impl Default for WinKeyGrabState {
    fn default() -> Self {
        Self {
            held_gui: 0,
            held_alt: 0,
            held_ctrl: 0,
            swallowed_non_gui: [0; 32],
            swallowed_len: 0,
        }
    }
}

impl WinKeyGrabState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.held_gui = 0;
        self.held_alt = 0;
        self.held_ctrl = 0;
        self.swallowed_non_gui = [0; 32];
        self.swallowed_len = 0;
    }

    pub fn has_swallowed(&self) -> bool {
        self.held_gui != 0 || self.swallowed_len > 0
    }

    fn contains_swallowed(&self, hid: u32) -> bool {
        self.swallowed_non_gui[..self.swallowed_len].contains(&hid)
    }

    fn insert_swallowed(&mut self, hid: u32) -> bool {
        if self.contains_swallowed(hid) {
            return true;
        }
        if self.swallowed_len >= self.swallowed_non_gui.len() {
            return false;
        }
        self.swallowed_non_gui[self.swallowed_len] = hid;
        self.swallowed_len += 1;
        true
    }

    fn remove_swallowed(&mut self, hid: u32) -> bool {
        let slice = &self.swallowed_non_gui[..self.swallowed_len];
        let Some(idx) = slice.iter().position(|&x| x == hid) else {
            return false;
        };
        let last = self.swallowed_len - 1;
        self.swallowed_non_gui[idx] = self.swallowed_non_gui[last];
        self.swallowed_non_gui[last] = 0;
        self.swallowed_len = last;
        true
    }

    fn swallow_non_gui_press(&mut self, hid: u32) -> HookKeyAction {
        if self.contains_swallowed(hid) {
            return HookKeyAction::SwallowSilent;
        }
        if !self.insert_swallowed(hid) {
            // Table full: refuse to swallow so an untracked press can never stick on key-up.
            return HookKeyAction::PassThrough;
        }
        HookKeyAction::SwallowAndForward { hid, pressed: true }
    }

    fn update_modifier_pass_through(&mut self, vk_code: u32, pressed: bool) {
        match vk_code {
            WIN_VK_LCONTROL => {
                if pressed {
                    self.held_ctrl |= 1;
                } else {
                    self.held_ctrl &= !1;
                }
            }
            WIN_VK_RCONTROL => {
                if pressed {
                    self.held_ctrl |= 2;
                } else {
                    self.held_ctrl &= !2;
                }
            }
            WIN_VK_LMENU => {
                if pressed {
                    self.held_alt |= 1;
                } else {
                    self.held_alt &= !1;
                }
            }
            WIN_VK_RMENU => {
                if pressed {
                    self.held_alt |= 2;
                } else {
                    self.held_alt &= !2;
                }
            }
            _ => {}
        }
    }

    /// Evaluates one keyboard hook event.
    ///
    /// Guarantees:
    /// - When `foreground_matches == false`, never intercepts keys and emits `PassThroughAndRelease`
    ///   if any swallowed keys were active so remote never stays stuck.
    /// - Always passes `WIN_VK_RCONTROL` through so the `2xRCtrl` escape hotkey reaches SDL2.
    /// - Swallows `Win`/`Super` and `Win+<Key>` chords strictly in press/release pairs while focused.
    pub fn handle_event(&mut self, foreground_matches: bool, ev: RawWinKeyEvent) -> HookKeyAction {
        if !foreground_matches {
            let had_swallowed = self.has_swallowed();
            self.reset();
            return if had_swallowed {
                HookKeyAction::PassThroughAndRelease
            } else {
                HookKeyAction::PassThrough
            };
        }

        if ev.vk_code == WIN_VK_LCONTROL && ev.scan_code == WIN_ALTGR_FAKE_LCTRL_SCAN {
            return HookKeyAction::PassThrough;
        }

        if ev.vk_code == WIN_VK_RCONTROL {
            self.update_modifier_pass_through(ev.vk_code, ev.pressed);
            return HookKeyAction::PassThrough;
        }

        if let Some((bit, gui_hid)) = match ev.vk_code {
            WIN_VK_LWIN => Some((1u8, WIN_HID_LEFT_GUI)),
            WIN_VK_RWIN => Some((2u8, WIN_HID_RIGHT_GUI)),
            _ => None,
        } {
            if ev.pressed {
                if (self.held_gui & bit) != 0 {
                    return HookKeyAction::SwallowSilent;
                }
                self.held_gui |= bit;
                return HookKeyAction::SwallowAndForward {
                    hid: gui_hid,
                    pressed: true,
                };
            }
            if (self.held_gui & bit) != 0 {
                self.held_gui &= !bit;
                return HookKeyAction::SwallowAndForward {
                    hid: gui_hid,
                    pressed: false,
                };
            }
            // GUI key was already pressed before Grab became active; let local OS release it.
            return HookKeyAction::PassThrough;
        }

        if self.held_gui != 0 {
            if let Some(hid) = ev.hid {
                if ev.pressed {
                    return self.swallow_non_gui_press(hid);
                }
                if self.remove_swallowed(hid) {
                    return HookKeyAction::SwallowAndForward {
                        hid,
                        pressed: false,
                    };
                }
            }
            self.update_modifier_pass_through(ev.vk_code, ev.pressed);
            return HookKeyAction::PassThrough;
        }

        if !ev.pressed {
            if let Some(hid) = ev.hid {
                if self.remove_swallowed(hid) {
                    return HookKeyAction::SwallowAndForward {
                        hid,
                        pressed: false,
                    };
                }
            }
            self.update_modifier_pass_through(ev.vk_code, false);
            return HookKeyAction::PassThrough;
        }

        let is_alt = self.held_alt != 0 || ev.alt_down;
        let is_ctrl = self.held_ctrl != 0;
        if is_alt && ev.vk_code == WIN_VK_TAB {
            return self.swallow_non_gui_press(WIN_HID_TAB);
        }
        if is_alt && ev.vk_code == WIN_VK_ESCAPE {
            return self.swallow_non_gui_press(WIN_HID_ESCAPE);
        }
        if is_ctrl && ev.vk_code == WIN_VK_ESCAPE {
            return self.swallow_non_gui_press(WIN_HID_ESCAPE);
        }

        self.update_modifier_pass_through(ev.vk_code, true);
        HookKeyAction::PassThrough
    }
}

/// # Safety
/// The mapping must expose one readable row per destination row, disjoint from dst.
/// Padding between rows need not be initialized.
#[cfg(any(target_os = "windows", test))]
unsafe fn copy_staging_rows(src: *const u8, pitch: usize, row_bytes: usize, dst: &mut [u8]) -> Result<()> {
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

#[cfg(target_os = "windows")]
mod win_impl {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, bail, Context, Result};
    use localdesk_core::{
        push_recycled_frame_buffer, take_frame_buffer, CaptureMonitor, CapturedFrame,
        ClipboardBackend, CursorBitmap, CursorUpdate, GpuCaptureSurface, GpuRawFrame,
        InputBlockStatus, InputInjector, RawFrame, ScreenCapturer,
    };
    use localdesk_proto::keymap::{hid_to_win_scancode, win_kbdll_to_hid};
    use localdesk_proto::{
        cursor_shape_hash, is_valid_png_header, should_prefer_clipboard_image_over_text,
        unix_now_us, InputEvent, InputStateTracker, MouseButton, PixelFormat,
        MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_TEXT_BYTES,
    };
    use tracing::{debug, info, warn};
    use windows::core::{Interface, PCWSTR, PWSTR};

    #[link(name = "winmm")]
    extern "system" {
        fn timeBeginPeriod(uPeriod: u32) -> u32;
        fn timeEndPeriod(uPeriod: u32) -> u32;
    }
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, GlobalFree, SetLastError, ERROR_ACCESS_DENIED, HANDLE, HGLOBAL,
        HINSTANCE, HWND, LPARAM, LRESULT, POINT, WIN32_ERROR, WPARAM,
    };
    use windows::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
        DESKTOP_READOBJECTS, HDESK, UOI_NAME,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
        PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
        IDXGIOutputDuplication, IDXGIResource, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
        DXGI_ERROR_MORE_DATA, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    };
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_MOVE_NOCOALESCE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
        MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetAncestor, GetCursorPos, GetForegroundWindow,
        GetMessageW, GetSystemMetrics, GetWindowThreadProcessId, PeekMessageW, PostThreadMessageW,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WindowFromPoint, GA_ROOT,
        HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, MSG, PM_NOREMOVE,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER,
    };

    use super::{
        cf_dib_to_bgra, evaluate_windows_input_block, monitor_norm_to_virtual_abs,
        parse_d3d11_zerocopy_env, pointer_shape_to_rgba, select_monitor_index,
        DxgiInitialFrameGate, HookKeyAction, InputDesktopProbe, MonitorBounds, MonitorInfo,
        PointerShape, PointerShapeKind, PointerState, RawWinKeyEvent, TargetProcessPrivilege,
        WinKeyGrabState, WindowPrivilegeObservation, WindowsDoctorReport, WindowsIntegrityLevel,
        MAX_CF_DIB_BYTES,
    };

    const GPU_SURFACE_RING_LEN: usize = 3;
    static NEXT_D3D11_DEVICE_GEN: AtomicU64 = AtomicU64::new(1);

    fn read_texture_via_staging(
        context: &ID3D11DeviceContext,
        staging: &ID3D11Texture2D,
        src: &ID3D11Texture2D,
        width: u32,
        height: u32,
        pool: &mut Vec<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let row_bytes = (width as usize).checked_mul(4).context("BGRA stride overflow")?;
        let len = row_bytes.checked_mul(height as usize).context("BGRA frame size overflow")?;
        let mut buf = take_frame_buffer(pool, len);
        unsafe {
            context.CopyResource(staging, src);
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .context("ID3D11DeviceContext::Map(staging) failed")?;

        // SAFETY: Map succeeded for this staging texture and the dimensions
        // match its BGRA description. Unmap even when pitch validation fails.
        let copied = unsafe {
            let result = super::copy_staging_rows(
                mapped.pData.cast(), mapped.RowPitch as usize, row_bytes, &mut buf,
            );
            context.Unmap(staging, 0);
            result
        };
        copied?;
        Ok(buf)
    }

    fn create_gpu_surface_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .context("CreateTexture2D(gpu surface) failed")?;
        tex.ok_or_else(|| anyhow!("CreateTexture2D(gpu surface) returned null"))
    }

    struct D3D11CapturedSurface {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        texture: ID3D11Texture2D,
        staging: Arc<Mutex<ID3D11Texture2D>>,
        width: u32,
        height: u32,
        device_gen: u64,
    }

    // SAFETY: `device` has `ID3D11Multithread::SetMultithreadProtected(true)` enabled on creation,
    // all D3D11 COM interfaces support multithreaded access under that guard, and `staging` is
    // serialized by its `Mutex`.
    unsafe impl Send for D3D11CapturedSurface {}
    unsafe impl Sync for D3D11CapturedSurface {}

    impl std::fmt::Debug for D3D11CapturedSurface {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("D3D11CapturedSurface")
                .field("width", &self.width)
                .field("height", &self.height)
                .field("device_gen", &self.device_gen)
                .finish()
        }
    }

    impl GpuCaptureSurface for D3D11CapturedSurface {
        fn device_generation(&self) -> u64 {
            self.device_gen
        }

        fn d3d11_input(&self) -> Option<localdesk_core::D3d11Input> {
            let owner = Arc::new((self.device.clone(), self.texture.clone()));
            // SAFETY: the cloned COM references outlive NVENC registration.
            // The caller holds the frame during map/encode/unmap.
            Some(unsafe {
                localdesk_core::D3d11Input::new(owner.0.as_raw(), owner.1.as_raw(), owner)
            })
        }

        fn addref_d3d11_device(&self) -> Option<*mut c_void> {
            // `clone()` AddRefs the COM pointer; `into_raw()` transfers that single reference to
            // FFmpeg's `AVD3D11VADeviceContext`, which always calls `Release()` on teardown.
            Some(self.device.clone().into_raw())
        }

        fn copy_to_d3d11_texture(
            &self,
            dst_texture: *mut c_void,
            dst_subresource: u32,
        ) -> Result<()> {
            if dst_texture.is_null() {
                bail!("destination D3D11 texture pointer is null");
            }
            // SAFETY: `dst_texture` is a live `ID3D11Texture2D*` owned by FFmpeg's AVFrame pool
            // on the same D3D11 device; `from_raw_borrowed` does not take ownership or Release.
            let dst = unsafe { ID3D11Texture2D::from_raw_borrowed(&dst_texture) }
                .ok_or_else(|| anyhow!("invalid destination ID3D11Texture2D pointer"))?;
            unsafe {
                self.context.CopySubresourceRegion(
                    dst,
                    dst_subresource,
                    0,
                    0,
                    0,
                    &self.texture,
                    0,
                    None,
                );
            }
            Ok(())
        }

        fn download_bgra(&self) -> Result<Vec<u8>> {
            let staging = self
                .staging
                .lock()
                .map_err(|_| anyhow!("DXGI staging texture mutex poisoned"))?;
            read_texture_via_staging(
                &self.context,
                &staging,
                &self.texture,
                self.width,
                self.height,
                &mut Vec::new(),
            )
        }
    }

    /// Marks the Windows process as Per-Monitor DPI Aware v2 so DXGI and `SendInput`
    /// operate in unscaled physical pixels.
    pub fn enable_dpi_awareness() {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    struct DxgiPipeline {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output1: IDXGIOutput1,
        duplication: IDXGIOutputDuplication,
        staging: Arc<Mutex<ID3D11Texture2D>>,
        gpu_ring: Vec<Arc<D3D11CapturedSurface>>,
        device_gen: u64,
        bounds: MonitorBounds,
        clean_bgra: Option<Vec<u8>>,
        monitors: Vec<MonitorInfo>,
        active_monitor_index: usize,
    }

    struct DxgiCandidate {
        info: MonitorInfo,
        adapter: IDXGIAdapter1,
        output: IDXGIOutput,
    }

    fn enumerate_dxgi_candidates(factory: &IDXGIFactory1) -> Result<Vec<DxgiCandidate>> {
        let mut candidates = Vec::new();
        for adapter_idx in 0.. {
            let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e).context("IDXGIAdapter1 enumeration failed"),
            };
            let desc = unsafe { adapter.GetDesc1() }.context("IDXGIAdapter1::GetDesc1")?;
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let adapter_name = utf16_cstr(&desc.Description);

            for out_idx in 0.. {
                let output = match unsafe { adapter.EnumOutputs(out_idx) } {
                    Ok(o) => o,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(e).context("IDXGIAdapter::EnumOutputs failed"),
                };
                let odesc = unsafe { output.GetDesc() }.context("IDXGIOutput::GetDesc")?;
                if !odesc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let rc = odesc.DesktopCoordinates;
                let w = (rc.right - rc.left).max(0) as u32;
                let h = (rc.bottom - rc.top).max(0) as u32;
                if w == 0 || h == 0 {
                    continue;
                }
                let index = candidates.len();
                let name = utf16_cstr(&odesc.DeviceName);
                let bounds = MonitorBounds {
                    left: rc.left,
                    top: rc.top,
                    width: w,
                    height: h,
                };
                let is_primary = rc.left == 0 && rc.top == 0;
                candidates.push(DxgiCandidate {
                    info: MonitorInfo {
                        index,
                        name,
                        adapter_name: adapter_name.clone(),
                        bounds,
                        is_primary,
                    },
                    adapter: adapter.clone(),
                    output,
                });
            }
        }
        Ok(candidates)
    }

    /// Lists attached hardware DXGI desktop monitors in enumeration order.
    pub fn list_dxgi_monitors() -> Result<Vec<MonitorInfo>> {
        enable_dpi_awareness();
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;
        let candidates = enumerate_dxgi_candidates(&factory)?;
        Ok(candidates.into_iter().map(|c| c.info).collect())
    }

    fn acquire_dxgi_pipeline(
        monitor_selector: Option<&str>,
        fallback_to_primary: bool,
    ) -> Result<DxgiPipeline> {
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;
        let mut candidates = enumerate_dxgi_candidates(&factory)?;
        let infos: Vec<MonitorInfo> = candidates.iter().map(|c| c.info.clone()).collect();

        let chosen_idx = match select_monitor_index(&infos, monitor_selector) {
            Ok(idx) => idx,
            Err(err) if fallback_to_primary && monitor_selector.is_some() => {
                warn!(
                    selector = ?monitor_selector,
                    error = %err,
                    "requested DXGI monitor unavailable on recreate; falling back to primary"
                );
                select_monitor_index(&infos, None).map_err(|e| anyhow!(e))?
            }
            Err(err) => return Err(anyhow!(err)),
        };

        let chosen = candidates.swap_remove(chosen_idx);

        info!(
            index = chosen.info.index,
            name = %chosen.info.name,
            adapter = %chosen.info.adapter_name,
            is_primary = chosen.info.is_primary,
            left = chosen.info.bounds.left,
            top = chosen.info.bounds.top,
            width = chosen.info.bounds.width,
            height = chosen.info.bounds.height,
            "selected DXGI desktop output"
        );

        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let video_flags = D3D11_CREATE_DEVICE_FLAG(
            D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 | D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0,
        );
        let create_res = unsafe {
            D3D11CreateDevice(
                &chosen.adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                video_flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if let Err(err) = create_res {
            warn!(
                error = %err,
                "D3D11CreateDevice with VIDEO_SUPPORT failed; retrying with BGRA_SUPPORT only"
            );
            device = None;
            context = None;
            unsafe {
                D3D11CreateDevice(
                    &chosen.adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .context("D3D11CreateDevice on DXGI adapter failed")?;
        }

        let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
        let context =
            context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let device_gen = NEXT_D3D11_DEVICE_GEN.fetch_add(1, Ordering::Relaxed);
        let output1: IDXGIOutput1 = chosen
            .output
            .cast()
            .context("IDXGIOutput does not support IDXGIOutput1")?;

        let duplication = unsafe { output1.DuplicateOutput(&device) }
            .context("IDXGIOutput1::DuplicateOutput failed (Session 0 or protected desktop?)")?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: chosen.info.bounds.width,
            Height: chosen.info.bounds.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .context("CreateTexture2D(staging) failed")?;
        let staging = Arc::new(Mutex::new(
            staging.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?,
        ));

        let mut gpu_ring = Vec::with_capacity(GPU_SURFACE_RING_LEN);
        for _ in 0..GPU_SURFACE_RING_LEN {
            let texture = create_gpu_surface_texture(
                &device,
                chosen.info.bounds.width,
                chosen.info.bounds.height,
            )?;
            gpu_ring.push(Arc::new(D3D11CapturedSurface {
                device: device.clone(),
                context: context.clone(),
                texture,
                staging: Arc::clone(&staging),
                width: chosen.info.bounds.width,
                height: chosen.info.bounds.height,
                device_gen,
            }));
        }

        let clean_bgra = match capture_gdi_desktop_bgra(chosen.info.bounds) {
            Ok(buf) => {
                debug!(
                    width = chosen.info.bounds.width,
                    height = chosen.info.bounds.height,
                    "captured initial GDI fallback desktop frame"
                );
                Some(buf)
            }
            Err(err) => {
                warn!(error = %err, "initial GDI fallback frame unavailable");
                None
            }
        };

        let active_monitor_index = chosen.info.index;
        Ok(DxgiPipeline {
            device,
            context,
            output1,
            duplication,
            staging,
            gpu_ring,
            device_gen,
            bounds: chosen.info.bounds,
            clean_bgra,
            monitors: infos,
            active_monitor_index,
        })
    }

    /// DXGI Desktop Duplication screen capturer for Windows 8+/10/11.
    pub struct DxgiCapturer {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output1: IDXGIOutput1,
        duplication: Option<IDXGIOutputDuplication>,
        staging: Arc<Mutex<ID3D11Texture2D>>,
        gpu_ring: Vec<Arc<D3D11CapturedSurface>>,
        device_gen: u64,
        gpu_zerocopy_enabled: bool,
        bounds: MonitorBounds,
        monitors: Vec<MonitorInfo>,
        active_monitor_index: usize,
        monitor_selector: Option<String>,
        shared_bounds: Arc<Mutex<MonitorBounds>>,
        pointer: PointerState,
        pointer_buf: Vec<u8>,
        pending_cursor: Option<CursorUpdate>,
        current_cursor_bitmap: Option<CursorBitmap>,
        last_emitted_shape_hash: Option<u64>,
        last_cursor_pos: Option<(f32, f32)>,
        last_cursor_visible: Option<bool>,
        initial_gate: DxgiInitialFrameGate,
        last_recreate_warn: Option<Instant>,
        recycled_bufs: Vec<Vec<u8>>,
        seq: u64,
        timer_period_1ms: bool,
    }

    // D3D11 immediate context and IDXGIOutputDuplication are driven exclusively by the
    // single owning ScreenCapturer thread via `&mut self`.
    unsafe impl Send for DxgiCapturer {}

    impl Drop for DxgiCapturer {
        fn drop(&mut self) {
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
                if self.timer_period_1ms {
                    let _ = timeEndPeriod(1);
                }
            }
        }
    }

    impl DxgiCapturer {
        /// Enumerates hardware DXGI adapters and attached desktop outputs, skipping empty
        /// virtual adapters and preferring the primary monitor (`(0, 0)`).
        pub fn new() -> Result<Self> {
            Self::new_with_monitor(None)
        }

        /// Enumerates hardware DXGI outputs and selects a monitor matching `monitor`
        /// (`None`, `"primary"`, numeric index `"0"`, or device/adapter name substring).
        pub fn new_with_monitor(monitor: Option<&str>) -> Result<Self> {
            enable_dpi_awareness();
            let monitor_selector = monitor
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let pipe = acquire_dxgi_pipeline(monitor_selector.as_deref(), false)?;

            let timer_period_1ms = unsafe {
                let _ = SetThreadExecutionState(
                    ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
                );
                timeBeginPeriod(1) == 0
            };
            let gpu_zerocopy_enabled = parse_d3d11_zerocopy_env(
                std::env::var("LOCALDESK_WIN_D3D11_ZEROCOPY").ok().as_deref(),
            );
            info!(
                gpu_zerocopy_enabled,
                device_gen = pipe.device_gen,
                "initialized DXGI Desktop Duplication capturer"
            );

            let shared_bounds = Arc::new(Mutex::new(pipe.bounds));
            Ok(Self {
                device: pipe.device,
                context: pipe.context,
                output1: pipe.output1,
                duplication: Some(pipe.duplication),
                staging: pipe.staging,
                gpu_ring: pipe.gpu_ring,
                device_gen: pipe.device_gen,
                gpu_zerocopy_enabled,
                bounds: pipe.bounds,
                monitors: pipe.monitors,
                active_monitor_index: pipe.active_monitor_index,
                monitor_selector,
                shared_bounds,
                pointer: PointerState::default(),
                pointer_buf: Vec::new(),
                pending_cursor: None,
                current_cursor_bitmap: None,
                last_emitted_shape_hash: None,
                last_cursor_pos: None,
                last_cursor_visible: None,
                initial_gate: DxgiInitialFrameGate::new(pipe.clean_bgra),
                last_recreate_warn: None,
                recycled_bufs: Vec::with_capacity(2),
                seq: 0,
                timer_period_1ms,
            })
        }

        pub fn shared_monitor_bounds(&self) -> Arc<Mutex<MonitorBounds>> {
            Arc::clone(&self.shared_bounds)
        }

        fn recreate_duplication(&mut self, reason: &str) -> Result<()> {
            self.recreate_duplication_inner(reason, true)
        }

        fn recreate_duplication_inner(
            &mut self,
            reason: &str,
            fallback_to_primary: bool,
        ) -> Result<()> {
            let started = Instant::now();
            let old_bounds = self.bounds;
            self.duplication = None;

            match acquire_dxgi_pipeline(self.monitor_selector.as_deref(), fallback_to_primary) {
                Ok(pipe) => {
                    self.device = pipe.device;
                    self.context = pipe.context;
                    self.output1 = pipe.output1;
                    self.duplication = Some(pipe.duplication);
                    self.staging = pipe.staging;
                    self.gpu_ring = pipe.gpu_ring;
                    self.device_gen = pipe.device_gen;
                    self.bounds = pipe.bounds;
                    self.monitors = pipe.monitors;
                    self.active_monitor_index = pipe.active_monitor_index;
                    self.initial_gate = DxgiInitialFrameGate::new(pipe.clean_bgra);
                    self.pointer = PointerState::default();
                    self.pending_cursor = None;
                    self.current_cursor_bitmap = None;
                    self.last_emitted_shape_hash = None;
                    self.last_cursor_pos = None;
                    self.last_cursor_visible = None;
                    self.last_recreate_warn = None;
                    if let Ok(mut guard) = self.shared_bounds.lock() {
                        *guard = pipe.bounds;
                    }
                    info!(
                        reason,
                        active_monitor_index = self.active_monitor_index,
                        old_w = old_bounds.width,
                        old_h = old_bounds.height,
                        new_w = pipe.bounds.width,
                        new_h = pipe.bounds.height,
                        new_left = pipe.bounds.left,
                        new_top = pipe.bounds.top,
                        recovery_ms = started.elapsed().as_secs_f64() * 1000.0,
                        "recreated DXGI desktop duplication pipeline"
                    );
                    Ok(())
                }
                Err(err) => {
                    self.duplication = None;
                    let should_warn = self
                        .last_recreate_warn
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
                    if should_warn {
                        self.last_recreate_warn = Some(Instant::now());
                        warn!(
                            reason,
                            error = %err,
                            "failed to recreate DXGI desktop duplication pipeline"
                        );
                    }
                    Err(err)
                }
            }
        }

        fn update_pointer_from_info(&mut self, frame_info: &DXGI_OUTDUPL_FRAME_INFO) {
            if frame_info.LastMouseUpdateTime == 0 {
                return;
            }
            let Some(ref duplication) = self.duplication else {
                return;
            };
            self.pointer.visible = frame_info.PointerPosition.Visible.as_bool();
            self.pointer.x = frame_info.PointerPosition.Position.x;
            self.pointer.y = frame_info.PointerPosition.Position.y;

            let buf_size = frame_info.PointerShapeBufferSize;
            let mut shape_to_emit: Option<CursorBitmap> = None;
            if buf_size > 0 {
                if self.pointer_buf.len() < buf_size as usize {
                    self.pointer_buf.resize(buf_size as usize, 0);
                }
                let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                let mut required: u32 = 0;
                let mut res = unsafe {
                    duplication.GetFramePointerShape(
                        self.pointer_buf.len() as u32,
                        self.pointer_buf.as_mut_ptr() as *mut core::ffi::c_void,
                        &mut required,
                        &mut shape_info,
                    )
                };
                if let Err(ref e) = res {
                    if e.code() == DXGI_ERROR_MORE_DATA && required > 0 {
                        self.pointer_buf.resize(required as usize, 0);
                        res = unsafe {
                            duplication.GetFramePointerShape(
                                required,
                                self.pointer_buf.as_mut_ptr() as *mut core::ffi::c_void,
                                &mut required,
                                &mut shape_info,
                            )
                        };
                    }
                }
                if let Err(err) = res {
                    debug!(error = %err, "GetFramePointerShape failed");
                } else {
                    let kind = match shape_info.Type as i32 {
                        t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 => {
                            Some(PointerShapeKind::Monochrome)
                        }
                        t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 => {
                            Some(PointerShapeKind::Color)
                        }
                        t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 => {
                            Some(PointerShapeKind::MaskedColor)
                        }
                        other => {
                            debug!(kind = other, "unsupported DXGI pointer shape type");
                            None
                        }
                    };
                    if let Some(kind) = kind {
                        let copy_len = (required as usize).min(self.pointer_buf.len());
                        let shape = PointerShape {
                            kind,
                            width: shape_info.Width,
                            height: shape_info.Height,
                            pitch: shape_info.Pitch,
                            hotspot_x: shape_info.HotSpot.x,
                            hotspot_y: shape_info.HotSpot.y,
                            data: self.pointer_buf[..copy_len].to_vec(),
                        };
                        if let Some(conv) = pointer_shape_to_rgba(&shape) {
                            let shape_hash = cursor_shape_hash(
                                conv.width,
                                conv.height,
                                conv.hotspot_x,
                                conv.hotspot_y,
                                &conv.rgba,
                            );
                            let bmp = CursorBitmap {
                                shape_hash,
                                width: conv.width,
                                height: conv.height,
                                hotspot_x: conv.hotspot_x,
                                hotspot_y: conv.hotspot_y,
                                rgba: conv.rgba,
                            };
                            if self.last_emitted_shape_hash != Some(bmp.shape_hash) {
                                self.last_emitted_shape_hash = Some(bmp.shape_hash);
                                shape_to_emit = Some(bmp.clone());
                            }
                            self.current_cursor_bitmap = Some(bmp);
                        }
                        self.pointer.shape = Some(shape);
                    }
                }
            }

            let pos = self.normalized_cursor_pos();
            let pos_changed = match (self.last_cursor_pos, pos) {
                (Some((lx, ly)), (nx, ny)) => (lx - nx).abs() > 1e-5 || (ly - ny).abs() > 1e-5,
                (None, _) => true,
            };
            let vis_changed = self.last_cursor_visible != Some(self.pointer.visible);
            self.last_cursor_pos = Some(pos);
            self.last_cursor_visible = Some(self.pointer.visible);

            if shape_to_emit.is_some() || pos_changed || vis_changed {
                let prev_shape = self.pending_cursor.take().and_then(|prev| prev.shape);
                self.pending_cursor = Some(CursorUpdate {
                    pos: Some(pos),
                    visible: self.pointer.visible,
                    shape: shape_to_emit.or(prev_shape),
                });
            }
        }

        fn normalized_cursor_pos(&self) -> (f32, f32) {
            let (hx, hy) = self
                .current_cursor_bitmap
                .as_ref()
                .map(|b| (b.hotspot_x, b.hotspot_y))
                .or_else(|| {
                    self.pointer
                        .shape
                        .as_ref()
                        .map(|s| (s.hotspot_x, s.hotspot_y))
                })
                .unwrap_or((0, 0));
            let px = self.pointer.x + hx;
            let py = self.pointer.y + hy;
            let span_w = self.bounds.width.saturating_sub(1).max(1) as f32;
            let span_h = self.bounds.height.saturating_sub(1).max(1) as f32;
            (
                (px as f32 / span_w).clamp(0.0, 1.0),
                (py as f32 / span_h).clamp(0.0, 1.0),
            )
        }

        fn emit_raw_frame(&mut self, data: Vec<u8>, capture_us: u64) -> RawFrame {
            let w = self.bounds.width;
            let h = self.bounds.height;
            let seq = self.seq;
            self.seq += 1;
            RawFrame {
                seq,
                width: w,
                height: h,
                stride: w * 4,
                format: PixelFormat::Bgra,
                data,
                dirty_rects: Vec::new(),
                capture_us,
            }
        }

        fn emit_gpu_frame(
            &mut self,
            surface: Arc<D3D11CapturedSurface>,
            capture_us: u64,
        ) -> GpuRawFrame {
            let w = self.bounds.width;
            let h = self.bounds.height;
            let seq = self.seq;
            self.seq += 1;
            GpuRawFrame {
                seq,
                width: w,
                height: h,
                stride: w * 4,
                format: PixelFormat::Bgra,
                dirty_rects: Vec::new(),
                capture_us,
                surface,
            }
        }

        fn acquire_gpu_surface_slot(&mut self) -> Result<Arc<D3D11CapturedSurface>> {
            if let Some(slot) = self
                .gpu_ring
                .iter()
                .find(|slot| Arc::strong_count(slot) == 1)
            {
                return Ok(Arc::clone(slot));
            }
            let texture = create_gpu_surface_texture(
                &self.device,
                self.bounds.width,
                self.bounds.height,
            )?;
            let slot = Arc::new(D3D11CapturedSurface {
                device: self.device.clone(),
                context: self.context.clone(),
                texture,
                staging: Arc::clone(&self.staging),
                width: self.bounds.width,
                height: self.bounds.height,
                device_gen: self.device_gen,
            });
            if self.gpu_ring.len() < GPU_SURFACE_RING_LEN + 2 {
                self.gpu_ring.push(Arc::clone(&slot));
            }
            Ok(slot)
        }

        fn acquire_frame_inner(&mut self, allow_gpu: bool) -> Result<Option<CapturedFrame>> {
            if self.duplication.is_none() {
                std::thread::sleep(Duration::from_millis(50));
                let _ = self.recreate_duplication("retry_after_loss");
                return Ok(None);
            }

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            let acquire_res = unsafe {
                self.duplication
                    .as_ref()
                    .unwrap()
                    .AcquireNextFrame(50, &mut frame_info, &mut resource)
            };

            match acquire_res {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if let Some(clean) = self.initial_gate.take_fallback_if_pending() {
                        return Ok(Some(CapturedFrame::Cpu(
                            self.emit_raw_frame(clean, unix_now_us()),
                        )));
                    }
                    return Ok(None);
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    warn!(
                        old_w = self.bounds.width,
                        old_h = self.bounds.height,
                        "DXGI_ERROR_ACCESS_LOST (mode/DPI/desktop switch); recreating DXGI pipeline"
                    );
                    let _ = self.recreate_duplication("access_lost");
                    return Ok(None);
                }
                Err(e) => return Err(e).context("AcquireNextFrame failed"),
            }

            // Stamp immediately on AcquireNextFrame return so GPU CopyResource or
            // CPU staging CopyResource + Map/memcpy and ReleaseFrame are observable in telemetry.
            let acquired_us = unix_now_us();
            let mut pixel_data: Option<Vec<u8>> = None;
            let mut gpu_surface: Option<Arc<D3D11CapturedSurface>> = None;

            if frame_info.LastPresentTime != 0 {
                if let Some(res) = resource {
                    let src_tex: ID3D11Texture2D = match res.cast() {
                        Ok(tex) => tex,
                        Err(err) => {
                            if let Some(ref dupl) = self.duplication {
                                let _ = unsafe { dupl.ReleaseFrame() };
                            }
                            return Err(err).context("cast IDXGIResource to ID3D11Texture2D");
                        }
                    };

                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe {
                        src_tex.GetDesc(&mut src_desc);
                    }
                    if src_desc.Width != self.bounds.width || src_desc.Height != self.bounds.height
                    {
                        if let Some(ref dupl) = self.duplication {
                            let _ = unsafe { dupl.ReleaseFrame() };
                        }
                        warn!(
                            old_w = self.bounds.width,
                            old_h = self.bounds.height,
                            tex_w = src_desc.Width,
                            tex_h = src_desc.Height,
                            "DXGI texture dimensions changed; recreating DXGI pipeline"
                        );
                        let _ = self.recreate_duplication("dimension_mismatch");
                        return Ok(None);
                    }

                    if allow_gpu && self.gpu_zerocopy_enabled {
                        match self.acquire_gpu_surface_slot() {
                            Ok(slot) => {
                                unsafe {
                                    self.context.CopyResource(&slot.texture, &src_tex);
                                }
                                gpu_surface = Some(slot);
                                self.initial_gate.on_real_frame();
                            }
                            Err(err) => {
                                if let Some(ref dupl) = self.duplication {
                                    let _ = unsafe { dupl.ReleaseFrame() };
                                }
                                return Err(err);
                            }
                        }
                    } else {
                        let read_res = match self.staging.lock() {
                            Ok(staging_guard) => read_texture_via_staging(
                                &self.context,
                                &staging_guard,
                                &src_tex,
                                self.bounds.width,
                                self.bounds.height,
                                &mut self.recycled_bufs,
                            ),
                            Err(_) => Err(anyhow!("DXGI staging texture mutex poisoned")),
                        };
                        match read_res {
                            Ok(buf) => {
                                pixel_data = Some(buf);
                                self.initial_gate.on_real_frame();
                            }
                            Err(err) => {
                                if let Some(ref dupl) = self.duplication {
                                    let _ = unsafe { dupl.ReleaseFrame() };
                                }
                                return Err(err);
                            }
                        }
                    }
                }
            }

            if frame_info.LastMouseUpdateTime != 0 {
                self.update_pointer_from_info(&frame_info);
            }

            if let Some(ref dupl) = self.duplication {
                let _ = unsafe { dupl.ReleaseFrame() };
            }

            if let Some(surface) = gpu_surface {
                self.initial_gate.on_real_frame();
                return Ok(Some(CapturedFrame::Gpu(
                    self.emit_gpu_frame(surface, acquired_us),
                )));
            }
            if let Some(buf) = pixel_data {
                self.initial_gate.on_real_frame();
                return Ok(Some(CapturedFrame::Cpu(
                    self.emit_raw_frame(buf, acquired_us),
                )));
            }
            if let Some(clean) = self.initial_gate.take_fallback_if_pending() {
                return Ok(Some(CapturedFrame::Cpu(
                    self.emit_raw_frame(clean, acquired_us),
                )));
            }

            Ok(None)
        }
    }

    impl ScreenCapturer for DxgiCapturer {
        fn resolution(&self) -> (u32, u32) {
            (self.bounds.width, self.bounds.height)
        }

        fn monitors(&self) -> (Vec<CaptureMonitor>, usize) {
            let list = self
                .monitors
                .iter()
                .map(|m| CaptureMonitor {
                    index: m.index,
                    name: m.name.clone(),
                    width: m.bounds.width,
                    height: m.bounds.height,
                    is_primary: m.is_primary,
                })
                .collect();
            (list, self.active_monitor_index)
        }

        fn switch_monitor(&mut self, index: usize) -> Result<bool> {
            let refreshed = list_dxgi_monitors().unwrap_or_else(|_| self.monitors.clone());
            if index >= refreshed.len() {
                bail!(
                    "DXGI monitor index {index} out of range (count={})",
                    refreshed.len()
                );
            }
            if index == self.active_monitor_index && self.duplication.is_some() {
                self.monitors = refreshed;
                return Ok(false);
            }
            let prev_selector = self.monitor_selector.clone();
            self.monitor_selector = Some(index.to_string());
            match self.recreate_duplication_inner("viewer switch_monitor", false) {
                Ok(()) => Ok(true),
                Err(err) => {
                    self.monitor_selector = prev_selector;
                    let _ = self.recreate_duplication_inner(
                        "rollback after failed switch_monitor",
                        true,
                    );
                    Err(err)
                }
            }
        }

        fn recycle_frame_buffer(&mut self, buf: Vec<u8>) {
            push_recycled_frame_buffer(&mut self.recycled_bufs, buf, 2);
        }

        fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
            self.pending_cursor.take()
        }

        fn current_cursor_state(&self) -> Option<CursorUpdate> {
            let shape = self.current_cursor_bitmap.clone();
            if shape.is_none() && self.last_cursor_visible.is_none() {
                return None;
            }
            Some(CursorUpdate {
                pos: self.last_cursor_pos,
                visible: self.pointer.visible,
                shape,
            })
        }

        fn next_frame(&mut self) -> Result<Option<RawFrame>> {
            match self.acquire_frame_inner(false)? {
                Some(CapturedFrame::Cpu(raw)) => Ok(Some(raw)),
                Some(CapturedFrame::Gpu(gpu)) => Ok(Some(gpu.to_cpu_raw_frame()?)),
                None => Ok(None),
            }
        }

        fn next_captured_frame(&mut self) -> Result<Option<CapturedFrame>> {
            self.acquire_frame_inner(self.gpu_zerocopy_enabled)
        }
    }

    fn capture_gdi_desktop_bgra(bounds: MonitorBounds) -> Result<Vec<u8>> {
        let w = bounds.width as i32;
        let h = bounds.height as i32;
        if w <= 0 || h <= 0 {
            return Err(anyhow!("invalid monitor bounds {}x{}", bounds.width, bounds.height));
        }
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Err(anyhow!("GetDC(None) failed"));
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return Err(anyhow!("CreateCompatibleDC failed"));
            }
            let bmp = CreateCompatibleBitmap(screen_dc, w, h);
            if bmp.is_invalid() {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return Err(anyhow!("CreateCompatibleBitmap failed"));
            }
            let old = SelectObject(mem_dc, bmp);
            let blt_res = BitBlt(
                mem_dc,
                0,
                0,
                w,
                h,
                screen_dc,
                bounds.left,
                bounds.top,
                SRCCOPY,
            );
            let mut out = vec![0u8; (bounds.width as usize) * (bounds.height as usize) * 4];
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let dib_rows = if blt_res.is_ok() {
                GetDIBits(
                    mem_dc,
                    bmp,
                    0,
                    bounds.height,
                    Some(out.as_mut_ptr() as *mut core::ffi::c_void),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            } else {
                0
            };
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            blt_res.context("GDI BitBlt desktop capture failed")?;
            if dib_rows == 0 {
                return Err(anyhow!("GetDIBits returned 0 rows"));
            }
            Ok(out)
        }
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct OwnedDesktop(HDESK);

    impl Drop for OwnedDesktop {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseDesktop(self.0);
                }
            }
        }
    }

    fn read_token_integrity_level(token: HANDLE) -> Option<WindowsIntegrityLevel> {
        let mut needed = 0u32;
        unsafe {
            let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
        }
        if needed < size_of::<TOKEN_MANDATORY_LABEL>() as u32 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        };
        if ok.is_err() {
            return None;
        }
        let label = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()) };
        let sid = label.Label.Sid;
        if sid.0.is_null() {
            return None;
        }
        let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
        if count_ptr.is_null() {
            return None;
        }
        let count = unsafe { *count_ptr };
        if count == 0 {
            return None;
        }
        let rid_ptr = unsafe { GetSidSubAuthority(sid, (count - 1) as u32) };
        if rid_ptr.is_null() {
            return None;
        }
        Some(WindowsIntegrityLevel(unsafe { *rid_ptr }))
    }

    /// Returns the Mandatory Integrity Level of the current Windows process.
    pub fn current_process_integrity_level() -> Option<WindowsIntegrityLevel> {
        let mut token = HANDLE::default();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok.is_err() {
            return None;
        }
        let _guard = OwnedHandle(token);
        read_token_integrity_level(token)
    }

    /// Probes whether the current interactive input desktop is `Default` or a Secure Desktop.
    pub fn probe_input_desktop() -> InputDesktopProbe {
        unsafe { SetLastError(WIN32_ERROR(0)) };
        let desk = match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
        {
            Ok(h) => h,
            Err(_) => {
                let err = unsafe { GetLastError().0 };
                return if err == ERROR_ACCESS_DENIED.0 {
                    InputDesktopProbe::AccessDenied
                } else {
                    InputDesktopProbe::Failed(err)
                };
            }
        };
        let _guard = OwnedDesktop(desk);
        let mut buf = [0u16; 256];
        let mut needed = 0u32;
        unsafe { SetLastError(WIN32_ERROR(0)) };
        let ok = unsafe {
            GetUserObjectInformationW(
                HANDLE(desk.0),
                UOI_NAME,
                Some(buf.as_mut_ptr().cast()),
                (buf.len() * size_of::<u16>()) as u32,
                Some(&mut needed),
            )
        };
        if ok.is_err() {
            let err = unsafe { GetLastError().0 };
            return if err == ERROR_ACCESS_DENIED.0 {
                InputDesktopProbe::AccessDenied
            } else {
                InputDesktopProbe::Failed(err)
            };
        }
        let name = utf16_cstr(&buf);
        if name.eq_ignore_ascii_case("Default") {
            InputDesktopProbe::DefaultDesktop
        } else {
            InputDesktopProbe::NonDefaultDesktop(name)
        }
    }

    fn query_process_basename(hproc: HANDLE) -> Option<String> {
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(
                hproc,
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        };
        if ok.is_err() || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
        let base = full
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&full)
            .trim()
            .to_string();
        (!base.is_empty()).then_some(base)
    }

    fn inspect_window_privilege(hwnd: HWND) -> Option<(u32, WindowPrivilegeObservation)> {
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 {
            return None;
        }
        unsafe { SetLastError(WIN32_ERROR(0)) };
        let hproc = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(h) => h,
            Err(_) => {
                let err = unsafe { GetLastError().0 };
                return if err == ERROR_ACCESS_DENIED.0 {
                    Some((
                        pid,
                        WindowPrivilegeObservation {
                            process_name: None,
                            privilege: TargetProcessPrivilege::AccessDenied,
                        },
                    ))
                } else {
                    None
                };
            }
        };
        let _proc_guard = OwnedHandle(hproc);
        let process_name = query_process_basename(hproc);
        let mut token = HANDLE::default();
        unsafe { SetLastError(WIN32_ERROR(0)) };
        let tok_ok = unsafe { OpenProcessToken(hproc, TOKEN_QUERY, &mut token) };
        if tok_ok.is_err() {
            let err = unsafe { GetLastError().0 };
            let privilege = if err == ERROR_ACCESS_DENIED.0 {
                TargetProcessPrivilege::AccessDenied
            } else {
                TargetProcessPrivilege::Unavailable
            };
            return Some((
                pid,
                WindowPrivilegeObservation {
                    process_name,
                    privilege,
                },
            ));
        }
        let _tok_guard = OwnedHandle(token);
        let privilege = match read_token_integrity_level(token) {
            Some(il) => TargetProcessPrivilege::Known(il),
            None => TargetProcessPrivilege::Unavailable,
        };
        Some((
            pid,
            WindowPrivilegeObservation {
                process_name,
                privilege,
            },
        ))
    }

    /// Inspects Windows Host integrity level and input desktop readiness for `localdesk doctor`.
    pub fn inspect_windows_host_readiness() -> WindowsDoctorReport {
        WindowsDoctorReport {
            integrity_level: current_process_integrity_level(),
            input_desktop: probe_input_desktop(),
        }
    }

    const SEND_INPUT_ZERO_LATCH_MS: u64 = 1500;

    fn submit_input(input: INPUT) -> Result<(), u32> {
        unsafe { SetLastError(WIN32_ERROR(0)) };
        let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
        if sent == 0 {
            // UIPI may leave GetLastError at zero even though no input was inserted.
            return Err(unsafe { GetLastError().0 });
        }
        Ok(())
    }

    fn absolute_move_flags(tracker: &InputStateTracker) -> MOUSE_EVENT_FLAGS {
        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        if tracker.has_pressed_buttons() {
            // A release can reposition immediately after the last drag sample.
            // Windows otherwise folds both moves into one WM_MOUSEMOVE.
            flags | MOUSEEVENTF_MOVE_NOCOALESCE
        } else {
            flags
        }
    }

    #[test]
    fn only_held_mouse_buttons_disable_windows_move_coalescing() {
        let mut tracker = InputStateTracker::new();
        let hover = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        let drag = hover | MOUSEEVENTF_MOVE_NOCOALESCE;
        let button = |button, pressed| InputEvent::MouseButton { button, pressed };
        tracker.apply(&InputEvent::Key {
            scancode: 4,
            pressed: true,
        });
        assert_eq!(absolute_move_flags(&tracker), hover);
        tracker.apply(&button(MouseButton::Left, true));
        assert_eq!(absolute_move_flags(&tracker), drag);
        tracker.apply(&button(MouseButton::X2, true));
        tracker.apply(&button(MouseButton::Left, false));
        assert_eq!(absolute_move_flags(&tracker), drag);
        tracker.apply(&button(MouseButton::X2, false));
        assert_eq!(absolute_move_flags(&tracker), hover);
        tracker.apply(&button(MouseButton::Right, true));
        tracker.release_all();
        assert_eq!(absolute_move_flags(&tracker), hover);
    }

    /// Windows `SendInput` keyboard/mouse/wheel injector bound to the captured monitor.
    pub struct WindowsInputInjector {
        monitor: Arc<Mutex<MonitorBounds>>,
        tracker: InputStateTracker,
        submit: fn(INPUT) -> Result<(), u32>,
        self_il: Option<WindowsIntegrityLevel>,
        last_send_zero: Option<(Instant, u32)>,
    }

    impl WindowsInputInjector {
        pub fn new_shared(monitor: Arc<Mutex<MonitorBounds>>) -> Self {
            enable_dpi_awareness();
            let self_il = current_process_integrity_level();
            match self_il {
                Some(il) if !il.is_elevated_or_higher() => {
                    info!(integrity_level = %il, "windows input injector initialized");
                    warn!(
                        integrity_level = %il,
                        "windows host is running at {} IL without admin elevation; Windows UIPI will block remote input to elevated windows (such as v2rayN or Task Manager). Re-register the logon task with -RunLevel Highest via scripts/install-win11-logon-task.ps1 or run as administrator",
                        il.short_label()
                    );
                }
                Some(il) => {
                    info!(integrity_level = %il, "windows input injector initialized (elevated)");
                }
                None => {
                    warn!("windows input injector initialized (could not determine process integrity level)");
                }
            }
            Self {
                monitor,
                tracker: InputStateTracker::new(),
                submit: submit_input,
                self_il,
                last_send_zero: None,
            }
        }

        fn send_single_input(&mut self, input: INPUT) -> Result<()> {
            if let Err(err) = (self.submit)(input) {
                self.last_send_zero = Some((Instant::now(), err));
                bail!("SendInput returned 0 (Win32 error {err}, possibly blocked by UIPI)");
            }
            self.last_send_zero = None;
            Ok(())
        }

        fn dispatch_event(&mut self, event: &InputEvent) -> Result<()> {
            match event {
                InputEvent::Key { scancode, pressed } => {
                    let Some(scan) = hid_to_win_scancode(*scancode) else {
                        bail!("unsupported Windows key");
                    };
                    let mut flags = KEYEVENTF_SCANCODE;
                    if scan.extended {
                        flags |= KEYEVENTF_EXTENDEDKEY;
                    }
                    if !*pressed {
                        flags |= KEYEVENTF_KEYUP;
                    }
                    let input = INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: scan.code,
                                dwFlags: flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    self.send_single_input(input)?;
                }
                InputEvent::MouseMoveAbs { x, y } => {
                    if !x.is_finite() || !y.is_finite() {
                        bail!("non-finite absolute mouse position");
                    }
                    let vscreen = unsafe {
                        (
                            GetSystemMetrics(SM_XVIRTUALSCREEN),
                            GetSystemMetrics(SM_YVIRTUALSCREEN),
                            GetSystemMetrics(SM_CXVIRTUALSCREEN),
                            GetSystemMetrics(SM_CYVIRTUALSCREEN),
                        )
                    };
                    let monitor = self
                        .monitor
                        .lock()
                        .map(|g| *g)
                        .unwrap_or(MonitorBounds {
                            left: vscreen.0,
                            top: vscreen.1,
                            width: vscreen.2.max(1) as u32,
                            height: vscreen.3.max(1) as u32,
                        });
                    let (dx, dy) = monitor_norm_to_virtual_abs(*x, *y, monitor, vscreen);
                    let input = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx,
                                dy,
                                mouseData: 0,
                                dwFlags: absolute_move_flags(&self.tracker),
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    self.send_single_input(input)?;
                }
                InputEvent::MouseButton { button, pressed } => {
                    let (flags, data) = match (button, *pressed) {
                        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                        (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, 1),
                        (MouseButton::X1, false) => (MOUSEEVENTF_XUP, 1),
                        (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, 2),
                        (MouseButton::X2, false) => (MOUSEEVENTF_XUP, 2),
                    };
                    let input = INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: data,
                                dwFlags: flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    };
                    self.send_single_input(input)?;
                }
                InputEvent::MouseWheel { dx, dy } => {
                    if *dy != 0 {
                        let input = INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    dx: 0,
                                    dy: 0,
                                    mouseData: dy.saturating_mul(120) as u32,
                                    dwFlags: MOUSEEVENTF_WHEEL,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        self.send_single_input(input)?;
                    }
                    if *dx != 0 {
                        let input = INPUT {
                            r#type: INPUT_MOUSE,
                            Anonymous: INPUT_0 {
                                mi: MOUSEINPUT {
                                    dx: 0,
                                    dy: 0,
                                    mouseData: dx.saturating_mul(120) as u32,
                                    dwFlags: MOUSEEVENTF_HWHEEL,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        };
                        self.send_single_input(input)?;
                    }
                }
                InputEvent::ReleaseAll => {}
            }
            Ok(())
        }
    }

    impl InputInjector for WindowsInputInjector {
        fn inject(&mut self, event: &InputEvent) -> Result<()> {
            if matches!(event, InputEvent::ReleaseAll) {
                return self.release_all();
            }
            self.dispatch_event(event)?;
            self.tracker.apply(event);
            Ok(())
        }

        fn release_all(&mut self) -> Result<()> {
            let mut first_error = None;
            for event in self.tracker.pending_releases() {
                if let Err(err) = self.inject(&event) {
                    first_error.get_or_insert(err);
                }
            }
            first_error.map_or(Ok(()), Err)
        }

        fn poll_input_block_status(&mut self) -> InputBlockStatus {
            let desktop = probe_input_desktop();
            let fg_hwnd = unsafe { GetForegroundWindow() };
            let fg = inspect_window_privilege(fg_hwnd);
            let mut cursor_pt = POINT::default();
            let under_cursor = if unsafe { GetCursorPos(&mut cursor_pt) }.is_ok() {
                let raw_hwnd = unsafe { WindowFromPoint(cursor_pt) };
                if raw_hwnd.0.is_null() {
                    None
                } else {
                    let root_hwnd = unsafe { GetAncestor(raw_hwnd, GA_ROOT) };
                    let target_hwnd = if root_hwnd.0.is_null() {
                        raw_hwnd
                    } else {
                        root_hwnd
                    };
                    if target_hwnd == fg_hwnd {
                        None
                    } else {
                        inspect_window_privilege(target_hwnd).and_then(|(pid, obs)| {
                            if fg.as_ref().is_some_and(|(fg_pid, _)| *fg_pid == pid) {
                                None
                            } else {
                                Some(obs)
                            }
                        })
                    }
                }
            } else {
                None
            };
            let recent_zero = self.last_send_zero.and_then(|(at, err)| {
                (at.elapsed() <= Duration::from_millis(SEND_INPUT_ZERO_LATCH_MS)).then_some(err)
            });
            evaluate_windows_input_block(
                self.self_il,
                &desktop,
                fg.as_ref().map(|(_, obs)| obs),
                under_cursor.as_ref(),
                recent_zero,
            )
        }
    }

    impl Drop for WindowsInputInjector {
        fn drop(&mut self) {
            if self.tracker.active_count() > 0 {
                let _ = self.release_all();
            }
        }
    }

    #[test]
    fn refused_input_keeps_only_the_releases_still_owed_to_windows() {
        let mut device = WindowsInputInjector {
            monitor: Arc::new(Mutex::new(MonitorBounds {
                left: 0,
                top: 0,
                width: 2560,
                height: 1440,
            })),
            tracker: InputStateTracker::new(),
            submit: |_| Err(0),
            self_il: None,
            last_send_zero: None,
        };
        let button = |button, pressed| InputEvent::MouseButton { button, pressed };
        assert!(device.inject(&button(MouseButton::Left, true)).is_err());
        assert_eq!(device.last_send_zero.map(|(_, code)| code), Some(0));
        assert_eq!(device.tracker.active_count(), 0);

        device.submit = |input| {
            assert_eq!(input.r#type, INPUT_MOUSE);
            if unsafe { input.Anonymous.mi.dwFlags } == MOUSEEVENTF_LEFTUP {
                Err(ERROR_ACCESS_DENIED.0)
            } else {
                Ok(())
            }
        };
        device.inject(&button(MouseButton::Left, true)).unwrap();
        device.inject(&button(MouseButton::Right, true)).unwrap();
        assert!(device.last_send_zero.is_none());
        assert!(device.inject(&button(MouseButton::Left, false)).is_err());
        assert!(device.inject(&InputEvent::ReleaseAll).is_err());
        assert_eq!(
            device.tracker.pending_releases(),
            [button(MouseButton::Left, false)]
        );
        device.submit = |_| Ok(());
        device.release_all().unwrap();
        assert_eq!(device.tracker.active_count(), 0);
    }

    fn utf16_cstr(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_DIBV5: u32 = 17;

    fn registered_png_clipboard_format() -> Option<u32> {
        static PNG_FMT: OnceLock<u32> = OnceLock::new();
        const PNG_NAME: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
        let id = *PNG_FMT.get_or_init(|| unsafe {
            RegisterClipboardFormatW(PCWSTR::from_raw(PNG_NAME.as_ptr()))
        });
        (id != 0).then_some(id)
    }

    /// Item observed on the Windows clipboard when `GetClipboardSequenceNumber()` advances.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum WinClipboardChange {
        Text(String),
        ImagePng(Vec<u8>),
        ImageBgra {
            width: u32,
            height: u32,
            bgra: Vec<u8>,
        },
    }

    /// Windows native clipboard backend supporting `CF_UNICODETEXT`, `"PNG"`, and `CF_DIB`.
    pub struct WindowsClipboard {
        last_seq: u32,
    }

    impl WindowsClipboard {
        pub fn new() -> Self {
            Self {
                last_seq: unsafe { GetClipboardSequenceNumber() },
            }
        }

        /// Writes both the registered `"PNG"` format and optional `CF_DIB` fallback in a single
        /// clipboard transaction so modern PNG apps and legacy GDI apps both paste cleanly.
        pub fn set_image_png_and_dib(&mut self, png: &[u8], dib: Option<&[u8]>) -> Result<()> {
            if !is_valid_png_header(png) {
                return Ok(());
            }
            let png_fmt = registered_png_clipboard_format();
            if png_fmt.is_none() && dib.is_none() {
                return Ok(());
            }

            let hmem_png = if png_fmt.is_some() {
                let h = unsafe { GlobalAlloc(GMEM_MOVEABLE, png.len()) }
                    .context("GlobalAlloc for clipboard PNG")?;
                let locked = unsafe { GlobalLock(h) } as *mut u8;
                if locked.is_null() {
                    unsafe {
                        let _ = GlobalFree(h);
                    }
                    return Err(anyhow!("GlobalLock returned null for clipboard PNG"));
                }
                unsafe {
                    ptr::copy_nonoverlapping(png.as_ptr(), locked, png.len());
                    let _ = GlobalUnlock(h);
                }
                Some(h)
            } else {
                None
            };

            let hmem_dib = if let Some(dib_bytes) = dib.filter(|d| !d.is_empty() && d.len() <= MAX_CF_DIB_BYTES) {
                match unsafe { GlobalAlloc(GMEM_MOVEABLE, dib_bytes.len()) } {
                    Ok(h) => {
                        let locked = unsafe { GlobalLock(h) } as *mut u8;
                        if locked.is_null() {
                            unsafe {
                                let _ = GlobalFree(h);
                            }
                            None
                        } else {
                            unsafe {
                                ptr::copy_nonoverlapping(dib_bytes.as_ptr(), locked, dib_bytes.len());
                                let _ = GlobalUnlock(h);
                            }
                            Some(h)
                        }
                    }
                    Err(err) => {
                        debug!(error = %err, "GlobalAlloc for CF_DIB fallback failed");
                        None
                    }
                }
            } else {
                None
            };

            if let Err(err) = open_clipboard_retry() {
                if let Some(h) = hmem_png {
                    unsafe {
                        let _ = GlobalFree(h);
                    }
                }
                if let Some(h) = hmem_dib {
                    unsafe {
                        let _ = GlobalFree(h);
                    }
                }
                return Err(err);
            }

            let mut any_ok = false;
            let mut last_err: Option<windows::core::Error> = None;
            unsafe {
                let _ = EmptyClipboard();
                if let (Some(fmt), Some(h)) = (png_fmt, hmem_png) {
                    match SetClipboardData(fmt, HANDLE(h.0)) {
                        Ok(_) => any_ok = true,
                        Err(err) => {
                            let _ = GlobalFree(h);
                            last_err = Some(err);
                        }
                    }
                }
                if let Some(h) = hmem_dib {
                    match SetClipboardData(CF_DIB, HANDLE(h.0)) {
                        Ok(_) => any_ok = true,
                        Err(err) => {
                            let _ = GlobalFree(h);
                            if last_err.is_none() {
                                last_err = Some(err);
                            }
                        }
                    }
                }
                let _ = CloseClipboard();
            }

            self.last_seq = unsafe { GetClipboardSequenceNumber() };
            if !any_ok {
                if let Some(err) = last_err {
                    return Err(err).context("SetClipboardData(PNG/CF_DIB) failed");
                }
            }
            Ok(())
        }

        /// Polls for any local clipboard change (preferring `"PNG"`, `CF_DIBV5`, `CF_DIB` when
        /// text is absent or merely an image URI/path, otherwise `CF_UNICODETEXT`).
        pub fn poll_local_change_item(&mut self) -> Option<WinClipboardChange> {
            let seq = unsafe { GetClipboardSequenceNumber() };
            if seq == self.last_seq {
                return None;
            }

            let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_ok();
            let png_fmt = registered_png_clipboard_format();
            let has_png = png_fmt.is_some_and(|fmt| unsafe { IsClipboardFormatAvailable(fmt) }.is_ok());
            let has_dibv5 = unsafe { IsClipboardFormatAvailable(CF_DIBV5) }.is_ok();
            let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB) }.is_ok();
            if !has_text && !has_png && !has_dibv5 && !has_dib {
                self.last_seq = seq;
                return None;
            }
            if open_clipboard_retry().is_err() {
                // Keep `self.last_seq` unchanged so the next tick retries instead of dropping this copy.
                return None;
            }
            self.last_seq = seq;

            let change = unsafe {
                let text_opt = if has_text {
                    GetClipboardData(CF_UNICODETEXT)
                        .ok()
                        .and_then(|handle| read_unicode_handle(HGLOBAL(handle.0)))
                        .filter(|s| !s.is_empty() && s.len() <= MAX_CLIPBOARD_TEXT_BYTES)
                } else {
                    None
                };

                let mut res: Option<WinClipboardChange> = None;
                if (has_png || has_dibv5 || has_dib)
                    && should_prefer_clipboard_image_over_text(text_opt.as_deref())
                {
                    if let (true, Some(fmt)) = (has_png, png_fmt) {
                        res = GetClipboardData(fmt)
                            .ok()
                            .and_then(|handle| {
                                read_hglobal_bytes(HGLOBAL(handle.0), MAX_CLIPBOARD_IMAGE_BYTES)
                            })
                            .filter(|bytes| is_valid_png_header(bytes))
                            .map(WinClipboardChange::ImagePng);
                    }
                    if res.is_none() && has_dibv5 {
                        res = GetClipboardData(CF_DIBV5)
                            .ok()
                            .and_then(|handle| {
                                read_hglobal_bytes(HGLOBAL(handle.0), MAX_CF_DIB_BYTES)
                            })
                            .and_then(|dib| cf_dib_to_bgra(&dib).ok())
                            .map(|(width, height, bgra)| WinClipboardChange::ImageBgra {
                                width,
                                height,
                                bgra,
                            });
                    }
                    if res.is_none() && has_dib {
                        res = GetClipboardData(CF_DIB)
                            .ok()
                            .and_then(|handle| {
                                read_hglobal_bytes(HGLOBAL(handle.0), MAX_CF_DIB_BYTES)
                            })
                            .and_then(|dib| cf_dib_to_bgra(&dib).ok())
                            .map(|(width, height, bgra)| WinClipboardChange::ImageBgra {
                                width,
                                height,
                                bgra,
                            });
                    }
                }
                if res.is_none() {
                    res = text_opt.map(WinClipboardChange::Text);
                }
                let _ = CloseClipboard();
                res
            };
            change
        }
    }

    impl Default for WindowsClipboard {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ClipboardBackend for WindowsClipboard {
        fn set_text(&mut self, text: &str) -> Result<()> {
            if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return Ok(());
            }
            let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = utf16.len() * size_of::<u16>();

            let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
                .context("GlobalAlloc for clipboard text")?;
            let locked = unsafe { GlobalLock(hmem) } as *mut u16;
            if locked.is_null() {
                unsafe {
                    let _ = GlobalFree(hmem);
                }
                return Err(anyhow!("GlobalLock returned null"));
            }
            unsafe {
                ptr::copy_nonoverlapping(utf16.as_ptr(), locked, utf16.len());
                let _ = GlobalUnlock(hmem);
            }

            if let Err(err) = open_clipboard_retry() {
                unsafe {
                    let _ = GlobalFree(hmem);
                }
                return Err(err);
            }

            let set_res = unsafe {
                let _ = EmptyClipboard();
                SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0))
            };
            unsafe {
                let _ = CloseClipboard();
            }
            if let Err(err) = set_res {
                unsafe {
                    let _ = GlobalFree(hmem);
                }
                return Err(err).context("SetClipboardData(CF_UNICODETEXT) failed");
            }

            self.last_seq = unsafe { GetClipboardSequenceNumber() };
            Ok(())
        }

        fn poll_local_change(&mut self) -> Option<String> {
            match self.poll_local_change_item() {
                Some(WinClipboardChange::Text(text)) => Some(text),
                _ => None,
            }
        }
    }

    fn open_clipboard_retry() -> Result<()> {
        for attempt in 0..3 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(());
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        unsafe { OpenClipboard(None) }.context("OpenClipboard failed after retries")
    }

    unsafe fn read_hglobal_bytes(hmem: HGLOBAL, max_bytes: usize) -> Option<Vec<u8>> {
        if hmem.is_invalid() {
            return None;
        }
        // SAFETY: Caller passes a valid clipboard `HGLOBAL`; we verify `byte_len <= max_bytes`
        // and non-null `GlobalLock` pointer before copying and always release with `GlobalUnlock`.
        unsafe {
            let byte_len = GlobalSize(hmem);
            if byte_len == 0 || byte_len > max_bytes {
                return None;
            }
            let ptr = GlobalLock(hmem) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let out = std::slice::from_raw_parts(ptr, byte_len).to_vec();
            let _ = GlobalUnlock(hmem);
            Some(out)
        }
    }

    unsafe fn read_unicode_handle(hmem: HGLOBAL) -> Option<String> {
        if hmem.is_invalid() {
            return None;
        }
        // SAFETY: Caller passes a `CF_UNICODETEXT` `HGLOBAL`; NUL-scan is bounded by `max_units <= byte_cap / 2`
        // so `ptr.add(len)` and `from_raw_parts` remain within the locked global buffer before `GlobalUnlock`.
        unsafe {
            let byte_cap = GlobalSize(hmem);
            if byte_cap < 2 {
                return None;
            }
            let ptr = GlobalLock(hmem) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let max_units = (byte_cap / 2).min((MAX_CLIPBOARD_TEXT_BYTES / 2) + 2);
            let mut len = 0usize;
            while len < max_units && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let decoded = String::from_utf16(slice).ok();
            let _ = GlobalUnlock(hmem);
            decoded
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    /// Swallowed key event produced by [`WindowsKeyGrabHook`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct GrabbedKeyEvent {
        pub hid: u32,
        pub pressed: bool,
    }

    struct HookThreadCtx {
        viewer_hwnd: isize,
        active: Arc<AtomicBool>,
        release_needed: Arc<AtomicBool>,
        tx: mpsc::SyncSender<GrabbedKeyEvent>,
        wake_notify: Arc<dyn Fn() + Send + Sync>,
        state: WinKeyGrabState,
    }

    thread_local! {
        static HOOK_CTX: RefCell<Option<HookThreadCtx>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn ll_keyboard_hook_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code != HC_ACTION as i32 {
            // SAFETY: Forwarding non-`HC_ACTION` hook notifications unchanged per Win32 `LowLevelKeyboardProc` contract.
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        let pressed = match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            // SAFETY: Passing through unhandled message types unchanged per Win32 hook contract.
            _ => return unsafe { CallNextHookEx(None, code, wparam, lparam) },
        };

        let kb_ptr = lparam.0 as *const KBDLLHOOKSTRUCT;
        if kb_ptr.is_null() {
            // SAFETY: `kb_ptr` is null; forward to the next hook in chain.
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        // SAFETY: For `HC_ACTION`, Win32 guarantees `lparam` points to a valid `KBDLLHOOKSTRUCT`.
        let kb = unsafe { *kb_ptr };

        let action = HOOK_CTX.with(|cell| {
            let Ok(mut slot) = cell.try_borrow_mut() else {
                return HookKeyAction::PassThrough;
            };
            let Some(ctx) = slot.as_mut() else {
                return HookKeyAction::PassThrough;
            };
            if !ctx.active.load(Ordering::Acquire) {
                return HookKeyAction::PassThrough;
            }

            // SAFETY: `GetForegroundWindow` is safe to query from the hook thread to scope grabs to the viewer HWND.
            let fg_ok = unsafe { GetForegroundWindow() }.0 as isize == ctx.viewer_hwnd;
            let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
            let alt_down = (kb.flags.0 & LLKHF_ALTDOWN.0) != 0;
            let scan = kb.scanCode as u16;
            let hid = win_kbdll_to_hid(kb.vkCode, scan, extended);

            let decision = ctx.state.handle_event(
                fg_ok,
                RawWinKeyEvent {
                    vk_code: kb.vkCode,
                    scan_code: scan,
                    alt_down,
                    pressed,
                    hid,
                },
            );

            match decision {
                HookKeyAction::SwallowAndForward { hid, pressed } => {
                    let _ = ctx.tx.try_send(GrabbedKeyEvent { hid, pressed });
                    (ctx.wake_notify)();
                }
                HookKeyAction::PassThroughAndRelease => {
                    ctx.release_needed.store(true, Ordering::Release);
                    (ctx.wake_notify)();
                }
                HookKeyAction::PassThrough | HookKeyAction::SwallowSilent => {}
            }
            decision
        });

        match action {
            HookKeyAction::SwallowAndForward { .. } | HookKeyAction::SwallowSilent => LRESULT(1),
            HookKeyAction::PassThrough | HookKeyAction::PassThroughAndRelease => {
                // SAFETY: Forwarding non-swallowed keyboard events down the Win32 hook chain.
                unsafe { CallNextHookEx(None, code, wparam, lparam) }
            }
        }
    }

    /// Foreground-scoped `WH_KEYBOARD_LL` hook running on a dedicated Win32 message-pump
    /// thread so Windows `Win`/`Super` and shell shortcuts can be intercepted cleanly while
    /// Viewer Keyboard Grab is active.
    pub struct WindowsKeyGrabHook {
        active: Arc<AtomicBool>,
        release_needed: Arc<AtomicBool>,
        rx: mpsc::Receiver<GrabbedKeyEvent>,
        thread_id: u32,
        join_handle: Option<JoinHandle<()>>,
    }

    impl WindowsKeyGrabHook {
        pub fn start(
            viewer_hwnd: isize,
            wake_notify: Arc<dyn Fn() + Send + Sync>,
        ) -> Result<Self> {
            let active = Arc::new(AtomicBool::new(true));
            let release_needed = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::sync_channel::<GrabbedKeyEvent>(256);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32>>(1);

            let active_t = Arc::clone(&active);
            let rel_t = Arc::clone(&release_needed);
            let handle = thread::Builder::new()
                .name("localdesk-win-keygrab".to_string())
                .spawn(move || {
                    let mut msg = MSG::default();
                    unsafe {
                        // Ensure the Win32 thread message queue exists before publishing thread_id
                        // so an immediate PostThreadMessageW(WM_QUIT) never fails with ERROR_INVALID_THREAD_ID.
                        let _ = PeekMessageW(&mut msg, HWND::default(), WM_USER, WM_USER, PM_NOREMOVE);
                    }

                    HOOK_CTX.with(|cell| {
                        *cell.borrow_mut() = Some(HookThreadCtx {
                            viewer_hwnd,
                            active: active_t,
                            release_needed: rel_t,
                            tx,
                            wake_notify,
                            state: WinKeyGrabState::new(),
                        });
                    });

                    let hhook = match unsafe {
                        SetWindowsHookExW(
                            WH_KEYBOARD_LL,
                            Some(ll_keyboard_hook_proc),
                            HINSTANCE::default(),
                            0,
                        )
                    } {
                        Ok(h) => h,
                        Err(err) => {
                            HOOK_CTX.with(|cell| {
                                *cell.borrow_mut() = None;
                            });
                            let _ = ready_tx.send(Err(anyhow!("SetWindowsHookExW failed: {err}")));
                            return;
                        }
                    };

                    let tid = unsafe { GetCurrentThreadId() };
                    let _ = ready_tx.send(Ok(tid));

                    unsafe {
                        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let _ = UnhookWindowsHookEx(hhook);
                    }

                    HOOK_CTX.with(|cell| {
                        *cell.borrow_mut() = None;
                    });
                })
                .context("spawn Windows key-grab thread")?;

            match ready_rx.recv() {
                Ok(Ok(thread_id)) => Ok(Self {
                    active,
                    release_needed,
                    rx,
                    thread_id,
                    join_handle: Some(handle),
                }),
                Ok(Err(err)) => {
                    let _ = handle.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = handle.join();
                    Err(anyhow!("Windows key-grab thread exited before hook setup"))
                }
            }
        }

        /// Drains pending swallowed key events and returns `true` if foreground focus left the
        /// Viewer while grabbed keys were active (requiring remote `ReleaseAll`).
        pub fn drain_events(&self, out: &mut Vec<GrabbedKeyEvent>) -> bool {
            for ev in self.rx.try_iter() {
                out.push(ev);
            }
            self.release_needed.swap(false, Ordering::AcqRel)
        }
    }

    impl Drop for WindowsKeyGrabHook {
        fn drop(&mut self) {
            self.active.store(false, Ordering::Release);
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(handle) = self.join_handle.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::{
    current_process_integrity_level, enable_dpi_awareness, inspect_windows_host_readiness,
    list_dxgi_monitors, probe_input_desktop, DxgiCapturer, GrabbedKeyEvent, WinClipboardChange,
    WindowsClipboard, WindowsInputInjector, WindowsKeyGrabHook,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_copy_skips_padding_and_rejects_short_rows() {
        let src = [1u8, 2, 3, 4, 99, 99, 99, 99, 5, 6, 7, 8];
        let mut dst = [0u8; 8];
        // SAFETY: both four-byte rows are present and separate from dst.
        unsafe {
            copy_staging_rows(src.as_ptr(), 8, 4, &mut dst).unwrap();
            assert_eq!(dst, [1, 2, 3, 4, 5, 6, 7, 8]);
            assert!(copy_staging_rows(src.as_ptr(), 3, 4, &mut dst).is_err());
        }
    }

    fn landed_pixel(
        x: f32,
        y: f32,
        mon: MonitorBounds,
        screen: (i32, i32, i32, i32),
    ) -> (i32, i32) {
        let (dx, dy) = monitor_norm_to_virtual_abs(x, y, mon, screen);
        let decode = |code, origin, size| {
            assert!((0..=65535).contains(&code));
            origin + ((i64::from(code) * i64::from(size)) >> 16) as i32
        };
        (
            decode(dx, screen.0, screen.2),
            decode(dy, screen.1, screen.3),
        )
    }

    #[test]
    fn absolute_input_lands_on_the_requested_pixel() {
        let mon = MonitorBounds {
            left: 0,
            top: 0,
            width: 2560,
            height: 1440,
        };
        let at = |x, y| landed_pixel(x, y, mon, (0, 0, 2560, 1440));
        assert_eq!(at(0.0, 0.0), (0, 0));
        assert_eq!(at(1.0, 1.0), (2559, 1439));
        assert_eq!(at(0.5, 0.5), (1280, 720));
        assert_eq!(at(612.0 / 1280.0, 370.0 / 720.0), (1224, 740));
        assert_eq!(at(0.675, 0.55), (1728, 792));
        assert_eq!(at(0.001, 0.001), (3, 1));
    }

    #[test]
    fn secondary_monitor_offset_maps_into_combined_virtual_screen() {
        // Right monitor (1920x1080) placed to the right of primary (2560x1440):
        // Virtual screen spans (0, 0, 4480, 1440).
        let mon = MonitorBounds {
            left: 2560,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let vscreen = (0, 0, 4480, 1440);
        assert_eq!(landed_pixel(0.0, 0.0, mon, vscreen), (2560, 0));
        assert_eq!(landed_pixel(1.0, 1.0, mon, vscreen), (4479, 1079));
        assert_eq!(landed_pixel(-0.1, 1.1, mon, vscreen), (2560, 1079));
    }

    #[test]
    fn absolute_input_round_trips_each_pixel_including_negative_monitor_origins() {
        for (extent, offset, span) in [
            (1, 0, 1),
            (1365, 1, 3840),
            (1920, 2560, 4480),
            (3840, 0, 7680),
            (32769, 0, 32769),
            (65535, 0, 65535),
            (65536, 0, 65536),
        ] {
            let origin = -span / 2;
            let mon = MonitorBounds {
                left: origin + offset,
                top: -offset,
                width: extent,
                height: extent,
            };
            let screen = (origin, -offset, span, span);
            for pixel in 0..extent {
                let n = pixel as f32 / extent as f32;
                assert_eq!(
                    landed_pixel(n, n, mon, screen),
                    (mon.left + pixel as i32, mon.top + pixel as i32),
                    "pixel {pixel} of {extent}, virtual size {span}"
                );
            }
        }
    }

    #[test]
    fn counterexamples_monitor_norm_to_virtual_abs_handles_nan_and_min_bounds() {
        let mon = MonitorBounds {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let (x_nan, y_nan) = monitor_norm_to_virtual_abs(
            f32::NAN,
            f32::INFINITY,
            mon,
            (0, 0, i32::MIN, i32::MIN),
        );
        assert!((0..=65535).contains(&x_nan));
        assert!((0..=65535).contains(&y_nan));
        assert_eq!(
            landed_pixel(f32::NAN, f32::INFINITY, mon, (0, 0, 1920, 1080)),
            (0, 0)
        );
        let stale = MonitorBounds {
            left: i32::MIN,
            top: i32::MAX,
            width: 0,
            height: u32::MAX,
        };
        assert_eq!(
            landed_pixel(1.0, 1.0, stale, (-1920, -720, 3840, 1440)),
            (-1920, 719)
        );
    }

    #[test]
    fn bug10_and_22_dxgi_initial_frame_gate_emits_once_and_never_clobbers_live_frame() {
        // Case 1: Initial WAIT_TIMEOUT or LastPresentTime==0 emits fallback once.
        let mut gate = DxgiInitialFrameGate::new(Some(vec![42u8; 16]));
        assert!(gate.is_pending());
        assert_eq!(gate.take_fallback_if_pending(), Some(vec![42u8; 16]));
        assert!(!gate.is_pending());
        assert_eq!(gate.take_fallback_if_pending(), None);

        // Case 2: Live DXGI frame arrives first -> drops fallback so stale frame never emits.
        let mut gate2 = DxgiInitialFrameGate::new(Some(vec![99u8; 16]));
        gate2.on_real_frame();
        assert!(!gate2.is_pending());
        assert_eq!(gate2.take_fallback_if_pending(), None);
    }

    #[test]
    fn bug14_prop_win_key_grab_state_500_random_sequences_never_leaks_held_keys() {
        use std::collections::HashSet;

        let mut rng = 0x517c_c1b7_2722_0a95u64;
        let mut next_u32 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng >> 32) as u32
        };

        let key_pool: &[(u32, Option<u32>)] = &[
            (WIN_VK_LWIN, Some(WIN_HID_LEFT_GUI)),
            (WIN_VK_RWIN, Some(WIN_HID_RIGHT_GUI)),
            (WIN_VK_RCONTROL, Some(0xE4)),
            (WIN_VK_LCONTROL, Some(0xE0)),
            (WIN_VK_LMENU, Some(0xE2)),
            (WIN_VK_TAB, Some(WIN_HID_TAB)),
            (WIN_VK_ESCAPE, Some(WIN_HID_ESCAPE)),
            (b'L' as u32, Some(0x0F)),
            (b'R' as u32, Some(0x15)),
            (b'A' as u32, Some(0x04)),
        ];

        for _seed in 0..500 {
            let mut st = WinKeyGrabState::new();
            let mut host_swallowed: HashSet<u32> = HashSet::new();

            for _step in 0..48 {
                let fg = (next_u32() % 10) != 0; // 10% chance focus leaves viewer
                let (vk, hid) = key_pool[(next_u32() as usize) % key_pool.len()];
                let pressed = (next_u32() & 1) != 0;
                let alt_down = (next_u32() & 3) == 0;
                let scan_code = if vk == WIN_VK_LCONTROL && (next_u32() % 5) == 0 {
                    WIN_ALTGR_FAKE_LCTRL_SCAN
                } else {
                    0
                };
                let action = st.handle_event(
                    fg,
                    RawWinKeyEvent {
                        vk_code: vk,
                        scan_code,
                        pressed,
                        alt_down,
                        hid,
                    },
                );
                match action {
                    HookKeyAction::PassThrough => {
                        assert_ne!(vk == WIN_VK_LWIN && fg && pressed, true);
                    }
                    HookKeyAction::PassThroughAndRelease => {
                        assert!(!fg, "PassThroughAndRelease only on focus loss");
                        assert!(!host_swallowed.is_empty());
                        host_swallowed.clear();
                    }
                    HookKeyAction::SwallowAndForward { hid: h, pressed: p } => {
                        if p {
                            assert!(
                                host_swallowed.insert(h),
                                "duplicate SwallowAndForward pressed for hid={h:#x}"
                            );
                        } else {
                            assert!(
                                host_swallowed.remove(&h),
                                "unmatched SwallowAndForward release for hid={h:#x}"
                            );
                        }
                    }
                    HookKeyAction::SwallowSilent => {
                        assert!(fg);
                        assert!(pressed);
                    }
                }
            }

            // Losing focus at the end must either cleanly release all or have nothing held.
            let end_action = st.handle_event(false, mk_ev(b'A' as u32, false, Some(0x04)));
            if host_swallowed.is_empty() {
                assert_eq!(end_action, HookKeyAction::PassThrough);
            } else {
                assert_eq!(end_action, HookKeyAction::PassThroughAndRelease);
            }
            assert!(!st.has_swallowed());
        }

        // Table overflow (>32 swallowed keys while Win is held) refuses new swallows so keys never stick.
        let mut full = WinKeyGrabState::new();
        assert_eq!(
            full.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: true
            }
        );
        for i in 0..32u32 {
            let hid = 0x04 + i;
            let vk = if i < 26 { b'A' as u32 + i } else { 0x70 + (i - 26) };
            assert_eq!(
                full.handle_event(true, mk_ev(vk, true, Some(hid))),
                HookKeyAction::SwallowAndForward { hid, pressed: true }
            );
        }
        assert_eq!(
            full.handle_event(true, mk_ev(b'Z' as u32, true, Some(0x99))),
            HookKeyAction::PassThrough
        );
    }

    fn mk_ev(vk_code: u32, pressed: bool, hid: Option<u32>) -> RawWinKeyEvent {
        RawWinKeyEvent {
            vk_code,
            scan_code: 0,
            alt_down: false,
            pressed,
            hid,
        }
    }

    #[test]
    fn win_key_grab_solo_super_and_repeat_suppression() {
        let mut s = WinKeyGrabState::new();
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: true
            }
        );
        // Auto-repeat while held is swallowed silently without spamming remote.
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowSilent
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: false
            }
        );
        // Right Win behaves identically.
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_RWIN, true, Some(WIN_HID_RIGHT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_RIGHT_GUI,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_RWIN, false, Some(WIN_HID_RIGHT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_RIGHT_GUI,
                pressed: false
            }
        );
    }

    #[test]
    fn win_key_grab_chord_fifo_both_release_orders() {
        let mut s = WinKeyGrabState::new();
        const HID_D: u32 = 0x07;
        const VK_D: u32 = b'D' as u32;

        // Order 1: Win Down -> D Down -> D Up -> Win Up
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(VK_D, true, Some(HID_D))),
            HookKeyAction::SwallowAndForward {
                hid: HID_D,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(VK_D, false, Some(HID_D))),
            HookKeyAction::SwallowAndForward {
                hid: HID_D,
                pressed: false
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: false
            }
        );

        // Order 2: Win Down -> D Down -> Win Up -> D Up (must not leave orphan SDL KeyUp or stuck D)
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(VK_D, true, Some(HID_D))),
            HookKeyAction::SwallowAndForward {
                hid: HID_D,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: false
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(VK_D, false, Some(HID_D))),
            HookKeyAction::SwallowAndForward {
                hid: HID_D,
                pressed: false
            }
        );
    }

    #[test]
    fn win_key_grab_win_shift_arrow_chord() {
        let mut s = WinKeyGrabState::new();
        const VK_LSHIFT: u32 = 0xA0;
        const HID_LSHIFT: u32 = 0xE1;
        const VK_RIGHT: u32 = 0x27;
        const HID_RIGHT: u32 = 0x4F;

        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(VK_LSHIFT, true, Some(HID_LSHIFT))),
            HookKeyAction::SwallowAndForward {
                hid: HID_LSHIFT,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(VK_RIGHT, true, Some(HID_RIGHT))),
            HookKeyAction::SwallowAndForward {
                hid: HID_RIGHT,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: false
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(VK_RIGHT, false, Some(HID_RIGHT))),
            HookKeyAction::SwallowAndForward {
                hid: HID_RIGHT,
                pressed: false
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(VK_LSHIFT, false, Some(HID_LSHIFT))),
            HookKeyAction::SwallowAndForward {
                hid: HID_LSHIFT,
                pressed: false
            }
        );
    }

    #[test]
    fn win_key_grab_preserves_rctrl_escape_and_pregrab_release() {
        let mut s = WinKeyGrabState::new();
        // Releasing LWin that was pressed before grab started passes through cleanly.
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, false, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::PassThrough
        );

        // RCtrl ALWAYS passes through even while LWin is held so 2xRCtrl can escape.
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_RCONTROL, true, Some(0xE4))),
            HookKeyAction::PassThrough
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_RCONTROL, false, Some(0xE4))),
            HookKeyAction::PassThrough
        );

        // AltGr synthetic LCtrl (scanCode 0x21D) also always passes through.
        assert_eq!(
            s.handle_event(
                true,
                RawWinKeyEvent {
                    vk_code: WIN_VK_LCONTROL,
                    scan_code: WIN_ALTGR_FAKE_LCTRL_SCAN,
                    alt_down: false,
                    pressed: true,
                    hid: Some(0xE0),
                }
            ),
            HookKeyAction::PassThrough
        );
    }

    #[test]
    fn win_key_grab_shell_shortcuts_and_foreground_loss() {
        let mut s = WinKeyGrabState::new();

        // Alt+Tab swallowed & forwarded.
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LMENU, true, Some(0xE2))),
            HookKeyAction::PassThrough
        );
        assert_eq!(
            s.handle_event(
                true,
                RawWinKeyEvent {
                    vk_code: WIN_VK_TAB,
                    scan_code: 0x0F,
                    alt_down: true,
                    pressed: true,
                    hid: Some(WIN_HID_TAB),
                }
            ),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_TAB,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_TAB, false, Some(WIN_HID_TAB))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_TAB,
                pressed: false
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LMENU, false, Some(0xE2))),
            HookKeyAction::PassThrough
        );

        // Ctrl+Esc swallowed & forwarded.
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LCONTROL, true, Some(0xE0))),
            HookKeyAction::PassThrough
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_ESCAPE, true, Some(WIN_HID_ESCAPE))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_ESCAPE,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_ESCAPE, false, Some(WIN_HID_ESCAPE))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_ESCAPE,
                pressed: false
            }
        );

        // Foreground loss while Win is held triggers PassThroughAndRelease and resets state.
        assert_eq!(
            s.handle_event(true, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::SwallowAndForward {
                hid: WIN_HID_LEFT_GUI,
                pressed: true
            }
        );
        assert_eq!(
            s.handle_event(false, mk_ev(b'L' as u32, true, Some(0x0F))),
            HookKeyAction::PassThroughAndRelease
        );
        // Subsequent non-foreground event sees clean reset state.
        assert_eq!(
            s.handle_event(false, mk_ev(WIN_VK_LWIN, true, Some(WIN_HID_LEFT_GUI))),
            HookKeyAction::PassThrough
        );
    }

    #[test]
    fn shared_monitor_bounds_update_remaps_normalized_coordinates() {
        let shared = std::sync::Arc::new(std::sync::Mutex::new(MonitorBounds {
            left: 0,
            top: 0,
            width: 2560,
            height: 1440,
        }));
        let mon_before = *shared.lock().unwrap();
        assert_eq!(
            landed_pixel(1.0, 1.0, mon_before, (0, 0, 2560, 1440)),
            (2559, 1439)
        );
        *shared.lock().unwrap() = MonitorBounds {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let mon_after = *shared.lock().unwrap();
        assert_eq!(
            landed_pixel(1.0, 1.0, mon_after, (0, 0, 1920, 1080)),
            (1919, 1079)
        );
        assert_eq!(
            landed_pixel(1.0, 0.5, mon_after, (0, 0, 3840, 1080)),
            (1919, 540)
        );
    }

    #[test]
    fn pointer_shape_to_cursor_bitmap_converts_color_masked_and_monochrome() {
        let color = PointerShape {
            kind: PointerShapeKind::Color,
            width: 2,
            height: 1,
            pitch: 8,
            hotspot_x: 1,
            hotspot_y: 0,
            data: vec![10, 20, 30, 255, 40, 50, 60, 128], // BGRA
        };
        let bmp = pointer_shape_to_rgba(&color).expect("color cursor");
        assert_eq!(bmp.rgba, vec![30, 20, 10, 255, 60, 50, 40, 128]);
        assert_eq!(bmp.hotspot_x, 1);

        let masked = PointerShape {
            kind: PointerShapeKind::MaskedColor,
            width: 3,
            height: 1,
            pitch: 12,
            hotspot_x: 0,
            hotspot_y: 0,
            data: vec![
                1, 2, 3, 0, // opaque BGR -> RGBA
                0, 0, 0, 255, // transparent XOR
                10, 20, 30, 255, // inverted non-zero XOR
            ],
        };
        let mbmp = pointer_shape_to_rgba(&masked).expect("masked color cursor");
        assert_eq!(
            mbmp.rgba,
            vec![3, 2, 1, 255, 0, 0, 0, 0, 30 ^ 0xff, 20 ^ 0xff, 10 ^ 0xff, 255]
        );

        // 3x1 monochrome cursor: (0,0)=AND=1,XOR=0 (transparent); (1,0)=AND=1,XOR=1 (XOR black);
        // (2,0)=AND=0,XOR=1 (opaque white). (0,0) gets halo (255,255,255,220).
        let mono = PointerShape {
            kind: PointerShapeKind::Monochrome,
            width: 3,
            height: 2,
            pitch: 1,
            hotspot_x: 1,
            hotspot_y: 0,
            data: vec![0b1100_0000, 0b0110_0000],
        };
        let mono_bmp = pointer_shape_to_rgba(&mono).expect("mono cursor");
        assert_eq!(
            mono_bmp.rgba,
            vec![255, 255, 255, 220, 0, 0, 0, 255, 255, 255, 255, 255]
        );
    }

    #[test]
    fn select_monitor_index_handles_primary_numeric_name_and_errors() {
        let empty: Vec<MonitorInfo> = Vec::new();
        assert!(select_monitor_index(&empty, None).is_err());

        let monitors = vec![
            MonitorInfo {
                index: 0,
                name: "\\\\.\\DISPLAY1".to_string(),
                adapter_name: "NVIDIA GeForce RTX 4070 Ti SUPER".to_string(),
                bounds: MonitorBounds {
                    left: 1920,
                    top: 0,
                    width: 2560,
                    height: 1440,
                },
                is_primary: false,
            },
            MonitorInfo {
                index: 1,
                name: "\\\\.\\DISPLAY2".to_string(),
                adapter_name: "NVIDIA GeForce RTX 4070 Ti SUPER".to_string(),
                bounds: MonitorBounds {
                    left: 0,
                    top: 0,
                    width: 1920,
                    height: 1080,
                },
                is_primary: true,
            },
        ];

        assert_eq!(select_monitor_index(&monitors, None).unwrap(), 1);
        assert_eq!(select_monitor_index(&monitors, Some("primary")).unwrap(), 1);
        assert_eq!(select_monitor_index(&monitors, Some("0")).unwrap(), 0);
        assert_eq!(select_monitor_index(&monitors, Some("display1")).unwrap(), 0);
        assert_eq!(select_monitor_index(&monitors, Some("\\\\.\\DISPLAY2")).unwrap(), 1);
        assert!(select_monitor_index(&monitors, Some("5")).is_err());
        assert!(select_monitor_index(&monitors, Some("DISPLAY9")).is_err());

        // Without any primary monitor, falls back to largest area.
        let no_primary = vec![
            MonitorInfo {
                is_primary: false,
                ..monitors[1].clone()
            },
            monitors[0].clone(),
        ];
        assert_eq!(select_monitor_index(&no_primary, None).unwrap(), 1);
    }

    #[test]
    fn cf_dib_roundtrip_handles_32bpp_24bpp_top_down_bitfields_and_invalid_inputs() {
        // 32bpp bottom-up roundtrip preserving non-zero alpha
        let w = 3u32;
        let h = 2u32;
        let bgra = vec![
            1, 2, 3, 255, 4, 5, 6, 128, 7, 8, 9, 64,
            10, 11, 12, 200, 13, 14, 15, 255, 16, 17, 18, 90,
        ];
        let dib = bgra_to_cf_dib(w, h, &bgra).expect("encode bgra to cf_dib");
        let (dw, dh, decoded) = cf_dib_to_bgra(&dib).expect("decode cf_dib");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, bgra);

        // 32bpp all-zero alpha (BGRX GDI screenshot) promotes alpha to 255
        let bgrx = vec![10, 20, 30, 0, 40, 50, 60, 0];
        let dib_bgrx = bgra_to_cf_dib(2, 1, &bgrx).unwrap();
        let (_, _, dec_bgrx) = cf_dib_to_bgra(&dib_bgrx).unwrap();
        assert_eq!(dec_bgrx, vec![10, 20, 30, 255, 40, 50, 60, 255]);

        // 24bpp top-down with DWORD row padding (width=1 -> 3 bytes + 1 pad = 4 stride)
        let mut dib24 = Vec::new();
        dib24.extend_from_slice(&40u32.to_le_bytes());
        dib24.extend_from_slice(&1i32.to_le_bytes());
        dib24.extend_from_slice(&(-2i32).to_le_bytes()); // top-down
        dib24.extend_from_slice(&1u16.to_le_bytes());
        dib24.extend_from_slice(&24u16.to_le_bytes());
        dib24.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        dib24.extend_from_slice(&[0u8; 20]);
        dib24.extend_from_slice(&[11, 22, 33, 0x99]); // row 0 + pad
        dib24.extend_from_slice(&[44, 55, 66, 0x88]); // row 1 + pad
        let (w24, h24, dec24) = cf_dib_to_bgra(&dib24).unwrap();
        assert_eq!((w24, h24), (1, 2));
        assert_eq!(dec24, vec![11, 22, 33, 255, 44, 55, 66, 255]);

        // 32bpp BI_BITFIELDS (RGBA mask order in 40-byte header + 12-byte masks)
        let mut dib_bf = Vec::new();
        dib_bf.extend_from_slice(&40u32.to_le_bytes());
        dib_bf.extend_from_slice(&1i32.to_le_bytes());
        dib_bf.extend_from_slice(&(-1i32).to_le_bytes());
        dib_bf.extend_from_slice(&1u16.to_le_bytes());
        dib_bf.extend_from_slice(&32u16.to_le_bytes());
        dib_bf.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dib_bf.extend_from_slice(&[0u8; 20]);
        dib_bf.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // R mask
        dib_bf.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G mask
        dib_bf.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // B mask
        dib_bf.extend_from_slice(&[200, 150, 100, 0]); // R=200, G=150, B=100 in memory
        let (wbf, hbf, dec_bf) = cf_dib_to_bgra(&dib_bf).unwrap();
        assert_eq!((wbf, hbf), (1, 1));
        assert_eq!(dec_bf, vec![100, 150, 200, 255]);

        // Truncated / overflow / unsupported rejections
        assert!(cf_dib_to_bgra(&[]).is_err());
        assert!(cf_dib_to_bgra(&dib[..dib.len() - 1]).is_err());
        assert!(bgra_to_cf_dib(0, 1, &[]).is_err());
        assert!(bgra_to_cf_dib(2, 2, &[0u8; 4]).is_err());
    }

    #[test]
    fn cf_dibv5_bitmapv5header_decodes_cleanly() {
        // 124-byte BITMAPV5HEADER with 32bpp BI_BITFIELDS (BGRA masks)
        let mut v5 = vec![0u8; 124];
        v5[0..4].copy_from_slice(&124u32.to_le_bytes()); // bV5Size
        v5[4..8].copy_from_slice(&2i32.to_le_bytes()); // width
        v5[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // top-down height = 1
        v5[12..14].copy_from_slice(&1u16.to_le_bytes()); // planes
        v5[14..16].copy_from_slice(&32u16.to_le_bytes()); // bpp
        v5[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        v5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        v5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        v5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        v5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // A
        v5.extend_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
        let (w, h, bgra) = cf_dib_to_bgra(&v5).expect("decode 124-byte CF_DIBV5");
        assert_eq!((w, h), (2, 1));
        assert_eq!(bgra, vec![10, 20, 30, 255, 40, 50, 60, 128]);
    }

    #[test]
    fn parse_d3d11_zerocopy_env_defaults_on_and_disables_explicit_false_values() {
        assert!(parse_d3d11_zerocopy_env(None));
        assert!(parse_d3d11_zerocopy_env(Some("1")));
        assert!(parse_d3d11_zerocopy_env(Some("true")));
        assert!(!parse_d3d11_zerocopy_env(Some("0")));
        assert!(!parse_d3d11_zerocopy_env(Some(" false ")));
        assert!(!parse_d3d11_zerocopy_env(Some("OFF")));
        assert!(!parse_d3d11_zerocopy_env(Some("No")));
    }

    #[test]
    fn prop_cf_dib_and_pointer_shape_adversarial_500_seeds() {
        let mut rng: u64 = 0xCAFE_BABE_1122_3344;
        let mut next_u64 = || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        for seed in 0..500 {
            if seed < 200 {
                let w = ((next_u64() % 96) + 1) as u32;
                let h = ((next_u64() % 96) + 1) as u32;
                let zero_alpha = seed % 3 == 0;
                let mut bgra = vec![0u8; (w * h * 4) as usize];
                for chunk in bgra.chunks_exact_mut(4) {
                    let px = next_u64();
                    chunk[0] = (px & 0xFF) as u8;
                    chunk[1] = ((px >> 8) & 0xFF) as u8;
                    chunk[2] = ((px >> 16) & 0xFF) as u8;
                    chunk[3] = if zero_alpha { 0 } else { ((px >> 24) & 0xFF) as u8 };
                }
                let any_nonzero_alpha = bgra.chunks_exact(4).any(|px| px[3] != 0);
                let dib = bgra_to_cf_dib(w, h, &bgra).expect("valid bgra_to_cf_dib");
                let (rw, rh, dec) = cf_dib_to_bgra(&dib).expect("roundtrip cf_dib_to_bgra");
                assert_eq!((rw, rh), (w, h));
                for (src, dst) in bgra.chunks_exact(4).zip(dec.chunks_exact(4)) {
                    assert_eq!(dst[0], src[0]);
                    assert_eq!(dst[1], src[1]);
                    assert_eq!(dst[2], src[2]);
                    let expected_a = if any_nonzero_alpha { src[3] } else { 255 };
                    assert_eq!(dst[3], expected_a);
                }
            } else {
                // Adversarial / truncated / malformed DIB buffers must never panic.
                let mut garbage = vec![0u8; (next_u64() % 128) as usize];
                for b in &mut garbage {
                    *b = (next_u64() & 0xFF) as u8;
                }
                if garbage.len() >= 16 && seed % 2 == 0 {
                    // Inject huge dimensions to exercise integer-overflow checks.
                    let header_size = 40u32;
                    garbage[0..4].copy_from_slice(&header_size.to_le_bytes());
                    garbage[4..8].copy_from_slice(&0x7FFF_FFFFi32.to_le_bytes());
                    garbage[8..12].copy_from_slice(&0x7FFF_FFFFi32.to_le_bytes());
                }
                let _ = cf_dib_to_bgra(&garbage);
            }

            // Adversarial & valid PointerShape conversion tests.
            let kind = match next_u64() % 3 {
                0 => PointerShapeKind::Monochrome,
                1 => PointerShapeKind::Color,
                _ => PointerShapeKind::MaskedColor,
            };
            let w = match next_u64() % 6 {
                0 => 0,
                1 => 257,
                _ => ((next_u64() % 64) + 1) as u32,
            };
            let cursor_h = match next_u64() % 6 {
                0 => 0,
                1 => 257,
                _ => ((next_u64() % 64) + 1) as u32,
            };
            let raw_h = if kind == PointerShapeKind::Monochrome {
                cursor_h * 2
            } else {
                cursor_h
            };
            let min_pitch = if kind == PointerShapeKind::Monochrome {
                w.div_ceil(8)
            } else {
                w * 4
            };
            let pitch = match next_u64() % 5 {
                0 => 0,
                1 => min_pitch.saturating_sub(1),
                _ => min_pitch + (next_u64() % 32) as u32,
            };
            let expected_rows = if kind == PointerShapeKind::Monochrome {
                cursor_h * 2
            } else {
                cursor_h
            };
            let full_len = (pitch as usize).saturating_mul(expected_rows as usize);
            let actual_len = if next_u64() % 4 == 0 && full_len > 0 {
                full_len - 1
            } else {
                full_len
            };
            let mut data = vec![0u8; actual_len];
            for b in &mut data {
                *b = (next_u64() & 0xFF) as u8;
            }
            let shape = PointerShape {
                kind,
                width: w,
                height: raw_h,
                pitch,
                hotspot_x: (next_u64() as i64 - i32::MAX as i64 / 2) as i32,
                hotspot_y: (next_u64() as i64 - i32::MAX as i64 / 2) as i32,
                data,
            };
            let out = pointer_shape_to_rgba(&shape);
            if w > 0
                && w <= 256
                && cursor_h > 0
                && cursor_h <= 256
                && pitch >= min_pitch
                && pitch > 0
                && actual_len >= full_len
            {
                let bmp = out.expect("valid pointer shape must convert");
                assert_eq!((bmp.width, bmp.height), (w, cursor_h));
                assert_eq!(bmp.rgba.len(), (w * cursor_h * 4) as usize);
                assert!((0..w as i32).contains(&bmp.hotspot_x));
                assert!((0..cursor_h as i32).contains(&bmp.hotspot_y));
            } else {
                assert!(out.is_none());
            }
        }
    }

    #[test]
    fn uipi_classifier_covers_il_cursor_secure_desktop_and_fallback() {
        let fg_v2ray = WindowPrivilegeObservation {
            process_name: Some("v2rayN.exe".to_string()),
            privilege: TargetProcessPrivilege::Known(WindowsIntegrityLevel::HIGH),
        };
        let fg_term = WindowPrivilegeObservation {
            process_name: Some("WindowsTerminal.exe".to_string()),
            privilege: TargetProcessPrivilege::Known(WindowsIntegrityLevel::MEDIUM),
        };

        // 1. Medium Host vs High v2rayN foreground -> UIPI blocked
        let res = evaluate_windows_input_block(
            Some(WindowsIntegrityLevel::MEDIUM),
            &InputDesktopProbe::DefaultDesktop,
            Some(&fg_v2ray),
            None,
            None,
        );
        assert!(res.blocked);
        assert_eq!(res.reason, "UIPI: v2rayN.exe (High IL) > Host (Medium IL)");

        // 2. High Host vs High v2rayN foreground -> allowed
        let res = evaluate_windows_input_block(
            Some(WindowsIntegrityLevel::HIGH),
            &InputDesktopProbe::DefaultDesktop,
            Some(&fg_v2ray),
            None,
            None,
        );
        assert!(!res.blocked);
        assert!(res.reason.is_empty());

        // 3. High Host vs AccessDenied target (e.g. System/Protected process) -> UIPI blocked
        let fg_sys = WindowPrivilegeObservation {
            process_name: None,
            privilege: TargetProcessPrivilege::AccessDenied,
        };
        let res = evaluate_windows_input_block(
            Some(WindowsIntegrityLevel::HIGH),
            &InputDesktopProbe::DefaultDesktop,
            Some(&fg_sys),
            None,
            None,
        );
        assert!(res.blocked);
        assert_eq!(res.reason, "UIPI: elevated app (higher IL) > Host (High IL)");

        // 4. Medium foreground, High window under cursor -> UIPI blocked
        let res = evaluate_windows_input_block(
            Some(WindowsIntegrityLevel::MEDIUM),
            &InputDesktopProbe::DefaultDesktop,
            Some(&fg_term),
            Some(&fg_v2ray),
            None,
        );
        assert!(res.blocked);
        assert_eq!(res.reason, "UIPI: v2rayN.exe (High IL) > Host (Medium IL)");

        // 5. Secure Desktop AccessDenied / Winlogon takes priority
        let res = evaluate_windows_input_block(
            Some(WindowsIntegrityLevel::HIGH),
            &InputDesktopProbe::AccessDenied,
            Some(&fg_term),
            None,
            None,
        );
        assert!(res.blocked);
        assert_eq!(res.reason, "Secure Desktop (UAC/Winlogon) blocks input");

        let res = evaluate_windows_input_block(
            Some(WindowsIntegrityLevel::HIGH),
            &InputDesktopProbe::NonDefaultDesktop("Winlogon".to_string()),
            Some(&fg_term),
            None,
            None,
        );
        assert!(res.blocked);
        assert_eq!(res.reason, "Secure Desktop (Winlogon) blocks input");

        // 6. SendInput == 0 fallback when IL looks clear
        let res = evaluate_windows_input_block(
            Some(WindowsIntegrityLevel::MEDIUM),
            &InputDesktopProbe::DefaultDesktop,
            Some(&fg_term),
            None,
            Some(5),
        );
        assert!(res.blocked);
        assert_eq!(res.reason, "SendInput blocked by Windows (err=5)");

        // 7. Non-ASCII process name sanitization stays printable ASCII
        let non_ascii = WindowPrivilegeObservation {
            process_name: Some("工具箱\n.exe".to_string()),
            privilege: TargetProcessPrivilege::Known(WindowsIntegrityLevel::HIGH),
        };
        let res = evaluate_windows_input_block(
            Some(WindowsIntegrityLevel::MEDIUM),
            &InputDesktopProbe::DefaultDesktop,
            Some(&non_ascii),
            None,
            None,
        );
        assert!(res.blocked);
        assert!(res.reason.chars().all(|c| c.is_ascii() && !c.is_ascii_control()));
        assert_eq!(res.reason, "UIPI: ?.exe (High IL) > Host (Medium IL)");
    }
}
