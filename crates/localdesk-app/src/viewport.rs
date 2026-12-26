//! Shared viewport, cursor and HUD geometry.

use sdl2::rect::Rect;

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
            (n * extent.saturating_sub(1) as f32).round() / extent.max(1) as f32
        };
        let (x, y) = match self {
            Self::Predicted(x, y) => (x, y),
            Self::Reported(x, y) => (reported(x, frame.0), reported(y, frame.1)),
        };
        let (vx, vy, vw, vh) = viewport;
        (
            vx + localdesk_core::input_pixel(x, vw) as i32,
            vy + localdesk_core::input_pixel(y, vh) as i32,
        )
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
