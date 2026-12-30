//! Shared viewport, cursor and HUD geometry.

use sdl2::rect::Rect;

/// Top-aligned toolbar fitted inside the drawable, preserving its aspect ratio.
pub fn compute_toolbar_rect(dw: u32, dh: u32, bw: u32, bh: u32) -> (i32, i32, u32, u32) {
    if dw == 0 || dh == 0 || bw == 0 || bh == 0 {
        return (0, 0, 0, 0);
    }
    let scale = (dw as f64 / bw as f64).min(dh as f64 / bh as f64).min(1.);
    let w = ((bw as f64 * scale).round() as u32).clamp(1, dw);
    let h = ((bh as f64 * scale).round() as u32).clamp(1, dh);
    (((dw - w) / 2) as i32, 0, w, h)
}

/// Keep outside positions signed, including the pixel just beyond a window edge.
pub fn window_pos_to_drawable(
    x: i32,
    y: i32,
    logical: (u32, u32),
    drawable: (u32, u32),
) -> (i32, i32) {
    fn map(p: i32, extent: u32, out: u32) -> i32 {
        let scaled = (i64::from(p) * i64::from(out)).div_euclid(i64::from(extent.max(1)));
        scaled.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
    if logical.0 == 0 || logical.1 == 0 || drawable.0 == 0 || drawable.1 == 0 {
        return (0, 0);
    }
    (map(x, logical.0, drawable.0), map(y, logical.1, drawable.1))
}

/// Computes the aspect-ratio-preserving centered viewport `(x, y, w, h)` inside a window.
pub(crate) fn compute_viewport_rect(
    win_w: u32,
    win_h: u32,
    stream_w: u32,
    stream_h: u32,
) -> (i32, i32, u32, u32) {
    if win_w == 0 || win_h == 0 || stream_w == 0 || stream_h == 0 {
        return (0, 0, win_w.max(1), win_h.max(1));
    }
    let scale = (win_w as f64 / stream_w as f64).min(win_h as f64 / stream_h as f64);
    let vp_w = ((stream_w as f64 * scale).round() as u32).clamp(1, win_w);
    let vp_h = ((stream_h as f64 * scale).round() as u32).clamp(1, win_h);
    let vp_x = ((win_w - vp_w) / 2) as i32;
    let vp_y = ((win_h - vp_h) / 2) as i32;
    (vp_x, vp_y, vp_w, vp_h)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OverlayPosition {
    Predicted(f32, f32),
    Reported(f32, f32),
}

impl OverlayPosition {
    pub(super) fn resolve(
        use_local_prediction: bool,
        local_pos: Option<(f32, f32)>,
        remote_pos: Option<(f32, f32)>,
    ) -> Option<Self> {
        if let Some((x, y)) = local_pos.filter(|_| use_local_prediction) {
            return Some(Self::Predicted(x, y));
        }
        remote_pos.map(|(x, y)| Self::Reported(x, y))
    }

    pub(super) fn in_viewport(
        self,
        frame: (u32, u32),
        viewport: (i32, i32, u32, u32),
    ) -> (i32, i32) {
        // Cursor reports use pixel / (extent - 1), input uses pixel / extent.
        // Recover the source pixel before scaling into the output viewport.
        let reported = |n: f32, extent: u32| {
            let n = if n.is_finite() { n.clamp(0.0, 1.0) } else { 0.0 };
            (n * extent.saturating_sub(1) as f32).round() / extent.max(1) as f32
        };
        let (x, y) = match self {
            Self::Predicted(x, y) => (x, y),
            Self::Reported(x, y) => (reported(x, frame.0), reported(y, frame.1)),
        };
        let (vx, vy, vw, vh) = viewport;
        let project = |origin: i32, n: f32, size| {
            (i64::from(origin) + i64::from(localdesk_core::input_pixel(n, size)))
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
        };
        (project(vx, x, vw), project(vy, y, vh))
    }

    pub(crate) fn cursor_rect(
        self,
        frame: (u32, u32),
        viewport: (i32, i32, u32, u32),
        shape: (u32, u32),
        hotspot: (i32, i32),
    ) -> Rect {
        let (cx, cy) = self.in_viewport(frame, viewport);
        let scale_x = |px: f64| (px * f64::from(viewport.2) / f64::from(frame.0.max(1))).round();
        let scale_y = |px: f64| (px * f64::from(viewport.3) / f64::from(frame.1.max(1))).round();
        Rect::new(
            cx.saturating_sub(scale_x(f64::from(hotspot.0)) as i32),
            cy.saturating_sub(scale_y(f64::from(hotspot.1)) as i32),
            scale_x(f64::from(shape.0)) as u32,
            scale_y(f64::from(shape.1)) as u32,
        )
    }
}

/// Computes top-left placement `(x, y, dst_w, dst_h)` for an OSD texture of size `(osd_w, osd_h)`.
/// Keeps 1:1 native scale whenever it fits inside `(drawable_w - 2*margin, drawable_h - 2*margin)`,
/// and proportionally downscales only when the window is smaller than the panel.
pub fn compute_osd_rect(
    drawable_w: u32,
    drawable_h: u32,
    osd_w: u32,
    osd_h: u32,
) -> (i32, i32, u32, u32) {
    let dw = drawable_w.max(1);
    let dh = drawable_h.max(1);
    let ow = osd_w.max(1);
    let oh = osd_h.max(1);

    let margin = (dw.min(dh) / 40).clamp(6, 16);
    let avail_w = dw.saturating_sub(margin.saturating_mul(2)).max(1);
    let avail_h = dh.saturating_sub(margin.saturating_mul(2)).max(1);

    let (dst_w, dst_h) = if ow <= avail_w && oh <= avail_h {
        (ow, oh)
    } else {
        let sx = avail_w as f32 / ow as f32;
        let sy = avail_h as f32 / oh as f32;
        let scale = sx.min(sy);
        (
            ((ow as f32 * scale).floor() as u32).clamp(1, avail_w),
            ((oh as f32 * scale).floor() as u32).clamp(1, avail_h),
        )
    };

    let x = margin.min(dw.saturating_sub(dst_w)) as i32;
    let y = margin.min(dh.saturating_sub(dst_h)) as i32;
    (x, y, dst_w, dst_h)
}

#[test]
fn toolbar_geometry_fits_and_centers() {
    assert_eq!(compute_toolbar_rect(1920, 1080, 520, 34), (700, 0, 520, 34));
    assert_eq!(compute_toolbar_rect(260, 300, 520, 34), (0, 0, 260, 17));
    assert_eq!(compute_toolbar_rect(1920, 17, 520, 34), (830, 0, 260, 17));
    assert_eq!(compute_toolbar_rect(0, 100, 520, 34), (0, 0, 0, 0));
    assert_eq!(compute_toolbar_rect(1, 1, 0, 34), (0, 0, 0, 0));
    assert_eq!(compute_toolbar_rect(u32::MAX, 1, 1, 1), (i32::MAX, 0, 1, 1));
}

#[test]
fn toolbar_logical_pixels_map_to_drawable() {
    let d = (1920, 1080);
    for (size, x, y) in [(d, 900, 30), ((1280, 720), 600, 20), ((960, 540), 450, 15)] {
        assert_eq!(window_pos_to_drawable(x, y, size, d), (900, 30));
    }
    assert_eq!(
        window_pos_to_drawable(-1, -1, (100, 100), (50, 50)),
        (-1, -1)
    );
    assert_eq!(window_pos_to_drawable(1, 1, (0, 0), d), (0, 0));
    assert_eq!(
        window_pos_to_drawable(i32::MAX, 0, (1, 1), (u32::MAX, 1)),
        (i32::MAX, 0)
    );
}

#[cfg(test)]
#[test]
fn ce_overlay_saturation() {
    let p = OverlayPosition::Reported(1e30, 1e30);
    assert_eq!(p.in_viewport((u32::MAX,u32::MAX), (0,i32::MAX,1920,100)), (1919,i32::MAX));
}

#[cfg(test)]
#[test]
fn pbt_geometry() {
    crate::pbt::check(|c| {
        let (w, h, a, b) = (
            c.at(0) as u32,
            c.at(1) as u32,
            c.at(2) as u32,
            c.at(3) as u32,
        );
        let vp = compute_viewport_rect(w, h, a, b);
        for (x, y, r, s) in [
            vp,
            compute_toolbar_rect(w, h, a, b),
            compute_osd_rect(w, h, a, b),
        ] {
            assert!(x >= 0 && y >= 0 && r <= w.max(1) - x as u32 && s <= h.max(1) - y as u32);
        }
        let (x, y) = (c.at(4) as i32, c.at(5) as i32);
        let mapped = window_pos_to_drawable(x, y, (w, h), (w, h));
        assert_eq!(mapped, if w == 0 || h == 0 { (0, 0) } else { (x, y) });
        let pos = Some((c.float(6), c.float(7)));
        for predicted in [true, false] {
            let overlay = OverlayPosition::resolve(predicted, pos, pos).unwrap();
            let (cx, cy) = overlay.in_viewport((a, b), vp);
            assert!(
                cx >= vp.0
                    && cy >= vp.1
                    && ((cx - vp.0) as u32) < vp.2
                    && ((cy - vp.1) as u32) < vp.3
            );
            let rect = overlay.cursor_rect((a, b), vp, (w, h), (x, y));
            assert!(rect.width() > 0 && rect.height() > 0);
        }
    });
}
