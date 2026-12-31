//! Shared application and notification icon in a 108-unit coordinate system.

pub const DESKTOP_APP_ID: &str = "localdesk-desktop";

#[cfg(target_os = "linux")]
pub const VIEWER_WMCLASS_KEYS: [&str; 2] = ["SDL_VIDEO_X11_WMCLASS", "SDL_VIDEO_WAYLAND_WMCLASS"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraySurface {
    DarkTaskbar,
    LightTaskbar,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayHostStatus {
    Stopped,
    Running,
    Connected,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayIconVariant {
    pub surface: TraySurface,
    pub status: TrayHostStatus,
}

pub fn render_app_icon(size: u32) -> Vec<u8> {
    render(size, None)
}
pub fn render_tray_icon(size: u32, variant: TrayIconVariant) -> Vec<u8> {
    render(size, Some(variant))
}

fn sample(x: f32, y: f32, tray: Option<TrayIconVariant>) -> Option<[u8; 3]> {
    let base = [16, 22, 30];
    let mint = [116, 229, 196];
    let white = [237, 244, 250];
    let edge = (x - x.clamp(23., 85.)).hypot(y - y.clamp(23., 85.));
    if let Some(v) = tray {
        let border = if v.surface == TraySurface::DarkTaskbar {
            white
        } else {
            [8, 56, 96]
        };
        let r = (x - 86.).hypot(y - 86.);
        if v.status != TrayHostStatus::Stopped && r <= 22. {
            return Some(if r > 18. {
                base
            } else if v.status == TrayHostStatus::Running {
                [17, 231, 128]
            } else if (7.0..12.0).contains(&r) {
                base
            } else {
                [64, 232, 255]
            });
        }
        if edge > 17. && edge <= 23. {
            return Some(border);
        }
    }
    if edge > 23. {
        return None;
    }
    let screen = (16.0..92.).contains(&x) && (22.0..75.).contains(&y);
    let inner = (23.0..85.).contains(&x) && (29.0..68.).contains(&y);
    let stand = (50.0..58.).contains(&x) && (74.0..83.).contains(&y)
        || (34.0..74.).contains(&x) && (82.0..89.).contains(&y);
    if screen && !inner || stand {
        return Some(mint);
    }
    let points = [
        (43., 36.),
        (70., 49.),
        (58., 52.),
        (66., 63.),
        (60., 67.),
        (52., 55.),
        (44., 63.),
        (43., 36.),
    ];
    let mut inside = false;
    for edge in points.windows(2) {
        let (a, b) = edge[0];
        let (c, d) = edge[1];
        if (b > y) != (d > y) && x < a + (y - b) * (c - a) / (d - b) {
            inside = !inside
        }
    }
    Some(if inside { white } else { base })
}

fn render(size: u32, variant: Option<TrayIconVariant>) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    let scale = 108. / (size as f32 * 4.);
    for y in 0..size {
        for x in 0..size {
            let mut sum = [0u32; 3];
            let mut count = 0;
            for j in 0..4 {
                for i in 0..4 {
                    let coord = |v: u32| (v as f32 + 0.5) * scale;
                    if let Some(rgb) = sample(coord(x * 4 + i), coord(y * 4 + j), variant) {
                        for c in 0..3 {
                            sum[c] += rgb[c] as u32
                        }
                        count += 1;
                    }
                }
            }
            pixels.extend(sum.map(|s| (s / count.max(1)) as u8));
            pixels.push(((count * 255 + 8) / 16) as u8);
        }
    }
    pixels
}

#[test]
fn tray_variants_are_distinct_and_antialiased() {
    for size in [16, 24, 32, 48, 64] {
        let mut unique = std::collections::HashSet::new();
        let mut check = |pixels: Vec<u8>| {
            assert_eq!(pixels.len(), (size * size * 4) as usize);
            assert!(pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| (1..255).contains(&p[3])));
            assert!(unique.insert(pixels));
        };
        check(render_app_icon(size));
        for surface in [TraySurface::DarkTaskbar, TraySurface::LightTaskbar] {
            for status in [
                TrayHostStatus::Stopped,
                TrayHostStatus::Running,
                TrayHostStatus::Connected,
            ] {
                check(render_tray_icon(size, TrayIconVariant { surface, status }));
            }
        }
    }
}
