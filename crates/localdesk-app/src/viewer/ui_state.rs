//! Pure desktop transitions. Rendering and operating-system side effects stay in sdl_loop.
use super::{shared::SessionUiSnapshot, viewer_needs_immediate_iteration};
use crate::osd::OSD_REFRESH_INTERVAL;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OsdMode {
    Disabled,
    Full,
    InputBlockBannerOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionChange {
    Unchanged,
    Status,
    Disconnected,
    Reconnected,
}

pub(super) struct SdlUiController {
    session: SessionUiSnapshot,
    osd_enabled: bool,
    osd_dirty: bool,
    refreshed_at: Option<Instant>,
    stream_paused: bool,
    focused: bool,
    grabbed: bool,
    last_rctrl_tap: Option<Instant>,
    pub(super) mouse_in_viewport: bool,
    pub(super) local_mouse_pos: Option<(f32, f32)>,
}

impl SdlUiController {
    pub(super) fn new(osd_enabled: bool) -> Self {
        Self {
            session: SessionUiSnapshot::Connecting,
            osd_enabled,
            osd_dirty: osd_enabled,
            refreshed_at: None,
            stream_paused: false,
            focused: true,
            grabbed: false,
            last_rctrl_tap: None,
            mouse_in_viewport: true,
            local_mouse_pos: None,
        }
    }

    pub(super) fn connected(&self) -> bool {
        matches!(self.session, SessionUiSnapshot::Connected { .. })
    }

    pub(super) fn host_locked(&self) -> bool {
        matches!(
            self.session,
            SessionUiSnapshot::Connected {
                host_locked: true,
                ..
            }
        )
    }

    pub(super) fn input_block(&self) -> Option<&str> {
        match &self.session {
            SessionUiSnapshot::Connected {
                input_block_reason, ..
            } => input_block_reason.as_deref(),
            _ => None,
        }
    }

    pub(super) fn banner(&self) -> Option<&str> {
        match &self.session {
            SessionUiSnapshot::Reconnecting { banner } => Some(banner),
            _ => None,
        }
    }

    pub(super) fn sync_session(&mut self, session: SessionUiSnapshot) -> SessionChange {
        if session == self.session {
            return SessionChange::Unchanged;
        }
        let was_reconnecting = self.banner().is_some();
        self.session = session;
        self.invalidate_osd();
        if !was_reconnecting && self.banner().is_some() {
            self.last_rctrl_tap = None;
            self.grabbed = false;
            self.local_mouse_pos = None;
            SessionChange::Disconnected
        } else if was_reconnecting && self.connected() {
            SessionChange::Reconnected
        } else {
            SessionChange::Status
        }
    }

    pub(super) fn osd_mode(&self) -> OsdMode {
        if self.osd_enabled {
            OsdMode::Full
        } else if !self.host_locked() && self.input_block().is_some() {
            OsdMode::InputBlockBannerOnly
        } else {
            OsdMode::Disabled
        }
    }

    fn invalidate_osd(&mut self) {
        self.osd_dirty = self.osd_mode() != OsdMode::Disabled;
    }

    pub(super) fn toggle_osd(&mut self) {
        self.osd_enabled = !self.osd_enabled;
        self.invalidate_osd();
    }

    pub(super) fn stream_paused(&self) -> bool {
        self.stream_paused
    }

    pub(super) fn set_stream_paused(&mut self, paused: bool) -> bool {
        if self.stream_paused == paused {
            return false;
        }
        self.stream_paused = paused;
        self.invalidate_osd();
        true
    }

    pub(super) fn focused(&self) -> bool {
        self.focused
    }

    pub(super) fn grabbed(&self) -> bool {
        self.grabbed
    }

    pub(super) fn on_focus_gained(&mut self) -> bool {
        self.focused = true;
        self.set_stream_paused(false)
    }

    pub(super) fn on_focus_lost(&mut self) {
        self.focused = false;
        self.mouse_in_viewport = false;
        self.local_mouse_pos = None;
        self.last_rctrl_tap = None;
        if self.grabbed {
            self.on_grab_toggled();
        }
    }

    pub(super) fn on_minimized_or_hidden(&mut self) -> bool {
        self.on_focus_lost();
        self.set_stream_paused(true)
    }

    pub(super) fn on_restored_or_shown(&mut self) -> bool {
        self.set_stream_paused(false)
    }

    pub(super) fn on_window_resized_or_exposed(&mut self) {
        self.invalidate_osd();
    }

    pub(super) fn on_grab_toggled(&mut self) {
        self.grabbed = !self.grabbed;
        self.invalidate_osd();
    }

    pub(super) fn on_key_pressed(&mut self, right_ctrl: bool, now: Instant) -> bool {
        let previous = self.last_rctrl_tap.take();
        if right_ctrl {
            if previous.is_some_and(|t| now.duration_since(t) <= Duration::from_millis(400)) {
                self.on_grab_toggled();
                return true;
            }
            self.last_rctrl_tap = Some(now);
        }
        false
    }

    pub(super) fn on_resolution_or_monitor_changed(&mut self) {
        self.invalidate_osd();
    }

    pub(super) fn mark_osd_refreshed(&mut self, now: Instant) {
        self.refreshed_at = Some(now);
        self.osd_dirty = false;
    }

    // Paused overlays can accumulate invalidations, but cannot schedule work.
    pub(super) fn needs_immediate_iteration(&self) -> bool {
        viewer_needs_immediate_iteration(
            false,
            self.osd_dirty,
            self.osd_mode() != OsdMode::Disabled,
            self.stream_paused,
        )
    }

    pub(super) fn should_refresh_osd(&self, now: Instant) -> bool {
        self.needs_immediate_iteration() || self.osd_due_in(now) == Some(Duration::ZERO)
    }

    pub(super) fn osd_due_in(&self, now: Instant) -> Option<Duration> {
        if self.stream_paused || self.osd_mode() != OsdMode::Full {
            return None;
        }
        Some(self.refreshed_at.map_or(Duration::ZERO, |at| {
            OSD_REFRESH_INTERVAL.saturating_sub(now.duration_since(at))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_controller_osd_and_pause_transitions_never_spin_on_stale_refresh_flag() {
        use SessionUiSnapshot::*;
        let now = Instant::now();
        let connected = |host_locked, blocked: bool| Connected {
            host_locked,
            input_block_reason: blocked.then(|| "uipi".into()),
        };
        let retry = Reconnecting {
            banner: "retry".into(),
        };
        let idle = |ui: &SdlUiController| {
            assert!(!ui.needs_immediate_iteration());
            assert!(!ui.should_refresh_osd(now + OSD_REFRESH_INTERVAL));
            assert_eq!(ui.osd_due_in(now), None);
        };
        for enabled in [false, true] {
            for (session, mode) in [
                (Connecting, OsdMode::Disabled),
                (connected(false, false), OsdMode::Disabled),
                (connected(false, true), OsdMode::InputBlockBannerOnly),
                (connected(true, true), OsdMode::Disabled),
                (retry.clone(), OsdMode::Disabled),
                (Closed, OsdMode::Disabled),
            ] {
                let mut ui = SdlUiController::new(enabled);
                ui.sync_session(session);
                let expected = if enabled { OsdMode::Full } else { mode };
                assert_eq!(ui.osd_mode(), expected);
                ui.on_window_resized_or_exposed();
                ui.on_grab_toggled();
                ui.on_focus_lost();
                if expected == OsdMode::Disabled {
                    assert!(!ui.osd_dirty);
                    idle(&ui);
                } else {
                    assert!(ui.should_refresh_osd(now));
                }
                ui.on_minimized_or_hidden();
                ui.on_resolution_or_monitor_changed();
                idle(&ui);
                ui.on_restored_or_shown();
                ui.on_focus_gained();
                assert_eq!(
                    ui.needs_immediate_iteration(),
                    expected != OsdMode::Disabled
                );
                ui.mark_osd_refreshed(now);
                assert!(!ui.needs_immediate_iteration());
                assert_eq!(ui.osd_due_in(now), enabled.then_some(OSD_REFRESH_INTERVAL));
                assert_eq!(ui.should_refresh_osd(now + OSD_REFRESH_INTERVAL), enabled);
                ui.toggle_osd();
                ui.set_stream_paused(true);
                idle(&ui);
                ui.on_focus_gained();
                assert!(!ui.stream_paused());
            }
        }
        let mut ui = SdlUiController::new(true);
        ui.toggle_osd();
        idle(&ui);
        // Simulate a stale flag even if a future transition forgets to clear it.
        ui.osd_dirty = true;
        idle(&ui);
        assert!(!ui.on_key_pressed(true, now));
        assert!(ui.on_key_pressed(true, now + Duration::from_millis(400)));
        assert!(ui.grabbed());
        ui.on_focus_lost();
        assert!(!ui.grabbed());
        assert!(!ui.on_key_pressed(true, now));
        assert!(!ui.on_key_pressed(true, now + Duration::from_millis(401)));
        for next in [retry, connected(false, false), connected(true, true)] {
            ui.sync_session(connected(false, true));
            assert!(ui.needs_immediate_iteration());
            ui.sync_session(next);
            assert_eq!(ui.osd_mode(), OsdMode::Disabled);
            assert!(!ui.osd_dirty);
            idle(&ui);
        }
    }
}

#[cfg(test)]
#[test]
fn pbt_osd_schedule() {
    crate::pbt::check(|c| {
        let now = Instant::now();
        let mut ui = SdlUiController::new(false);
        for n in &c.0 {
            match n % 6 {
                0 => ui.toggle_osd(),
                1 => {
                    ui.on_minimized_or_hidden();
                }
                2 => {
                    ui.on_restored_or_shown();
                }
                3 => ui.on_window_resized_or_exposed(),
                4 => ui.mark_osd_refreshed(now),
                _ => ui.on_resolution_or_monitor_changed(),
            }
            if ui.stream_paused || ui.osd_mode() == OsdMode::Disabled {
                assert!(!ui.needs_immediate_iteration());
                assert!(!ui.should_refresh_osd(now + OSD_REFRESH_INTERVAL));
                assert!(ui.osd_due_in(now).is_none());
            }
        }
    });
}
