//! Monitor selection, absolute coordinate mapping and DXGI first-frame policy.

use anyhow::Result;
use localdesk_core::input_pixel;

#[cfg(any(target_os = "windows", test))]
pub(super) fn parse_d3d11_zerocopy_env(val: Option<&str>) -> bool {
    let Some(raw) = val else {
        return true;
    };
    !matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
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
