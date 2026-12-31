//! Desktop event and presentation loop. SDL objects stay on the UI thread.

use super::{
    clipboard::ViewerClipboardSync,
    compute_viewport_rect,
    display::{
        collect_osd_snapshot, osd_renderer, present_frame_with_panels, render_osd_only,
        render_viewport_with_cursor, toggle_fullscreen, toggle_one_to_one, CachedOverlayCursor,
        CachedOverlayOsd, OsdViewState, ViewerCursorController, ViewerRenderPref,
    },
    fit_window_size, format_viewer_title,
    input::{emit_ephemeral_mouse_move, emit_key, sdl_mouse_button, MOUSE_COALESCE_INTERVAL},
    push_recycled_frame_buf,
    shared::{lock_unpoison, CursorSnapshot, SessionUiSnapshot, ViewerWakeEvent},
    should_forward_sdl_key, should_hide_local_cursor, should_stop_text_input,
    toolbar::{Pointer, ToolbarAction, ToolbarContext, ToolbarRasterCache, ViewerToolbarState},
    ui_state::{OsdMode, SdlUiController, SessionChange},
    viewer_event_wait_ms, viewer_sdl_hints, viewer_shortcut,
    window::{
        active_monitor_position, degenerate_window_recovery_size, focus_viewer_window,
        next_monitor_from_meta, refresh_viewer_title, set_viewer_minimum_size, ViewerKeyGrab,
        ViewerTitleState,
    },
    window_pos_to_normalized, MouseCoalescer, OverlayPosition, SdlCreator, SdlTexTarget,
    ViewCursorOverlay, ViewerDisplay, ViewerRedrawState, ViewerTitleParams, ViewerUiShared,
};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use crate::cuda_gl::{GlCursorOverlay, GlHudOverlay, GlOverlays};
use crate::decode_profile::RenderTimes;
use crate::osd::{
    choose_osd_scale, format_input_block_banner_rows, format_osd_lines, OsdRasterCache, OsdSampler,
};
use crate::pli::PliRequest;
use anyhow::{anyhow, Result};
use localdesk_control::shortcuts::ViewerShortcutAction as Shortcut;
use localdesk_core::{LatencyStats, RawFrame};
use localdesk_media::DecodedFrame;
use localdesk_proto::keymap::{hid_to_evdev, HID_KEY_RIGHT_CTRL};
use localdesk_proto::{
    unix_now_us, ControlMsg, InputEvent, InputStateTracker, PixelFormat, PointerAction,
};
use sdl2::event::{Event, WindowEvent};
use sdl2::mouse::MouseWheelDirection;
use sdl2::pixels::PixelFormatEnum;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

struct Desktop<'a> {
    shared: &'a ViewerUiShared,
    video: &'a sdl2::VideoSubsystem,
    ui: SdlUiController,
    enable_input: bool,
    stream_w: u32,
    stream_h: u32,
    fullscreen: bool,
    one_to_one: bool,
    key_grab: ViewerKeyGrab,
    hook_events: Vec<(u32, bool)>,
    tracker: InputStateTracker,
    coalescer: MouseCoalescer,
    clip_sync: ViewerClipboardSync,
    last_clip_poll: Instant,
    wheel_has_position: bool,
    cursor_ctrl: ViewerCursorController<'a>,
    overlay_cursor: Option<CachedOverlayCursor<'a>>,
    toolbar: ViewerToolbarState,
    toolbar_cache: ToolbarRasterCache,
    overlay_toolbar: Option<CachedOverlayOsd<'a>>,
    osd_sampler: OsdSampler,
    osd_cache: OsdRasterCache,
    overlay_osd: Option<CachedOverlayOsd<'a>>,
    stats: LatencyStats,
    last_hud: Instant,
    redraw_state: ViewerRedrawState,
    last_frame: Option<RawFrame>,
    last_frame_zero_copy: bool,
    texture_creator: &'a SdlCreator,
    texture: Option<sdl2::render::Texture<'a>>,
    tex_w: u32,
    tex_h: u32,
    tex_format: PixelFormat,
    rname: String,
    vdrv: String,
    size_recovery_pending: bool,
    display: ViewerDisplay,
}

pub(super) fn run_sdl_inner(
    initial_w: u32,
    initial_h: u32,
    enable_input: bool,
    initial_fullscreen: bool,
    initial_osd: bool,
    pref: ViewerRenderPref,
    shared: &ViewerUiShared,
) -> Result<()> {
    let latest = &shared.latest;
    let sdl = sdl2::init().map_err(|e| anyhow!("sdl2::init: {e}"))?;
    for &(key, val) in viewer_sdl_hints() {
        let _ = sdl2::hint::set(key, val);
    }
    let video = sdl.video().map_err(|e| anyhow!("sdl2 video: {e}"))?;
    if should_stop_text_input(enable_input) {
        video.text_input().stop();
    }

    let stream_w = initial_w.max(16);
    let stream_h = initial_h.max(16);

    let mut ui = SdlUiController::new(initial_osd);
    ui.sync_session(shared.session_snapshot());
    let (init_host_name, init_encoder_label) = {
        let meta = lock_unpoison(&shared.display.display_meta);
        (meta.host_name.clone(), meta.encoder_label.clone())
    };
    let (win_w, win_h) = fit_window_size(initial_w, initial_h, 1280, 720);
    let initial_title = format_viewer_title(&ViewerTitleParams {
        host_name: &init_host_name,
        stream_w,
        stream_h,
        encoder_label: &init_encoder_label,
        one_to_one: false,
        fullscreen: initial_fullscreen,
        enable_input,
        grabbed: false,
        host_locked: ui.host_locked(),
        input_blocked: ui.input_block().is_some(),
        reconnect_banner: ui.banner(),
        monitor_badge: None,
        report: None,
    });
    let (display, vdrv, rname) = ViewerDisplay::open_with_pref(
        &video,
        &initial_title,
        win_w,
        win_h,
        initial_fullscreen,
        pref,
    )?;
    match display
        .window()
        .display_index()
        .and_then(|i| video.current_display_mode(i))
    {
        Ok(mode) if mode.w > 0 && mode.h > 0 => {
            lock_unpoison(&shared.resolution).display_ready((mode.w as u32, mode.h as u32));
        }
        _ => tracing::warn!("physical display mode unavailable, skipping resolution matching"),
    }
    shared.display_opened(display.is_cuda_gl());
    let fullscreen = display.window().fullscreen_state() != sdl2::video::FullscreenType::Off;

    let key_grab = ViewerKeyGrab::new(display.window(), Arc::clone(latest));
    let texture_creator = SdlCreator::new();
    let mut event_pump = sdl
        .event_pump()
        .map_err(|e| anyhow!("sdl2 event_pump: {e}"))?;
    let ev_sub = sdl.event().map_err(|e| anyhow!("sdl2 event: {e}"))?;
    ev_sub
        .register_custom_event::<ViewerWakeEvent>()
        .map_err(|e| anyhow!("register SDL wake event: {e}"))?;
    let _wake_guard = latest.install_sdl_wake(ev_sub.event_sender());
    let mut pending_first_event: Option<Event> = None;
    let sdl_version = sdl2::version::version();
    let wheel_has_position = (sdl_version.major, sdl_version.minor) >= (2, 26);
    let mouse_util = sdl.mouse();

    let mut desktop = Desktop {
        shared,
        video: &video,
        ui,
        enable_input,
        stream_w,
        stream_h,
        fullscreen,
        one_to_one: false,
        key_grab,
        hook_events: Vec::with_capacity(32),
        tracker: InputStateTracker::new(),
        coalescer: MouseCoalescer::new(MOUSE_COALESCE_INTERVAL),
        clip_sync: ViewerClipboardSync::new(&video),
        last_clip_poll: Instant::now(),
        wheel_has_position,
        cursor_ctrl: ViewerCursorController::new(&mouse_util),
        overlay_cursor: None,
        toolbar: ViewerToolbarState::default(),
        toolbar_cache: ToolbarRasterCache::default(),
        overlay_toolbar: None,
        osd_sampler: OsdSampler::new(),
        osd_cache: OsdRasterCache::new(),
        overlay_osd: None,
        stats: LatencyStats::new(120),
        last_hud: Instant::now(),
        redraw_state: ViewerRedrawState::default(),
        last_frame: None,
        last_frame_zero_copy: false,
        texture_creator: &texture_creator,
        texture: display.sdl_texture(&texture_creator, stream_w, stream_h)?,
        tex_w: stream_w,
        tex_h: stream_h,
        tex_format: PixelFormat::I420,
        rname,
        vdrv,
        size_recovery_pending: false,
        display,
    };

    'main: loop {
        latest.clear_dirty();
        let snapshot = shared.session_snapshot();
        if snapshot == SessionUiSnapshot::Closed {
            break;
        }
        if shared.take_focus_request() {
            desktop.focus_window();
        }
        desktop.sync_session(snapshot);
        for event in pending_first_event
            .take()
            .into_iter()
            .chain(event_pump.poll_iter())
        {
            if desktop.handle_event(event) {
                break 'main;
            }
        }
        if let Some(state) = &shared.display.viewer_state {
            let mut state = lock_unpoison(state);
            state.fullscreen = desktop.fullscreen;
            state.osd = desktop.ui.osd_mode() == OsdMode::Full;
        }
        desktop.poll_input();
        desktop.sync_toolbar(Instant::now())?;
        let cursor = desktop.sync_cursor();
        desktop.sync_osd(Instant::now());
        if desktop.present(cursor)? == PresentStatus::Deferred {
            // Wait a tick for GL without blocking input or counting a deferred frame.
            pending_first_event = event_pump.wait_event_timeout(1);
            continue;
        }
        shared.with_recorder(|r| r.maybe_emit_interval());
        if shared
            .display
            .monitor_meta_dirty
            .swap(false, Ordering::AcqRel)
        {
            desktop.ui.on_resolution_or_monitor_changed();
            desktop.sync_title();
        } else if desktop.last_hud.elapsed() >= Duration::from_millis(500) {
            desktop.sync_title();
        }

        let immediate =
            desktop.redraw_state.needs_redraw() || desktop.ui.needs_immediate_iteration();
        if latest.prepare_sdl_wait(shared.close_flag(), immediate) {
            let wait_ms = desktop.wait_ms(Instant::now());
            if wait_ms > 0 {
                pending_first_event = event_pump.wait_event_timeout(wait_ms);
            }
        }
    }

    if enable_input {
        if desktop.ui.grabbed() {
            desktop
                .key_grab
                .set_grabbed(desktop.display.window_mut(), false);
        }
        desktop.release_all();
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum PresentStatus {
    Ready,
    Deferred,
}

impl Desktop<'_> {
    fn focus_window(&mut self) {
        focus_viewer_window(self.display.window_mut(), &self.vdrv);
        // A fresh user request can retry a resize the compositor previously refused.
        self.size_recovery_pending = false;
        self.recover_window_size();
    }

    fn recover_window_size(&mut self) {
        let window = self.display.window_mut();
        // Both Resized and SizeChanged can be queued for a single resize. Read the
        // live size so a stale notification cannot undo a later user resize.
        let (w, h) = window.size();
        let Some((width, height)) = degenerate_window_recovery_size(
            w,
            h,
            self.stream_w,
            self.stream_h,
            window.is_minimized(),
            window.fullscreen_state() != sdl2::video::FullscreenType::Off,
        ) else {
            self.size_recovery_pending = false;
            return;
        };
        if self.size_recovery_pending {
            return;
        }
        self.size_recovery_pending = true;
        warn!(target: super::LOG_TARGET, w, h, width, height, "recovering undersized viewer");
        set_viewer_minimum_size(window);
        if let Err(err) = window.set_size(width, height) {
            warn!(target: super::LOG_TARGET, error = %err, "failed to resize viewer");
        }
        self.redraw_state.request_redraw();
    }

    fn sync_title(&mut self) {
        refresh_viewer_title(
            self.display.window_mut(),
            &self.shared.display.display_meta,
            ViewerTitleState {
                stream_w: self.stream_w,
                stream_h: self.stream_h,
                one_to_one: self.one_to_one,
                fullscreen: self.fullscreen,
                enable_input: self.enable_input,
                grabbed: self.ui.grabbed(),
                host_locked: self.ui.host_locked(),
                input_blocked: self.ui.input_block().is_some(),
                reconnect_banner: self.ui.banner(),
            },
            &self.stats,
            &mut self.last_hud,
        );
    }

    fn sync_session(&mut self, session: SessionUiSnapshot) {
        let grabbed = self.ui.grabbed();
        let change = self.ui.sync_session(session);
        if change == SessionChange::Unchanged {
            return;
        }
        if change == SessionChange::Disconnected {
            if grabbed {
                self.key_grab.set_grabbed(self.display.window_mut(), false);
            }
            self.cursor_ctrl.sync(false, true, None, 0, false);
            self.overlay_cursor = None;
            let _ = self.coalescer.flush_pending(Instant::now());
        }
        if matches!(
            change,
            SessionChange::Disconnected | SessionChange::Reconnected
        ) {
            let _ = self.tracker.release_all();
            self.stats.clear();
            self.osd_sampler.reset();
        }
        self.sync_title();
    }

    fn release_all(&mut self) {
        self.coalescer
            .emit_release_all(self.shared, &mut self.tracker);
    }

    fn poll_clipboard(&mut self) {
        self.clip_sync.poll_local(
            self.video,
            self.shared,
            &self.shared.clipboard.outgoing_clip_png_slot,
        );
    }

    fn publish_pause(&mut self) {
        let paused = self.ui.stream_paused();
        self.shared.stream_paused.store(paused, Ordering::Release);
        self.shared
            .send_control_msg(ControlMsg::SetStreaming { paused });
        if !paused {
            self.osd_sampler.reset();
            self.redraw_state.request_redraw();
        }
    }

    fn lose_focus(&mut self, hidden: bool) {
        self.toolbar.hide_immediately();
        let grabbed = self.ui.grabbed();
        if hidden {
            if self.ui.on_minimized_or_hidden() {
                self.publish_pause();
            }
        } else {
            self.ui.on_focus_lost();
        }
        if grabbed {
            self.key_grab.set_grabbed(self.display.window_mut(), false);
            info!(target: super::LOG_TARGET, "viewer keyboard grab released on focus loss");
            self.sync_title();
        }
        if self.enable_input {
            self.release_all();
        }
    }

    fn window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::FocusGained => {
                if self.ui.on_focus_gained() {
                    self.publish_pause();
                }
                if should_stop_text_input(self.enable_input) {
                    self.video.text_input().stop();
                }
                if self.enable_input && self.ui.connected() {
                    self.clip_sync.on_focus_gained();
                    self.poll_clipboard();
                }
            }
            WindowEvent::Restored | WindowEvent::Shown => {
                if self.ui.on_restored_or_shown() {
                    self.publish_pause();
                }
                self.redraw_state.request_redraw();
            }
            WindowEvent::Resized(..) | WindowEvent::SizeChanged(..) | WindowEvent::Exposed => {
                if !matches!(event, WindowEvent::Exposed) {
                    self.recover_window_size();
                }
                self.redraw_state.request_redraw();
                self.ui.on_window_resized_or_exposed();
            }
            WindowEvent::Leave => {
                self.toolbar.hide_immediately();
                self.ui.mouse_in_viewport = false;
                self.ui.local_mouse_pos = None;
            }
            WindowEvent::FocusLost => self.lose_focus(false),
            WindowEvent::Minimized | WindowEvent::Hidden => self.lose_focus(true),
            _ => {}
        }
    }

    fn shortcut(&mut self, action: Shortcut) {
        if self.enable_input && self.ui.connected() {
            self.release_all();
        }
        match action {
            Shortcut::ToggleOsd => {
                self.ui.toggle_osd();
                if self.ui.osd_mode() != OsdMode::Full {
                    self.osd_sampler.reset();
                }
            }
            Shortcut::RequestKeyframe => {
                let pli = if self.enable_input {
                    PliRequest::UserShortcut
                } else {
                    PliRequest::UserKey
                };
                self.shared.send_control_msg(pli.message());
            }
            Shortcut::SwitchMonitor => {
                if let Some(index) = next_monitor_from_meta(&self.shared.display.display_meta) {
                    self.shared
                        .send_control_msg(ControlMsg::SwitchMonitor { index });
                }
            }
            Shortcut::ToggleKeyboardGrab | Shortcut::ExitDisconnected => {}
            Shortcut::ToggleOneToOne | Shortcut::ToggleFullscreen => {
                if action == Shortcut::ToggleOneToOne {
                    toggle_one_to_one(
                        self.display.window_mut(),
                        &mut self.one_to_one,
                        &mut self.fullscreen,
                        self.stream_w,
                        self.stream_h,
                    );
                    self.redraw_state.request_redraw();
                } else {
                    toggle_fullscreen(
                        self.display.window_mut(),
                        &mut self.fullscreen,
                        &mut self.one_to_one,
                        &mut self.redraw_state,
                    );
                }
                self.ui.on_window_resized_or_exposed();
                self.sync_title();
            }
        }
    }

    fn forward_key(&mut self, hid: u32, pressed: bool) {
        if should_forward_sdl_key(self.ui.grabbed(), self.key_grab.is_hook_active(), hid)
            && hid_to_evdev(hid).is_some()
        {
            emit_key(self.shared, &mut self.tracker, hid, pressed);
        }
    }

    fn apply_keyboard_grab(&mut self) {
        let grabbed = self.ui.grabbed();
        self.toolbar.hide_immediately();
        self.key_grab
            .set_grabbed(self.display.window_mut(), grabbed);
        self.release_all();
        info!(target: super::LOG_TARGET, grabbed, "viewer keyboard grab state changed");
        self.sync_title();
    }

    fn drawable_size(&self) -> (u32, u32) {
        match &self.display {
            ViewerDisplay::Sdl(c) => c.output_size().unwrap_or_else(|_| c.window().size()),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            ViewerDisplay::CudaGl(gl) => gl.window().drawable_size(),
        }
    }

    fn sync_toolbar_context(&mut self, now: Instant) {
        let (monitor_count, active_monitor_pos) = {
            let g = lock_unpoison(&self.shared.display.display_meta);
            (
                g.monitors.len(),
                active_monitor_position(&g.monitors, g.active_monitor).unwrap_or(0),
            )
        };
        let context = ToolbarContext {
            enable_input: self.enable_input,
            connected: self.ui.connected(),
            grabbed: self.ui.grabbed(),
            fullscreen: self.fullscreen,
            one_to_one: self.one_to_one,
            osd_enabled: self.ui.osd_mode() == OsdMode::Full,
            monitor_count,
            active_monitor_pos,
        };
        self.toolbar.sync_context(
            context,
            self.display.window().size(),
            self.drawable_size(),
            now,
        );
    }

    fn sync_toolbar(&mut self, now: Instant) -> Result<()> {
        self.toolbar.poll_timeout(now);
        if self.toolbar.visible() {
            self.sync_toolbar_context(now);
        }
        if self.toolbar_cache.update(&self.toolbar) {
            if let Some((size, version, rgba)) = self.toolbar_cache.image() {
                CachedOverlayOsd::sync(
                    &mut self.overlay_toolbar,
                    self.texture_creator,
                    size,
                    version,
                    rgba,
                )?;
            } else {
                self.overlay_toolbar = None;
            }
            self.redraw_state.request_redraw();
        }
        Ok(())
    }

    /// None forwards the event. Some owns the event locally and carries the quit flag.
    fn handle_toolbar_event(&mut self, event: &Event, now: Instant) -> Option<bool> {
        let (pointer, point) = match *event {
            Event::MouseMotion { x, y, .. } => (Pointer::Motion, Some((x, y))),
            Event::MouseButtonDown {
                mouse_btn, x, y, ..
            } => (
                Pointer::Down {
                    button: mouse_btn as u8,
                    primary: mouse_btn == sdl2::mouse::MouseButton::Left,
                },
                Some((x, y)),
            ),
            Event::MouseButtonUp {
                mouse_btn, x, y, ..
            } => (Pointer::Up(mouse_btn as u8), Some((x, y))),
            Event::MouseWheel {
                mouse_x, mouse_y, ..
            } => (
                Pointer::Wheel,
                self.wheel_has_position.then_some((mouse_x, mouse_y)),
            ),
            _ => return None,
        };
        if !self.toolbar.visible()
            && !matches!(pointer, Pointer::Up(_))
            && (self.ui.grabbed()
                || !self.ui.focused()
                || point.is_none_or(|(_, y)| !ViewerToolbarState::near_top(y)))
        {
            return None;
        }
        self.sync_toolbar_context(now);
        let result = self
            .toolbar
            .pointer(pointer, point, self.tracker.has_pressed_buttons(), now);
        if !result.consumed {
            return None;
        }
        match result.action {
            Some(ToolbarAction::SwitchMonitor) => self.shortcut(Shortcut::SwitchMonitor),
            Some(ToolbarAction::ToggleFullscreen) => self.shortcut(Shortcut::ToggleFullscreen),
            Some(ToolbarAction::ToggleOneToOne) => self.shortcut(Shortcut::ToggleOneToOne),
            Some(ToolbarAction::ToggleOsd) => self.shortcut(Shortcut::ToggleOsd),
            Some(ToolbarAction::GrabKeyboard) => {
                self.ui.on_grab_toggled();
                self.apply_keyboard_grab();
            }
            Some(ToolbarAction::Disconnect) => return Some(true),
            None => {}
        }
        Some(false)
    }

    // Return true only for a local quit request.
    fn handle_event(&mut self, event: Event) -> bool {
        let now = Instant::now();
        if let Some(quit) = self.handle_toolbar_event(&event, now) {
            return quit;
        }
        let active = self.enable_input && self.ui.connected();
        match event {
            Event::Quit { .. } => return true,
            Event::Window { win_event, .. } => self.window_event(win_event),
            Event::KeyDown {
                keycode,
                scancode,
                keymod,
                repeat,
                ..
            } => {
                let action = viewer_shortcut(
                    keycode,
                    keymod,
                    scancode.is_some_and(|sc| sc as u32 == HID_KEY_RIGHT_CTRL),
                    self.enable_input,
                    self.ui.grabbed(),
                    self.ui.connected(),
                    repeat,
                );
                match action {
                    Some(Shortcut::ExitDisconnected) => return true,
                    Some(Shortcut::ToggleKeyboardGrab) | None => {}
                    Some(other) => {
                        self.shortcut(other);
                        return false;
                    }
                }
                if let Some(sc) = scancode.filter(|_| active && !repeat) {
                    let hid = sc as i32 as u32;
                    if self
                        .ui
                        .on_key_pressed(action == Some(Shortcut::ToggleKeyboardGrab), now)
                    {
                        self.apply_keyboard_grab();
                    } else {
                        self.forward_key(hid, true);
                    }
                }
            }
            Event::KeyUp {
                scancode: Some(sc), ..
            } if active => self.forward_key(sc as i32 as u32, false),
            Event::ClipboardUpdate { .. } if active => {
                self.clip_sync.on_clipboard_update();
                self.poll_clipboard();
            }
            other if active => self.pointer_event(other, now),
            _ => {}
        }
        false
    }

    fn pointer_event(&mut self, event: Event, now: Instant) {
        let (w, h) = self.display.window().size();
        let vp_win = compute_viewport_rect(w, h, self.stream_w, self.stream_h);
        match event {
            Event::MouseMotion { x, y, .. } => {
                if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                    self.ui.mouse_in_viewport = true;
                    self.ui.local_mouse_pos = Some((nx, ny));
                    if !self.cursor_ctrl.is_using_native_remote()
                        && self.cursor_ctrl.is_local_cursor_hidden()
                    {
                        self.redraw_state.request_redraw();
                    }
                    if let Some(InputEvent::MouseMoveAbs { x: mx, y: my }) =
                        self.coalescer.push_move(nx, ny, now)
                    {
                        emit_ephemeral_mouse_move(self.shared, &self.tracker, mx, my);
                    }
                } else {
                    self.ui.mouse_in_viewport = false;
                    self.ui.local_mouse_pos = None;
                }
            }
            Event::MouseButtonDown {
                mouse_btn, x, y, ..
            } => {
                if let Some(btn) = sdl_mouse_button(mouse_btn) {
                    if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                        self.ui.mouse_in_viewport = true;
                        self.ui.local_mouse_pos = Some((nx, ny));
                        self.coalescer.emit_pointer_action(
                            self.shared,
                            &mut self.tracker,
                            now,
                            self.ui.local_mouse_pos,
                            PointerAction::Button {
                                button: btn,
                                pressed: true,
                            },
                        );
                    }
                }
            }
            Event::MouseButtonUp {
                mouse_btn, x, y, ..
            } => {
                if let Some(btn) = sdl_mouse_button(mouse_btn) {
                    let position = window_pos_to_normalized(x, y, vp_win);
                    if position.is_some() {
                        self.ui.local_mouse_pos = position;
                    }
                    self.coalescer.emit_pointer_action(
                        self.shared,
                        &mut self.tracker,
                        now,
                        position,
                        PointerAction::Button {
                            button: btn,
                            pressed: false,
                        },
                    );
                }
            }
            Event::MouseWheel {
                x,
                y,
                mouse_x,
                mouse_y,
                direction,
                ..
            } => {
                let (dx, dy) = match direction {
                    MouseWheelDirection::Flipped => (-x, -y),
                    _ => (x, y),
                };
                if dx != 0 || dy != 0 {
                    let position = if self.wheel_has_position {
                        window_pos_to_normalized(mouse_x, mouse_y, vp_win)
                    } else {
                        self.ui.local_mouse_pos
                    };
                    self.coalescer.emit_pointer_action(
                        self.shared,
                        &mut self.tracker,
                        now,
                        position,
                        PointerAction::Wheel { dx, dy },
                    );
                }
            }

            _ => {}
        }
    }

    fn poll_input(&mut self) {
        if !self.enable_input || !self.ui.connected() {
            return;
        }
        self.hook_events.clear();
        let release_needed = self.key_grab.drain_events(&mut self.hook_events);
        if self.ui.grabbed() && self.ui.focused() && !release_needed {
            for &(hid, pressed) in &self.hook_events {
                if hid_to_evdev(hid).is_some() {
                    emit_key(self.shared, &mut self.tracker, hid, pressed);
                }
            }
        }

        if release_needed {
            self.lose_focus(false);
        }
        if let Some(InputEvent::MouseMoveAbs { x: mx, y: my }) =
            self.coalescer.poll_due(Instant::now())
        {
            emit_ephemeral_mouse_move(self.shared, &self.tracker, mx, my);
        }

        let clipboard = &self.shared.clipboard;
        self.clip_sync.apply_remote(
            self.video,
            &clipboard.incoming_clip,
            &clipboard.incoming_clip_png,
        );
        if (self.ui.focused() || self.clip_sync.should_poll_unfocused())
            && self.last_clip_poll.elapsed() >= Duration::from_millis(250)
        {
            self.poll_clipboard();
            self.last_clip_poll = Instant::now();
        }
    }

    fn wait_ms(&self, now: Instant) -> u32 {
        let active = self.enable_input && self.ui.connected();
        let mouse_due = if active {
            self.coalescer.next_due_in(now)
        } else {
            None
        };
        let clip_due = (active && (self.ui.focused() || self.clip_sync.should_poll_unfocused()))
            .then(|| {
                Duration::from_millis(250).saturating_sub(now.duration_since(self.last_clip_poll))
            });
        let panel_due = [self.ui.osd_due_in(now), self.toolbar.next_due_in(now)]
            .into_iter()
            .flatten()
            .min();
        viewer_event_wait_ms(mouse_due, clip_due, panel_due)
    }

    fn sync_cursor(&mut self) -> (CursorSnapshot, Option<OverlayPosition>) {
        let (cursor_snap, cursor_dirty) =
            lock_unpoison(&self.shared.remote_cursor).snapshot_and_clear_dirty();
        let control_remote_cursor = should_hide_local_cursor(
            self.enable_input && self.ui.connected(),
            self.ui.mouse_in_viewport && !self.toolbar.captures_pointer(),
            self.ui.focused(),
            self.ui.host_locked(),
            cursor_snap.active,
        );
        let has_overlay_fallback = if self.display.is_cuda_gl() {
            cursor_snap.shape.is_some()
        } else {
            self.overlay_cursor.is_some()
        };
        let using_native_cursor = self.cursor_ctrl.sync(
            control_remote_cursor,
            cursor_snap.visible,
            cursor_snap.shape.as_ref(),
            cursor_snap.shape_version,
            has_overlay_fallback,
        );
        if cursor_snap.active && cursor_dirty && !using_native_cursor {
            self.redraw_state.request_redraw();
        }
        let show_overlay_cursor = !using_native_cursor
            && !self.toolbar.captures_pointer()
            && self.ui.connected()
            && cursor_snap.active
            && cursor_snap.visible
            && !self.ui.host_locked();
        if show_overlay_cursor {
            if let (Some(tc), Some(bmp)) = (self.texture_creator.get(), cursor_snap.shape.as_ref())
            {
                let needs_tex = self
                    .overlay_cursor
                    .as_ref()
                    .is_none_or(|c| c.shape_version != cursor_snap.shape_version);
                if needs_tex {
                    if let Ok(mut tex) =
                        tc.create_texture_streaming(PixelFormatEnum::RGBA32, bmp.width, bmp.height)
                    {
                        if tex
                            .update(None, &bmp.rgba, (bmp.width as usize) * 4)
                            .is_ok()
                        {
                            tex.set_blend_mode(sdl2::render::BlendMode::Blend);
                            self.overlay_cursor = Some(CachedOverlayCursor {
                                shape_version: cursor_snap.shape_version,
                                width: bmp.width,
                                height: bmp.height,
                                hotspot_x: bmp.hotspot_x,
                                hotspot_y: bmp.hotspot_y,
                                texture: tex,
                            });
                        }
                    }
                }
            }
        } else {
            self.overlay_cursor = None;
        }
        let overlay_pos = if show_overlay_cursor {
            OverlayPosition::resolve(
                control_remote_cursor,
                self.ui.local_mouse_pos,
                cursor_snap.pos,
            )
        } else {
            None
        };

        (cursor_snap, overlay_pos)
    }

    fn sync_osd(&mut self, now: Instant) {
        if self.ui.osd_mode() == OsdMode::Disabled {
            if !self.osd_cache.rgba().is_empty() || self.overlay_osd.is_some() {
                self.osd_cache.clear();
                self.overlay_osd = None;
                self.redraw_state.request_redraw();
            }
            return;
        }
        if !self.ui.should_refresh_osd(now) {
            return;
        }
        self.ui.mark_osd_refreshed(now);
        let (lw, lh) = self.display.window().size();
        let (dw, dh) = self.drawable_size();
        let scale = choose_osd_scale(dw, dh, lw, lh);
        let rows = if self.ui.osd_mode() == OsdMode::Full {
            let renderer = osd_renderer(&self.display, &self.rname, self.last_frame_zero_copy);
            let snap = collect_osd_snapshot(
                now,
                self.shared,
                &mut self.osd_sampler,
                renderer,
                OsdViewState {
                    stream_w: self.stream_w,
                    stream_h: self.stream_h,
                    fullscreen: self.fullscreen,
                    grabbed: self.ui.grabbed(),
                    one_to_one: self.one_to_one,
                    host_locked: self.ui.host_locked(),
                    reconnect_banner: self.ui.banner().map(str::to_owned),
                    input_block_reason: self.ui.input_block().map(str::to_owned),
                },
            );
            format_osd_lines(&snap)
        } else {
            format_input_block_banner_rows(self.ui.input_block().unwrap_or(""))
        };
        if self.osd_cache.update(rows, scale) {
            if let Err(error) = CachedOverlayOsd::sync(
                &mut self.overlay_osd,
                self.texture_creator,
                self.osd_cache.dimensions(),
                self.osd_cache.version(),
                self.osd_cache.rgba(),
            ) {
                self.overlay_osd = None;
                tracing::warn!(%error, "failed to update SDL OSD texture");
            }
            self.redraw_state.request_redraw();
        }
    }

    fn present(
        &mut self,
        cursor: (CursorSnapshot, Option<OverlayPosition>),
    ) -> Result<PresentStatus> {
        let latest = &self.shared.latest;
        let (cursor_snap, overlay_pos) = cursor;
        let show_overlay_cursor = overlay_pos.is_some();
        let show_osd = self.ui.osd_mode() != OsdMode::Disabled;
        let (frame_generation, mut maybe_frame) = latest.take_for_ui()?;
        if let Some((_, _, _, Some(p))) = &mut maybe_frame {
            p.take_for_ui();
        }
        let overlay_ref = match (
            show_overlay_cursor,
            self.overlay_cursor.as_ref(),
            overlay_pos,
        ) {
            (true, Some(c), Some(position)) => Some(ViewCursorOverlay {
                tex: &c.texture,
                shape_w: c.width,
                shape_h: c.height,
                hotspot_x: c.hotspot_x,
                hotspot_y: c.hotspot_y,
                position,
            }),
            _ => None,
        };
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let gl_overlay = match (
            show_overlay_cursor,
            cursor_snap.shape.as_deref(),
            overlay_pos,
        ) {
            (true, Some(bmp), Some(position)) => GlCursorOverlay::new(
                cursor_snap.shape_version,
                bmp.width,
                bmp.height,
                &bmp.rgba,
                bmp.hotspot_x,
                bmp.hotspot_y,
                position,
            ),
            _ => None,
        };

        let osd_overlay_ref = self
            .overlay_osd
            .as_ref()
            .filter(|_| show_osd)
            .map(CachedOverlayOsd::view);
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let gl_toolbar = self
            .toolbar_cache
            .image()
            .map(|((width, height), version, rgba)| GlHudOverlay {
                width,
                height,
                version,
                rgba,
            });
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let gl_hud_overlay = if show_osd {
            let (ow, oh) = self.osd_cache.dimensions();
            if ow > 0 && oh > 0 && !self.osd_cache.rgba().is_empty() {
                Some(GlHudOverlay {
                    version: self.osd_cache.version(),
                    width: ow,
                    height: oh,
                    rgba: self.osd_cache.rgba(),
                })
            } else {
                None
            }
        } else {
            None
        };

        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let overlays = GlOverlays {
            hud: gl_hud_overlay.as_ref(),
            toolbar: gl_toolbar.as_ref(),
            cursor: gl_overlay.as_ref(),
        };
        let mut resolution_changed = false;
        if let Some((mut frame, mut ts, decode_start_us, mut sample)) = maybe_frame {
            let fw = frame.width();
            let fh = frame.height();
            let old_w = self.stream_w;
            let old_h = self.stream_h;
            let changed_started = if fw != self.stream_w || fh != self.stream_h {
                Some(Instant::now())
            } else {
                None
            };
            self.stream_w = fw;
            self.stream_h = fh;
            if changed_started.is_some() {
                resolution_changed = true;

                self.shared.with_recorder(|r| {
                    if latest.is_current(frame_generation) {
                        r.update_resolution(fw, fh);
                    }
                });
                self.ui.on_resolution_or_monitor_changed();
                if self.enable_input {
                    self.coalescer
                        .emit_release_all(self.shared, &mut self.tracker);
                }
                if self.one_to_one {
                    let _ = self
                        .display
                        .window_mut()
                        .set_size(self.stream_w, self.stream_h);
                }
            }
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let mut busy = false;
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            if let Some(name) = self.display.present_gl_or_fallback(
                &mut frame,
                &self.shared.prefer_cuda_zero_copy,
                |gl, frame| {
                    let times = sample.as_mut().map(|p| p.render());
                    match frame {
                        DecodedFrame::Cuda(cuda) => {
                            busy = !gl.try_present_cuda(cuda, overlays, times)?;
                            Ok(())
                        }
                        DecodedFrame::Cpu(raw) => {
                            gl.present_cpu_with_overlays(raw, overlays, times)
                        }
                    }
                },
            )? {
                self.rname = name;
                self.tex_w = fw;
                self.tex_h = fh;
                self.tex_format = PixelFormat::I420;
                self.texture = self.display.sdl_texture(self.texture_creator, fw, fh)?;
                if let Some((size, version, rgba)) = self.toolbar_cache.image() {
                    CachedOverlayOsd::sync(
                        &mut self.overlay_toolbar,
                        self.texture_creator,
                        size,
                        version,
                        rgba,
                    )?;
                }

                if self.ui.grabbed() {
                    self.coalescer
                        .emit_release_all(self.shared, &mut self.tracker);
                    self.ui.on_grab_toggled();
                }
                self.key_grab = ViewerKeyGrab::new(self.display.window(), Arc::clone(latest));
                self.ui.on_window_resized_or_exposed();
                if let Some(p) = &mut sample {
                    *p.render() = RenderTimes::default();
                }
            }
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            if busy {
                if !latest
                    .defer_if_latest(frame_generation, (frame, ts, decode_start_us, sample))?
                {
                    self.shared.with_recorder(|rec| {
                        if latest.is_current(frame_generation) {
                            rec.counters
                                .present_overwritten
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
                return Ok(PresentStatus::Deferred);
            }
            let uploaded = match (&mut self.display, frame) {
                (ViewerDisplay::Sdl(canvas), DecodedFrame::Cpu(raw)) => {
                    self.last_frame_zero_copy = false;
                    let ok = if let (Some(tc), Some(tex)) =
                        (self.texture_creator.get(), self.texture.as_mut())
                    {
                        present_frame_with_panels(
                            canvas,
                            &mut SdlTexTarget {
                                creator: tc,
                                texture: tex,
                                tex_w: &mut self.tex_w,
                                tex_h: &mut self.tex_h,
                                tex_format: &mut self.tex_format,
                            },
                            &raw,
                            osd_overlay_ref.as_ref(),
                            self.overlay_toolbar
                                .as_ref()
                                .map(CachedOverlayOsd::view)
                                .as_ref(),
                            overlay_ref.as_ref(),
                            sample.as_mut().map(|p| p.render()),
                        )?
                    } else {
                        false
                    };
                    if let Some(old) = self.last_frame.replace(raw) {
                        push_recycled_frame_buf(&self.shared.recycle_pool, old.data);
                    }
                    ok
                }
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                (ViewerDisplay::CudaGl(_), DecodedFrame::Cuda(_)) => {
                    self.last_frame_zero_copy = true;
                    if let Some(old) = self.last_frame.take() {
                        push_recycled_frame_buf(&self.shared.recycle_pool, old.data);
                    }
                    true
                }
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                (ViewerDisplay::CudaGl(_), DecodedFrame::Cpu(raw)) => {
                    self.last_frame_zero_copy = false;
                    if let Some(old) = self.last_frame.replace(raw) {
                        push_recycled_frame_buf(&self.shared.recycle_pool, old.data);
                    }
                    true
                }
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                (ViewerDisplay::Sdl(_), DecodedFrame::Cuda(_)) => false,
            };
            if let Some(started) = changed_started {
                info!(target: super::LOG_TARGET,
                    old_w,
                    old_h,
                    new_w = self.stream_w,
                    new_h = self.stream_h,
                    one_to_one = self.one_to_one,
                    recovery_ms = started.elapsed().as_secs_f64() * 1000.0,
                    "stream resolution changed; rebuilt viewer texture and viewport"
                );
            }
            self.redraw_state.on_frame_presented();
            if uploaded {
                ts.present_us = unix_now_us();
                if let Some(p) = &mut sample {
                    p.consumed(&self.rname, ts);
                }
                let offset = self.shared.clock_offset_us.load(Ordering::Acquire);
                self.stats
                    .push_timestamps_with_decode_start(ts, offset, decode_start_us);
                if self.ui.osd_mode() == OsdMode::Full {
                    self.osd_sampler
                        .record_presented(Instant::now(), ts, offset, decode_start_us);
                }

                self.shared.with_recorder(|r| {
                    if latest.is_current(frame_generation) {
                        r.record_presented(ts, offset, decode_start_us);
                    }
                });
            }
        } else if self.redraw_state.take_redraw() {
            match &mut self.display {
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                ViewerDisplay::CudaGl(gl) => {
                    gl.redraw_current_surface(overlays);
                }
                ViewerDisplay::Sdl(canvas) => {
                    let toolbar = self.overlay_toolbar.as_ref().map(CachedOverlayOsd::view);
                    if let (Some(frame), Some(tc), Some(tex)) = (
                        self.last_frame.as_ref(),
                        self.texture_creator.get(),
                        self.texture.as_mut(),
                    ) {
                        if frame.width == self.tex_w
                            && frame.height == self.tex_h
                            && frame.format == self.tex_format
                        {
                            render_viewport_with_cursor(
                                canvas,
                                tex,
                                frame.width,
                                frame.height,
                                osd_overlay_ref.as_ref(),
                                toolbar.as_ref(),
                                overlay_ref.as_ref(),
                            )?;
                        } else {
                            let _ = present_frame_with_panels(
                                canvas,
                                &mut SdlTexTarget {
                                    creator: tc,
                                    texture: tex,
                                    tex_w: &mut self.tex_w,
                                    tex_h: &mut self.tex_h,
                                    tex_format: &mut self.tex_format,
                                },
                                frame,
                                osd_overlay_ref.as_ref(),
                                toolbar.as_ref(),
                                overlay_ref.as_ref(),
                                None,
                            )?;
                        }
                    } else {
                        render_osd_only(canvas, osd_overlay_ref.as_ref(), toolbar.as_ref())?;
                    }
                }
            }
        }

        if resolution_changed {
            self.sync_title();
        }
        Ok(PresentStatus::Ready)
    }
}
