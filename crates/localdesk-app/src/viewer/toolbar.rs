//! UI-thread only. Hit testing and rasterization use the same button spans.
use crate::{
    osd::choose_osd_scale,
    osd_font::{glyph_alpha_at, CHAR_ADV_X, GLYPH_H, GLYPH_W},
    viewport::{compute_toolbar_rect, window_pos_to_drawable},
};
use std::time::{Duration, Instant};

const TRIGGER_HEIGHT: u32 = 6;
const HEIGHT: u32 = 34;
const HIDE_DELAY: Duration = Duration::from_millis(450);
type Size = (u32, u32);
type Point = (i32, i32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ToolbarAction {
    SwitchMonitor,
    ToggleFullscreen,
    ToggleOneToOne,
    ToggleOsd,
    GrabKeyboard,
    Disconnect,
}
use ToolbarAction::*;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct ToolbarContext {
    pub enable_input: bool,
    pub connected: bool,
    pub grabbed: bool,
    pub fullscreen: bool,
    pub one_to_one: bool,
    pub osd_enabled: bool,
    pub monitor_count: usize,
    pub active_monitor_pos: usize,
}
impl ToolbarContext {
    fn buttons(self) -> impl Iterator<Item = (ToolbarAction, u32, u32)> {
        [
            (SwitchMonitor, 120, self.monitor_count > 1),
            (ToggleFullscreen, 80, true),
            (ToggleOneToOne, 80, true),
            (ToggleOsd, 80, true),
            (GrabKeyboard, 80, self.enable_input && self.connected),
            (Disconnect, 80, true),
        ]
        .into_iter()
        .filter(|&(_, _, show)| show)
        .scan(0, |start, (action, w, _)| {
            let left = *start;
            *start += w;
            Some((action, left, *start))
        })
    }
    fn width(self) -> u32 {
        self.buttons().last().map_or(0, |(_, _, end)| end)
    }
    fn active(self, a: ToolbarAction) -> bool {
        match a {
            ToggleFullscreen => self.fullscreen,
            ToggleOneToOne => self.one_to_one,
            ToggleOsd => self.osd_enabled,
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Pointer {
    Motion,
    Down { button: u8, primary: bool },
    Up(u8),
    Wheel,
}
#[derive(Default, Debug)]
pub(super) struct Response {
    pub consumed: bool,
    pub action: Option<ToolbarAction>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Appearance {
    ctx: ToolbarContext,
    scale: u32,
    hover: Option<ToolbarAction>,
    pressed: Option<ToolbarAction>,
}

#[derive(Default)]
struct Visible {
    hover: Option<ToolbarAction>,
    pressed: Option<(u8, ToolbarAction)>,
    hide_at: Option<Instant>,
    point: Point,
}

#[derive(Default)]
pub(super) struct ViewerToolbarState {
    ctx: ToolbarContext,
    logical: Size,
    drawable: Size,
    scale: u32,
    visible: Option<Visible>,
    // A local down owns the matching up even across focus loss or a forced hide.
    local_buttons: u32,
}

impl ViewerToolbarState {
    // choose_osd_scale returns at most 2. Avoid display metadata locks on ordinary moves.
    pub fn near_top(y: i32) -> bool {
        (0..=(TRIGGER_HEIGHT * 2) as i32).contains(&y)
    }

    pub fn visible(&self) -> bool {
        self.visible.is_some()
    }
    pub fn hide_immediately(&mut self) {
        self.visible = None;
    }
    pub fn sync_context(
        &mut self,
        ctx: ToolbarContext,
        logical: Size,
        drawable: Size,
        now: Instant,
    ) {
        if ctx.grabbed || logical.0 == 0 || logical.1 == 0 || drawable.0 == 0 || drawable.1 == 0 {
            self.hide_immediately();
        }
        if (self.ctx, self.logical, self.drawable) == (ctx, logical, drawable) {
            return;
        }
        self.ctx = ctx;
        self.logical = logical;
        self.drawable = drawable;
        self.scale = choose_osd_scale(drawable.0, drawable.1, logical.0, logical.1);
        if let Some(v) = &self.visible {
            self.locate(v.point, now, false);
        }
    }

    fn locate(&mut self, point: Point, now: Instant, can_open: bool) {
        let (x, y) = window_pos_to_drawable(point.0, point.1, self.logical, self.drawable);
        let (left, _, width, height) = compute_toolbar_rect(
            self.drawable.0,
            self.drawable.1,
            self.ctx.width() * self.scale,
            HEIGHT * self.scale,
        );
        let dx = x
            .checked_sub(left)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&d| d < width);
        let inside = y >= 0 && (y as u32) < height;
        let hit = dx.filter(|_| inside).and_then(|d| {
            let pixel = d * self.ctx.width() / width;
            self.ctx
                .buttons()
                .find(|&(_, _, end)| pixel < end)
                .map(|(action, _, _)| action)
        });
        if self.visible.is_none()
            && can_open
            && hit.is_some()
            && y <= (TRIGGER_HEIGHT * self.scale) as i32
        {
            self.visible = Some(Visible::default());
        }
        if let Some(v) = &mut self.visible {
            v.point = point;
            v.hover = hit;
            if v.pressed.is_some()
                || (dx.is_some() && y >= 0 && (y as u32) < height + 8 * self.scale)
            {
                v.hide_at = None;
            } else {
                v.hide_at.get_or_insert(now + HIDE_DELAY);
            }
        }
    }

    pub fn pointer(
        &mut self,
        event: Pointer,
        point: Option<Point>,
        remote_button_held: bool,
        now: Instant,
    ) -> Response {
        let mut result = Response::default();
        let bit = |button: u8| 1u32.checked_shl(u32::from(button)).unwrap_or(0);
        match event {
            Pointer::Up(b) => {
                result.consumed = self.local_buttons & bit(b) != 0;
                self.local_buttons &= !bit(b);
            }
            Pointer::Down { button, .. } => self.local_buttons &= !bit(button),
            _ => {}
        }
        // A remote drag owns its whole sequence, even if the bar is still fading out.
        if remote_button_held {
            self.hide_immediately();
            return result;
        }
        if self.ctx.grabbed || self.logical.0 == 0 || self.logical.1 == 0 {
            return result;
        }
        if let Some(p) = point {
            self.locate(
                p,
                now,
                matches!(event, Pointer::Motion | Pointer::Down { .. }),
            );
        }
        result.consumed |= self.captures_pointer();
        if let Some(v) = &mut self.visible {
            match event {
                Pointer::Down { button, primary } if result.consumed => {
                    self.local_buttons |= bit(button);
                    if primary {
                        v.pressed = v.hover.map(|a| (button, a));
                    }
                }
                Pointer::Up(b) if v.pressed.is_some_and(|(key, _)| key == b) => {
                    let pressed = v.pressed.take().map(|(_, a)| a);
                    if pressed == v.hover {
                        result.action = pressed;
                    }
                    let point = v.point;
                    self.locate(point, now, false);
                    if matches!(result.action, Some(GrabKeyboard | Disconnect)) {
                        self.hide_immediately();
                    }
                }
                _ => {}
            }
        }
        result
    }

    pub fn captures_pointer(&self) -> bool {
        self.visible
            .as_ref()
            .is_some_and(|v| v.hover.is_some() || v.pressed.is_some())
    }
    pub fn next_due_in(&self, now: Instant) -> Option<Duration> {
        self.visible
            .as_ref()?
            .hide_at
            .map(|t| t.saturating_duration_since(now))
    }
    pub fn poll_timeout(&mut self, now: Instant) {
        if self.next_due_in(now) == Some(Duration::ZERO) {
            self.hide_immediately()
        }
    }
    fn appearance(&self) -> Option<Appearance> {
        let v = self.visible.as_ref()?;
        Some(Appearance {
            ctx: self.ctx,
            scale: self.scale,
            hover: v.hover,
            pressed: v.pressed.map(|(_, a)| a),
        })
    }
}

#[derive(Default)]
pub(super) struct ToolbarRasterCache {
    last: Option<Appearance>,
    rgba: Vec<u8>,
    size: Size,
    version: u64,
}
impl ToolbarRasterCache {
    pub fn image(&self) -> Option<(Size, u64, &[u8])> {
        self.last
            .map(|_| (self.size, self.version, self.rgba.as_slice()))
    }
    pub fn update(&mut self, state: &ViewerToolbarState) -> bool {
        let key = state.appearance();
        if key == self.last {
            return false;
        }
        self.last = key;
        let Some(a) = key else {
            self.rgba.clear();
            return true;
        };
        self.size = (a.ctx.width() * a.scale, HEIGHT * a.scale);
        self.rgba
            .resize((self.size.0 * self.size.1 * 4) as usize, 0);
        for (action, left, right) in a.ctx.buttons() {
            let label = match action {
                SwitchMonitor => format!(
                    "MON {}/{}",
                    a.ctx.active_monitor_pos.saturating_add(1),
                    a.ctx.monitor_count
                ),
                ToggleFullscreen => "FS".into(),
                ToggleOneToOne => "1:1".into(),
                ToggleOsd => "OSD".into(),
                GrabKeyboard => "GRAB".into(),
                Disconnect => "EXIT".into(),
            };
            self.paint(a, action, left, right, &label);
        }
        self.version = self.version.wrapping_add(1);
        true
    }
    fn paint(&mut self, a: Appearance, action: ToolbarAction, left: u32, right: u32, label: &str) {
        let hover = a.hover == Some(action);
        let pressed = a.pressed == Some(action);
        let bg = match (action, pressed, hover, a.ctx.active(action)) {
            (Disconnect, true, _, _) => [143, 30, 44, 255],
            (Disconnect, _, true, _) => [208, 46, 63, 255],
            (_, true, _, _) => [10, 67, 96, 255],
            (_, _, true, _) => [62, 94, 132, 255],
            (_, _, _, true) => [12, 105, 100, 251],
            _ => [16, 25, 39, 235],
        };
        let ink = if action == Disconnect && !hover && !pressed {
            [255, 148, 152]
        } else {
            [241, 249, 255]
        };
        let origin = left + (right - left).saturating_sub(label.len() as u32 * CHAR_ADV_X) / 2;
        let top = (HEIGHT - GLYPH_H) / 2;
        let scale = a.scale;
        let stride = self.size.0;
        for y in 0..HEIGHT {
            for x in left..right {
                let mut color = bg;
                let dx = 9u32.saturating_sub(x.min(stride / scale - 1 - x));
                let dy = 10u32.saturating_sub(HEIGHT - y);
                if dx * dx + dy * dy > 90 {
                    color = [0; 4]
                } else if x == left && left != 0 && (7..HEIGHT - 7).contains(&y) {
                    color = [107, 129, 151, 210]
                } else if x >= origin && (top..top + GLYPH_H).contains(&y) {
                    let offset = x - origin;
                    let index = (offset / CHAR_ADV_X) as usize;
                    let glyph = |i: usize, cx: u32| {
                        label
                            .as_bytes()
                            .get(i)
                            .map_or(0, |ch| glyph_alpha_at(*ch as char, cx, y - top))
                    };
                    let col = offset % CHAR_ADV_X;
                    let mut alpha = glyph(index, col);
                    if index > 0 && col + CHAR_ADV_X < GLYPH_W {
                        alpha = alpha.max(glyph(index - 1, col + CHAR_ADV_X))
                    }
                    let opacity = u32::from(alpha);
                    for i in 0..3 {
                        color[i] =
                            ((ink[i] * opacity + u32::from(bg[i]) * (255 - opacity)) / 255) as u8
                    }
                }
                for sy in 0..scale {
                    for sx in 0..scale {
                        let off = (((y * scale + sy) * stride + x * scale + sx) * 4) as usize;
                        self.rgba[off..off + 4].copy_from_slice(&color);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Pointer::*;
    const FULL: Size = (1920, 1080);
    const DOWN: Pointer = Down {
        button: 1,
        primary: true,
    };
    const UP: Pointer = Up(1);

    fn context() -> ToolbarContext {
        ToolbarContext {
            enable_input: true,
            connected: true,
            monitor_count: 2,
            active_monitor_pos: 1,
            ..Default::default()
        }
    }
    fn state(now: Instant) -> ViewerToolbarState {
        let mut state = ViewerToolbarState::default();
        state.sync_context(context(), FULL, FULL, now);
        state
    }
    fn send(s: &mut ViewerToolbarState, p: Pointer, x: i32, y: i32, now: Instant) -> Response {
        s.pointer(p, Some((x, y)), false, now)
    }
    #[test]
    fn toolbar_hidden_idle_and_trigger_edges() {
        let t = Instant::now();
        let mut s = state(t);
        let mut cache = ToolbarRasterCache::default();
        for (x, y) in [(699, 0), (1220, 0), (960, 7), (960, -1)] {
            assert!(!send(&mut s, Motion, x, y, t).consumed);
            assert!(!s.visible() && !s.captures_pointer());
            assert_eq!(s.next_due_in(t), None);
            assert!(!cache.update(&s));
            assert!(cache.image().is_none());
        }
        assert!(send(&mut s, Motion, 700, 6, t).consumed);
        assert!(s.visible() && s.captures_pointer());
        assert_eq!(s.next_due_in(t), None);
    }
    #[test]
    fn toolbar_remote_drag() {
        let t = Instant::now();
        let mut s = state(t);
        for event in [Motion, UP] {
            let r = s.pointer(event, Some((960, 0)), true, t);
            assert!(!r.consumed && !s.visible() && !s.captures_pointer());
            assert_eq!(r.action, None);
        }
        assert!(send(&mut s, Motion, 960, 0, t).consumed);
        assert!(!send(&mut s, DOWN, 960, 100, t).consumed);
        assert!(!s.pointer(Motion, Some((960, 0)), true, t).consumed);
        assert!(!s.visible());
    }
    #[test]
    fn toolbar_grab_hides() {
        let t = Instant::now();
        let mut s = state(t);
        assert!(send(&mut s, Motion, 960, 0, t).consumed);
        s.sync_context(
            ToolbarContext {
                grabbed: true,
                ..context()
            },
            FULL,
            FULL,
            t,
        );
        assert!(!s.visible());
        for p in [Motion, DOWN, UP, Wheel] {
            assert!(!send(&mut s, p, 960, 0, t).consumed);
            assert!(!s.visible() && !s.captures_pointer());
        }
    }
    #[test]
    fn toolbar_click_consumption() {
        let t = Instant::now();
        let mut s = state(t);
        let r = send(&mut s, DOWN, 960, 0, t);
        assert!(r.consumed && r.action.is_none());
        assert!(s.pointer(Wheel, None, false, t).consumed);
        let release = send(&mut s, UP, 960, 16, t);
        assert!(release.consumed);
        assert_eq!(release.action, Some(ToggleOneToOne));
        for (x, y) in [(1170, 12), (960, 100)] {
            assert!(send(&mut s, DOWN, 960, 0, t).consumed);
            assert!(send(&mut s, Motion, x, y, t).consumed);
            assert!(s.captures_pointer());
            assert_eq!(s.next_due_in(t), None);
            let r = send(&mut s, UP, x, y, t);
            assert!(r.consumed);
            assert_eq!(r.action, None);
        }
        assert!(!s.captures_pointer());
    }
    #[test]
    fn toolbar_forced_hide_owns_release() {
        let t = Instant::now();
        let mut s = state(t);
        assert!(send(&mut s, DOWN, 1170, 0, t).consumed);
        s.hide_immediately();
        let up = send(&mut s, UP, 1170, 0, t);
        assert!(up.consumed && up.action.is_none());
        assert!(!s.visible() && !s.captures_pointer());
        assert_eq!(s.next_due_in(t), None);
        assert!(!send(&mut s, UP, 1170, 0, t).consumed);
    }
    #[test]
    fn toolbar_hidpi_hits() {
        let t = Instant::now();
        for logical in [FULL, (960, 540)] {
            let mut s = state(t);
            s.sync_context(context(), logical, FULL, t);
            let left = logical.0 as i32 / 2 - 260;
            for (start, end, a) in [
                (0, 120, SwitchMonitor),
                (120, 200, ToggleFullscreen),
                (200, 280, ToggleOneToOne),
                (280, 360, ToggleOsd),
                (360, 440, GrabKeyboard),
                (440, 520, Disconnect),
            ] {
                assert!(send(&mut s, DOWN, left + start, 0, t).consumed);
                let up = send(&mut s, UP, left + end - 1, 33, t);
                assert_eq!(up.action, Some(a));
                assert_eq!(s.visible(), !matches!(a, GrabKeyboard | Disconnect));
            }
        }
    }
    #[test]
    fn toolbar_view_only_and_disconnected() {
        for (enable_input, connected) in [(false, true), (true, false), (false, false)] {
            let ctx = ToolbarContext {
                enable_input,
                connected,
                ..Default::default()
            };
            assert_eq!(
                ctx.buttons().map(|b| b.0).collect::<Vec<_>>(),
                [ToggleFullscreen, ToggleOneToOne, ToggleOsd, Disconnect]
            );
        }
    }
    #[test]
    fn toolbar_deadline_and_reentry() {
        let t = Instant::now();
        let mut s = state(t);
        send(&mut s, Motion, 960, 0, t);
        send(&mut s, Motion, 960, 41, t);
        assert_eq!(s.next_due_in(t), None);
        send(&mut s, Motion, 960, 42, t);
        assert_eq!(s.next_due_in(t), Some(Duration::from_millis(450)));
        let before = t + Duration::from_millis(449);
        send(&mut s, Motion, 960, 90, before);
        s.poll_timeout(before);
        assert!(s.visible());
        assert_eq!(s.next_due_in(before), Some(Duration::from_millis(1)));
        send(&mut s, Motion, 960, 30, before);
        s.poll_timeout(t + HIDE_DELAY);
        assert!(s.visible());
        assert_eq!(s.next_due_in(before), None);
        send(&mut s, Motion, 10, 0, t + HIDE_DELAY);
        s.poll_timeout(t + HIDE_DELAY * 2);
        assert!(!s.visible());
        assert_eq!(s.next_due_in(t + HIDE_DELAY * 2), None);
    }
    #[test]
    fn toolbar_raster_dirtiness() {
        let t = Instant::now();
        let mut s = state(t);
        let mut cache = ToolbarRasterCache::default();
        send(&mut s, Motion, 960, 0, t);
        assert!(cache.update(&s));
        assert_eq!((cache.size, cache.version), ((520, 34), 1));
        let first = cache.rgba.clone();
        send(&mut s, Motion, 970, 16, t);
        assert!(!cache.update(&s));
        assert_eq!(cache.version, 1);
        send(&mut s, Motion, 1170, 16, t);
        assert!(cache.update(&s));
        assert_ne!(cache.rgba, first);
        assert_eq!(cache.version, 2);
        send(&mut s, DOWN, 1170, 16, t);
        assert!(cache.update(&s));
        s.sync_context(
            ToolbarContext {
                fullscreen: true,
                ..context()
            },
            FULL,
            FULL,
            t,
        );
        assert!(cache.update(&s));
        assert_eq!(cache.version, 4);
        s.sync_context(s.ctx, (960, 540), FULL, t);
        assert!(cache.update(&s));
        assert_eq!(cache.size, (1040, 68));
        s.hide_immediately();
        assert!(cache.update(&s));
        assert!(cache.image().is_none() && cache.rgba.is_empty());
        assert!(!cache.update(&s));
    }
}
