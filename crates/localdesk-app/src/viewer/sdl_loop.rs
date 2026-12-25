//! Desktop event and presentation loop. SDL objects stay on the UI thread.

use super::{
    clipboard::ViewerClipboardSync,
    compute_viewport_rect,
    display::{
        collect_osd_snapshot, osd_renderer, present_frame_timed, render_osd_only,
        render_viewport_with_cursor, toggle_fullscreen, toggle_one_to_one, CachedOverlayCursor,
        CachedOverlayOsd, OsdViewState, ViewerCursorController, ViewerRenderPref,
    },
    fit_window_size, format_viewer_title,
    input::{
        emit_ephemeral_mouse_move, emit_key, sdl_mouse_button, send_control_msg,
        MOUSE_COALESCE_INTERVAL,
    },
    is_osd_toggle_shortcut, present_frame, push_recycled_frame_buf,
    shared::{CursorSnapshot, ViewerWakeEvent},
    should_forward_sdl_key, should_hide_local_cursor, should_stop_text_input,
    telemetry::ConnState,
    viewer_event_wait_ms, viewer_needs_immediate_iteration, viewer_sdl_hints,
    window::{next_monitor_from_meta, refresh_viewer_title, ViewerKeyGrab, ViewerTitleState},
    window_pos_to_normalized, ControlTxSlot, MouseCoalescer, OverlayPosition, SdlCreator,
    SdlTexTarget, ViewCursorOverlay, ViewOsdOverlay, ViewerDisplay, ViewerRedrawState,
    ViewerTitleParams, ViewerUiShared,
};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use crate::cuda_gl::{GlCursorOverlay, GlHudOverlay};
use crate::decode_profile::RenderTimes;
use crate::osd::{
    choose_osd_scale, format_input_block_banner_rows, format_osd_lines, OsdRasterCache, OsdSampler,
    OSD_REFRESH_INTERVAL,
};
use crate::pli::PliRequest;
use anyhow::{anyhow, Result};
use localdesk_core::{LatencyStats, RawFrame};
use localdesk_media::DecodedFrame;
use localdesk_proto::keymap::{hid_to_evdev, HID_KEY_RIGHT_CTRL};
use localdesk_proto::{
    unix_now_us, ControlMsg, InputEvent, InputStateTracker, PixelFormat, PointerAction,
};
use sdl2::event::{Event, WindowEvent};
use sdl2::keyboard::{Keycode, Mod};
use sdl2::mouse::MouseWheelDirection;
use sdl2::pixels::PixelFormatEnum;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::info;

const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(400);

fn set_viewer_stream_paused(
    stream_paused: &mut bool,
    paused: bool,
    shared: &ViewerUiShared,
    is_connected: bool,
    ctrl_tx: &ControlTxSlot,
) -> bool {
    if *stream_paused != paused {
        *stream_paused = paused;
        shared.stream_paused.store(paused, Ordering::Release);
        if is_connected {
            send_control_msg(ctrl_tx, ControlMsg::SetStreaming { paused });
        }
        return true;
    }
    false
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
    let recycle_pool = &shared.recycle_pool;
    let closed = &shared.ui_closed;
    let host_locked = &shared.host_locked;
    let ctrl_tx = &shared.ctrl_slot;
    let clock_offset_us = &shared.clock_offset_us;
    let incoming_clip = &shared.incoming_clip;
    let incoming_clip_png = &shared.incoming_clip_png;
    let outgoing_clip_png_slot = &shared.outgoing_clip_png_slot;
    let remote_cursor = &shared.remote_cursor;

    let sdl = sdl2::init().map_err(|e| anyhow!("sdl2::init: {e}"))?;
    for &(key, val) in viewer_sdl_hints() {
        let _ = sdl2::hint::set(key, val);
    }
    let video = sdl.video().map_err(|e| anyhow!("sdl2 video: {e}"))?;
    if should_stop_text_input(enable_input) {
        video.text_input().stop();
    }

    let mut stream_w = initial_w.max(16);
    let mut stream_h = initial_h.max(16);
    let mut last_host_locked = host_locked.load(Ordering::Acquire);
    let mut last_input_block: Option<String> = shared
        .input_block_reason
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let (win_w, win_h) = fit_window_size(initial_w, initial_h, 1280, 720);
    let (init_host_name, init_encoder_label) = shared
        .display_meta
        .lock()
        .map(|g| (g.host_name.clone(), g.encoder_label.clone()))
        .unwrap_or_else(|_| ("host".to_string(), "video".to_string()));
    let initial_title = format_viewer_title(&ViewerTitleParams {
        host_name: &init_host_name,
        stream_w,
        stream_h,
        encoder_label: &init_encoder_label,
        one_to_one: false,
        fullscreen: initial_fullscreen,
        enable_input,
        grabbed: false,
        host_locked: last_host_locked,
        input_blocked: last_input_block.is_some(),
        reconnect_banner: None,
        monitor_badge: None,
        report: None,
    });
    let (mut display, _vdrv, mut rname) = ViewerDisplay::open_with_pref(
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
            if let Ok(mut request) = shared.resolution.lock() {
                request.display_ready((mode.w as u32, mode.h as u32));
            }
        }
        _ => tracing::warn!("physical display mode unavailable, skipping resolution matching"),
    }
    shared.display_opened(display.is_cuda_gl());
    let mut fullscreen =
        display.window().fullscreen_state() != sdl2::video::FullscreenType::Off;

    let mut key_grab = ViewerKeyGrab::new(display.window(), Arc::clone(latest));
    let mut hook_events: Vec<(u32, bool)> = Vec::with_capacity(32);

    let texture_creator = SdlCreator::new();
    let mut tex_w = stream_w;
    let mut tex_h = stream_h;
    let mut tex_format = PixelFormat::I420;
    let mut texture = display.sdl_texture(&texture_creator, tex_w, tex_h)?;
    let mut last_frame: Option<RawFrame> = None;
    let mut redraw_state = ViewerRedrawState::default();

    let mut event_pump = sdl.event_pump().map_err(|e| anyhow!("sdl2 event_pump: {e}"))?;
    let ev_sub = sdl.event().map_err(|e| anyhow!("sdl2 event: {e}"))?;
    ev_sub
        .register_custom_event::<ViewerWakeEvent>()
        .map_err(|e| anyhow!("register SDL wake event: {e}"))?;
    let _wake_guard = latest.install_sdl_wake(ev_sub.event_sender());
    let mut pending_first_event: Option<Event> = None;
    let mut stats = LatencyStats::new(120);
    let mut last_hud = Instant::now();
    let mut one_to_one = false;
    let mut grabbed = false;
    let mut stream_paused = false;
    let mut last_rctrl_tap: Option<Instant> = None;
    let mut tracker = InputStateTracker::new();
    let mut coalescer = MouseCoalescer::new(MOUSE_COALESCE_INTERVAL);
    let mut clip_sync = ViewerClipboardSync::new(&video);
    let mut last_clip_poll = Instant::now();
    let mut window_focused = true;
    let mut mouse_in_viewport = true;
    let mut local_mouse_pos: Option<(f32, f32)> = None;
    let sdl_version = sdl2::version::version();
    let wheel_has_position = (sdl_version.major, sdl_version.minor) >= (2, 26);
    let mouse_util = sdl.mouse();
    let mut cursor_ctrl = ViewerCursorController::new(&mouse_util);
    let mut overlay_cursor: Option<CachedOverlayCursor<'_>> = None;
    let mut osd_enabled = initial_osd;
    let mut osd_force_refresh = initial_osd;
    let mut osd_sampler = OsdSampler::new();
    let mut osd_cache = OsdRasterCache::new();
    let mut overlay_osd: Option<CachedOverlayOsd<'_>> = None;
    let mut last_osd_refresh = Instant::now() - OSD_REFRESH_INTERVAL;
    let mut last_frame_zero_copy = false;
    let mut last_conn_state = shared.conn_state.load(Ordering::Acquire);
    let mut last_banner: Option<String> = None;

    macro_rules! sync_title {
        ($banner:expr) => {
            refresh_viewer_title(
                display.window_mut(),
                &shared.display_meta,
                ViewerTitleState {
                    stream_w,
                    stream_h,
                    one_to_one,
                    fullscreen,
                    enable_input,
                    grabbed,
                    host_locked: last_host_locked,
                    input_blocked: last_input_block.is_some(),
                    reconnect_banner: $banner,
                },
                &stats,
                &mut last_hud,
            )
        };
    }

    'main: loop {
        if closed.load(Ordering::Acquire) {
            break;
        }
        latest.clear_dirty();

        let cur_conn_state = shared.conn_state.load(Ordering::Acquire);
        let cur_banner = shared
            .reconnect_banner
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let cur_input_block = shared
            .input_block_reason
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let input_block_changed = cur_input_block != last_input_block;
        if input_block_changed {
            last_input_block = cur_input_block.clone();
            osd_force_refresh = true;
        }
        let banner_changed = cur_banner != last_banner || cur_conn_state != last_conn_state;
        if cur_conn_state == ConnState::Reconnecting && last_conn_state != ConnState::Reconnecting {
            last_rctrl_tap = None;
            if grabbed {
                grabbed = false;
                key_grab.set_grabbed(display.window_mut(), false);
            }
            cursor_ctrl.sync(false, true, None, 0, false);
            local_mouse_pos = None;
            let _ = tracker.release_all();
            let _ = coalescer.flush_pending(Instant::now());
            stats.clear();
            osd_sampler.reset();
            if osd_enabled || last_input_block.is_some() {
                osd_force_refresh = true;
            }
        } else if cur_conn_state == ConnState::Connected
            && last_conn_state == ConnState::Reconnecting
        {
            let _ = tracker.release_all();
            stats.clear();
            osd_sampler.reset();
            if osd_enabled || last_input_block.is_some() {
                osd_force_refresh = true;
            }
        }
        last_conn_state = cur_conn_state;
        last_banner = cur_banner.clone();

        if banner_changed || input_block_changed {
            sync_title!(cur_banner.as_deref());
        }

        let is_connected = cur_conn_state == ConnState::Connected;

        for event in pending_first_event.take().into_iter().chain(event_pump.poll_iter()) {
            let now = Instant::now();
            let (cur_win_w, cur_win_h) = display.window().size();
            let vp_win = compute_viewport_rect(cur_win_w, cur_win_h, stream_w, stream_h);

            match event {
                Event::Quit { .. } => break 'main,
                Event::Window { win_event, .. } => match win_event {
                    WindowEvent::FocusGained => {
                        window_focused = true;
                        if stream_paused {
                            if set_viewer_stream_paused(
                                &mut stream_paused,
                                false,
                                shared,
                                is_connected,
                                ctrl_tx,
                            ) {
                                osd_sampler.reset();
                                if osd_enabled {
                                    osd_force_refresh = true;
                                }
                            }
                            redraw_state.request_redraw();
                        }
                        if should_stop_text_input(enable_input) {
                            video.text_input().stop();
                        }
                        if enable_input && is_connected {
                            clip_sync.on_focus_gained();
                            clip_sync.poll_local(&video, ctrl_tx, outgoing_clip_png_slot);
                        }
                    }
                    WindowEvent::Restored | WindowEvent::Shown => {
                        if set_viewer_stream_paused(
                            &mut stream_paused,
                            false,
                            shared,
                            is_connected,
                            ctrl_tx,
                        ) {
                            osd_sampler.reset();
                            if osd_enabled {
                                osd_force_refresh = true;
                            }
                        }
                        redraw_state.request_redraw();
                    }
                    WindowEvent::Resized(..)
                    | WindowEvent::SizeChanged(..)
                    | WindowEvent::Exposed => {
                        redraw_state.request_redraw();
                        if osd_enabled {
                            osd_force_refresh = true;
                        }
                    }
                    WindowEvent::Leave => {
                        mouse_in_viewport = false;
                        local_mouse_pos = None;
                    }
                    WindowEvent::FocusLost => {
                        window_focused = false;
                        mouse_in_viewport = false;
                        local_mouse_pos = None;
                        last_rctrl_tap = None;
                        if grabbed {
                            grabbed = false;
                            osd_force_refresh = true;
                            key_grab.set_grabbed(display.window_mut(), false);
                            info!(target: super::LOG_TARGET, "viewer keyboard grab released on focus loss");
                            sync_title!(cur_banner.as_deref());
                        }
                        if enable_input {
                            coalescer.emit_release_all(ctrl_tx, &mut tracker);
                        }
                    }
                    WindowEvent::Minimized | WindowEvent::Hidden => {
                        window_focused = false;
                        mouse_in_viewport = false;
                        local_mouse_pos = None;
                        last_rctrl_tap = None;
                        set_viewer_stream_paused(
                            &mut stream_paused,
                            true,
                            shared,
                            is_connected,
                            ctrl_tx,
                        );
                        if grabbed {
                            grabbed = false;
                            osd_force_refresh = true;
                            key_grab.set_grabbed(display.window_mut(), false);
                            info!(target: super::LOG_TARGET, "viewer keyboard grab released on minimize/hide");
                            sync_title!(cur_banner.as_deref());
                        }
                        if enable_input {
                            coalescer.emit_release_all(ctrl_tx, &mut tracker);
                        }
                    }
                    _ => {}
                },
                Event::KeyDown {
                    keycode,
                    scancode,
                    keymod,
                    repeat,
                    ..
                } => {
                    if is_osd_toggle_shortcut(enable_input, grabbed, repeat, keycode, keymod) {
                        if enable_input && is_connected {
                            coalescer.emit_release_all(ctrl_tx, &mut tracker);
                        }
                        osd_enabled = !osd_enabled;
                        if osd_enabled {
                            osd_force_refresh = true;
                            last_osd_refresh = Instant::now() - OSD_REFRESH_INTERVAL;
                        } else if cur_input_block.is_some() && is_connected && !last_host_locked {
                            osd_sampler.reset();
                            osd_force_refresh = true;
                        } else {
                            osd_sampler.reset();
                            osd_cache.clear();
                            overlay_osd = None;
                            osd_force_refresh = false;
                            redraw_state.request_redraw();
                        }
                        continue;
                    }
                    if !is_connected {
                        if matches!(keycode, Some(Keycode::Escape)) {
                            break 'main;
                        }
                        continue;
                    }
                    if !enable_input {
                        match keycode {
                            Some(Keycode::Escape) => break 'main,
                            Some(Keycode::K) if !repeat => {
                                send_control_msg(ctrl_tx, PliRequest::UserKey.message());
                            }
                            Some(Keycode::Num1) if !repeat => {
                                toggle_one_to_one(
                                    display.window_mut(),
                                    &mut one_to_one,
                                    &mut fullscreen,
                                    stream_w,
                                    stream_h,
                                );
                                redraw_state.request_redraw();
                                osd_force_refresh = true;
                                sync_title!(cur_banner.as_deref());
                            }
                            Some(Keycode::F) if !repeat => {
                                toggle_fullscreen(
                                    display.window_mut(),
                                    &mut fullscreen,
                                    &mut one_to_one,
                                    &mut redraw_state,
                                );
                                osd_force_refresh = true;
                                sync_title!(cur_banner.as_deref());
                            }
                            Some(Keycode::M) if !repeat => {
                                if let Some(target_idx) =
                                    next_monitor_from_meta(&shared.display_meta)
                                {
                                    send_control_msg(
                                        ctrl_tx,
                                        ControlMsg::SwitchMonitor { index: target_idx },
                                    );
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if !grabbed
                        && !repeat
                        && keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
                        && keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD)
                    {
                        match keycode {
                            Some(Keycode::K) => {
                                coalescer.emit_release_all(ctrl_tx, &mut tracker);
                                send_control_msg(ctrl_tx, PliRequest::UserShortcut.message());
                                continue;
                            }
                            Some(Keycode::Num1) => {
                                coalescer.emit_release_all(ctrl_tx, &mut tracker);
                                toggle_one_to_one(
                                    display.window_mut(),
                                    &mut one_to_one,
                                    &mut fullscreen,
                                    stream_w,
                                    stream_h,
                                );
                                redraw_state.request_redraw();
                                osd_force_refresh = true;
                                sync_title!(cur_banner.as_deref());
                                continue;
                            }
                            Some(Keycode::F) => {
                                coalescer.emit_release_all(ctrl_tx, &mut tracker);
                                toggle_fullscreen(
                                    display.window_mut(),
                                    &mut fullscreen,
                                    &mut one_to_one,
                                    &mut redraw_state,
                                );
                                osd_force_refresh = true;
                                sync_title!(cur_banner.as_deref());
                                continue;
                            }
                            Some(Keycode::M) => {
                                coalescer.emit_release_all(ctrl_tx, &mut tracker);
                                if let Some(target_idx) =
                                    next_monitor_from_meta(&shared.display_meta)
                                {
                                    send_control_msg(
                                        ctrl_tx,
                                        ControlMsg::SwitchMonitor { index: target_idx },
                                    );
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }

                    let Some(sc) = scancode else { continue };
                    let hid = sc as i32 as u32;
                    if !repeat {
                        if hid == HID_KEY_RIGHT_CTRL {
                            if last_rctrl_tap.is_some_and(|t| t.elapsed() <= DOUBLE_TAP_WINDOW) {
                                last_rctrl_tap = None;
                                grabbed = !grabbed;
                                osd_force_refresh = true;
                                key_grab.set_grabbed(display.window_mut(), grabbed);
                                coalescer.emit_release_all(ctrl_tx, &mut tracker);
                                info!(target: super::LOG_TARGET, grabbed, "viewer keyboard grab state changed");
                                sync_title!(cur_banner.as_deref());
                                continue;
                            }
                            last_rctrl_tap = Some(now);
                        } else {
                            last_rctrl_tap = None;
                        }

                        if should_forward_sdl_key(grabbed, key_grab.is_hook_active(), hid)
                            && hid_to_evdev(hid).is_some()
                        {
                            emit_key(ctrl_tx, &mut tracker, hid, true);
                        }
                    }
                }
                Event::KeyUp { scancode, .. } => {
                    if !enable_input || !is_connected {
                        continue;
                    }
                    let Some(sc) = scancode else { continue };
                    let hid = sc as i32 as u32;
                    if should_forward_sdl_key(grabbed, key_grab.is_hook_active(), hid)
                        && hid_to_evdev(hid).is_some()
                    {
                        emit_key(ctrl_tx, &mut tracker, hid, false);
                    }
                }
                Event::MouseMotion { x, y, .. } if enable_input && is_connected => {
                    if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                        mouse_in_viewport = true;
                        local_mouse_pos = Some((nx, ny));
                        if !cursor_ctrl.is_using_native_remote()
                            && cursor_ctrl.is_local_cursor_hidden()
                        {
                            redraw_state.request_redraw();
                        }
                        if let Some(InputEvent::MouseMoveAbs { x: mx, y: my }) =
                            coalescer.push_move(nx, ny, now)
                        {
                            emit_ephemeral_mouse_move(ctrl_tx, &tracker, mx, my);
                        }
                    } else {
                        mouse_in_viewport = false;
                        local_mouse_pos = None;
                    }
                }
                Event::MouseButtonDown {
                    mouse_btn, x, y, ..
                } if enable_input && is_connected => {
                    if let Some(btn) = sdl_mouse_button(mouse_btn) {
                        if let Some((nx, ny)) = window_pos_to_normalized(x, y, vp_win) {
                            mouse_in_viewport = true;
                            local_mouse_pos = Some((nx, ny));
                            coalescer.emit_pointer_action(
                                ctrl_tx,
                                &mut tracker,
                                now,
                                local_mouse_pos,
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
                } if enable_input && is_connected => {
                    if let Some(btn) = sdl_mouse_button(mouse_btn) {
                        let position = window_pos_to_normalized(x, y, vp_win);
                        if position.is_some() {
                            local_mouse_pos = position;
                        }
                        coalescer.emit_pointer_action(
                            ctrl_tx,
                            &mut tracker,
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
                } if enable_input && is_connected => {
                    let (dx, dy) = match direction {
                        MouseWheelDirection::Flipped => (-x, -y),
                        _ => (x, y),
                    };
                    if dx != 0 || dy != 0 {
                        let position = if wheel_has_position {
                            window_pos_to_normalized(mouse_x, mouse_y, vp_win)
                        } else {
                            local_mouse_pos
                        };
                        coalescer.emit_pointer_action(
                            ctrl_tx,
                            &mut tracker,
                            now,
                            position,
                            PointerAction::Wheel { dx, dy },
                        );
                    }
                }
                Event::ClipboardUpdate { .. } if enable_input && is_connected => {
                    clip_sync.on_clipboard_update();
                    clip_sync.poll_local(&video, ctrl_tx, outgoing_clip_png_slot);
                }
                _ => {}
            }
        }

        if enable_input && is_connected {
            hook_events.clear();
            let release_needed = key_grab.drain_events(&mut hook_events);
            if grabbed && window_focused && !release_needed {
                for &(hid, pressed) in &hook_events {
                    if hid_to_evdev(hid).is_some() {
                        emit_key(ctrl_tx, &mut tracker, hid, pressed);
                    }
                }
            }
            if release_needed {
                window_focused = false;
                last_rctrl_tap = None;
                if grabbed {
                    grabbed = false;
                    osd_force_refresh = true;
                    key_grab.set_grabbed(display.window_mut(), false);
                    info!(target: super::LOG_TARGET, "viewer keyboard grab released on foreground change");
                    sync_title!(cur_banner.as_deref());
                }
                coalescer.emit_release_all(ctrl_tx, &mut tracker);
            }

            if let Some(InputEvent::MouseMoveAbs { x: mx, y: my }) =
                coalescer.poll_due(Instant::now())
            {
                emit_ephemeral_mouse_move(ctrl_tx, &tracker, mx, my);
            }
            clip_sync.apply_remote(&video, incoming_clip, incoming_clip_png);
            if (window_focused || clip_sync.should_poll_unfocused())
                && last_clip_poll.elapsed() >= Duration::from_millis(250)
            {
                clip_sync.poll_local(&video, ctrl_tx, outgoing_clip_png_slot);
                last_clip_poll = Instant::now();
            }
        }

        let (cursor_snap, cursor_dirty) = remote_cursor
            .lock()
            .map(|mut g| g.snapshot_and_clear_dirty())
            .unwrap_or_else(|_| {
                (
                    CursorSnapshot {
                        active: false,
                        visible: true,
                        pos: None,
                        shape: None,
                        shape_version: 0,
                    },
                    false,
                )
            });
        let cur_host_locked_for_cursor = host_locked.load(Ordering::Acquire);
        let control_remote_cursor = should_hide_local_cursor(
            enable_input && is_connected,
            mouse_in_viewport,
            window_focused,
            cur_host_locked_for_cursor,
            cursor_snap.active,
        );
        let has_overlay_fallback = if display.is_cuda_gl() {
            cursor_snap.shape.is_some()
        } else {
            overlay_cursor.is_some()
        };
        let using_native_cursor = cursor_ctrl.sync(
            control_remote_cursor,
            cursor_snap.visible,
            cursor_snap.shape.as_ref(),
            cursor_snap.shape_version,
            has_overlay_fallback,
        );
        if cursor_snap.active && cursor_dirty && !using_native_cursor {
            redraw_state.request_redraw();
        }
        let show_overlay_cursor = !using_native_cursor
            && is_connected
            && cursor_snap.active
            && cursor_snap.visible
            && !cur_host_locked_for_cursor;
        if show_overlay_cursor {
            if let (Some(tc), Some(bmp)) =
                (texture_creator.get(), cursor_snap.shape.as_ref())
            {
                let needs_tex = overlay_cursor
                    .as_ref()
                    .is_none_or(|c| c.shape_version != cursor_snap.shape_version);
                if needs_tex {
                    if let Ok(mut tex) = tc.create_texture_streaming(
                        PixelFormatEnum::RGBA32,
                        bmp.width,
                        bmp.height,
                    ) {
                        if tex.update(None, &bmp.rgba, (bmp.width as usize) * 4).is_ok() {
                            tex.set_blend_mode(sdl2::render::BlendMode::Blend);
                            overlay_cursor = Some(CachedOverlayCursor {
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
            overlay_cursor = None;
        }

        let show_input_block_alert = is_connected && !last_host_locked && cur_input_block.is_some();
        let show_osd = osd_enabled || show_input_block_alert;
        if show_osd
            && !stream_paused
            && (osd_force_refresh
                || banner_changed
                || input_block_changed
                || (osd_enabled && last_osd_refresh.elapsed() >= OSD_REFRESH_INTERVAL))
        {
            osd_force_refresh = false;
            last_osd_refresh = Instant::now();
            let (lw, lh) = display.window().size();
            let (dw, dh) = match &display {
                ViewerDisplay::Sdl(c) => c.output_size().unwrap_or((lw, lh)),
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                ViewerDisplay::CudaGl(gl) => gl.window().drawable_size(),
            };
            let scale = choose_osd_scale(dw, dh, lw, lh);
            let rows = if osd_enabled {
                let renderer = osd_renderer(&display, &rname, last_frame_zero_copy);
                let snap = collect_osd_snapshot(
                    last_osd_refresh,
                    shared,
                    &mut osd_sampler,
                    renderer,
                    OsdViewState {
                        stream_w,
                        stream_h,
                        fullscreen,
                        grabbed,
                        one_to_one,
                        host_locked: last_host_locked,
                        reconnect_banner: cur_banner.clone(),
                        input_block_reason: cur_input_block.clone(),
                    },
                );
                format_osd_lines(&snap)
            } else {
                format_input_block_banner_rows(cur_input_block.as_deref().unwrap_or(""))
            };
            if osd_cache.update(rows, scale) {
                if let Some(tc) = texture_creator.get() {
                    let (ow, oh) = osd_cache.dimensions();
                    if ow > 0 && oh > 0 {
                        let reuse = overlay_osd
                            .as_ref()
                            .is_some_and(|c| c.width == ow && c.height == oh);
                        if reuse {
                            if let Some(c) = overlay_osd.as_mut() {
                                if c.texture
                                    .update(None, osd_cache.rgba(), (ow as usize) * 4)
                                    .is_ok()
                                {
                                    c.version = osd_cache.version();
                                }
                            }
                        } else if let Ok(mut tex) =
                            tc.create_texture_streaming(PixelFormatEnum::RGBA32, ow, oh)
                        {
                            if tex.update(None, osd_cache.rgba(), (ow as usize) * 4).is_ok() {
                                tex.set_blend_mode(sdl2::render::BlendMode::Blend);
                                overlay_osd = Some(CachedOverlayOsd {
                                    version: osd_cache.version(),
                                    width: ow,
                                    height: oh,
                                    texture: tex,
                                });
                            }
                        }
                    }
                }
                redraw_state.request_redraw();
            }
        } else if !show_osd {
            osd_force_refresh = false;
            if osd_cache.version() > 0 || overlay_osd.is_some() {
                osd_cache.clear();
                overlay_osd = None;
                redraw_state.request_redraw();
            }
        }

        let (frame_generation, mut maybe_frame) = latest.take_for_ui()?;
        if let Some((_, _, _, Some(p))) = &mut maybe_frame {
            p.take_for_ui();
        }

        let overlay_pos = if show_overlay_cursor {
            OverlayPosition::resolve(control_remote_cursor, local_mouse_pos, cursor_snap.pos)
        } else {
            None
        };
        let overlay_ref = match (show_overlay_cursor, overlay_cursor.as_ref(), overlay_pos) {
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
            (true, Some(bmp), Some(position)) => Some(GlCursorOverlay {
                shape_version: cursor_snap.shape_version,
                width: bmp.width,
                height: bmp.height,
                rgba: &bmp.rgba,
                hotspot_x: bmp.hotspot_x,
                hotspot_y: bmp.hotspot_y,
                position,
            }),
            _ => None,
        };

        let osd_overlay_ref = match (show_osd, overlay_osd.as_ref()) {
            (true, Some(c)) if c.width > 0 && c.height > 0 => Some(ViewOsdOverlay {
                tex: &c.texture,
                width: c.width,
                height: c.height,
            }),
            _ => None,
        };
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let gl_hud_overlay = if show_osd {
            let (ow, oh) = osd_cache.dimensions();
            if ow > 0 && oh > 0 && !osd_cache.rgba().is_empty() {
                Some(GlHudOverlay {
                    version: osd_cache.version(),
                    width: ow,
                    height: oh,
                    rgba: osd_cache.rgba(),
                })
            } else {
                None
            }
        } else {
            None
        };

        let mut resolution_changed = false;
        if let Some((mut frame, mut ts, decode_start_us, mut sample)) = maybe_frame {
            let fw = frame.width();
            let fh = frame.height();
            let old_w = stream_w;
            let old_h = stream_h;
            let changed_started = if fw != stream_w || fh != stream_h {
                Some(Instant::now())
            } else {
                None
            };
            stream_w = fw;
            stream_h = fh;
            if changed_started.is_some() {
                resolution_changed = true;
                if let Ok(mut rec) = shared.recorder_slot.lock() {
                    if let Some(r) = rec.as_mut().filter(|_| latest.is_current(frame_generation)) {
                        r.update_resolution(stream_w, stream_h);
                    }
                }
                if enable_input {
                    coalescer.emit_release_all(ctrl_tx, &mut tracker);
                }
                if one_to_one {
                    let _ = display.window_mut().set_size(stream_w, stream_h);
                }
            }
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let mut busy = false;
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            if let Some(name) = display.present_gl_or_fallback(
                &mut frame,
                &shared.prefer_cuda_zero_copy,
                |gl, frame| {
                    let times = sample.as_mut().map(|p| p.render());
                    let hud = gl_hud_overlay.as_ref();
                    let cursor = gl_overlay.as_ref();
                    match frame {
                        DecodedFrame::Cuda(cuda) => {
                            busy = !gl.try_present_cuda(cuda, hud, cursor, times)?;
                            Ok(())
                        }
                        DecodedFrame::Cpu(raw) => gl.present_cpu(raw, hud, cursor, times),
                    }
                },
            )? {
                rname = name;
                tex_w = fw;
                tex_h = fh;
                tex_format = PixelFormat::I420;
                texture = display.sdl_texture(&texture_creator, fw, fh)?;
                if grabbed {
                    coalescer.emit_release_all(ctrl_tx, &mut tracker);
                    grabbed = false;
                }
                key_grab = ViewerKeyGrab::new(display.window(), Arc::clone(latest));
                osd_force_refresh = show_osd;
                if let Some(p) = &mut sample {
                    *p.render() = RenderTimes::default();
                }
            }
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            if busy {
                if !latest
                    .defer_if_latest(frame_generation, (frame, ts, decode_start_us, sample))?
                {
                    if let Ok(guard) = shared.recorder_slot.lock() {
                        if let Some(rec) = guard.as_ref().filter(|_| latest.is_current(frame_generation)) {
                            rec.counters.present_overwritten.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                // Poll next tick without blocking input, spinning, or accounting
                // a deferred frame as presented. New SDL events wake us early.
                pending_first_event = event_pump.wait_event_timeout(1);
                continue;
            }
            let uploaded = match (&mut display, frame) {
                (ViewerDisplay::Sdl(canvas), DecodedFrame::Cpu(raw)) => {
                    last_frame_zero_copy = false;
                    let ok = if let (Some(tc), Some(tex)) =
                        (texture_creator.get(), texture.as_mut())
                    {
                        present_frame_timed(
                            canvas,
                            &mut SdlTexTarget {
                                creator: tc,
                                texture: tex,
                                tex_w: &mut tex_w,
                                tex_h: &mut tex_h,
                                tex_format: &mut tex_format,
                            },
                            &raw,
                            osd_overlay_ref.as_ref(),
                            overlay_ref.as_ref(),
                            sample.as_mut().map(|p| p.render()),
                        )?
                    } else {
                        false
                    };
                    if let Some(old) = last_frame.replace(raw) {
                        push_recycled_frame_buf(recycle_pool, old.data);
                    }
                    ok
                }
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                (ViewerDisplay::CudaGl(_), DecodedFrame::Cuda(_)) => {
                    last_frame_zero_copy = true;
                    if let Some(old) = last_frame.take() {
                        push_recycled_frame_buf(recycle_pool, old.data);
                    }
                    true
                }
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                (ViewerDisplay::CudaGl(_), DecodedFrame::Cpu(raw)) => {
                    last_frame_zero_copy = false;
                    if let Some(old) = last_frame.replace(raw) {
                        push_recycled_frame_buf(recycle_pool, old.data);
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
                    new_w = stream_w,
                    new_h = stream_h,
                    one_to_one,
                    recovery_ms = started.elapsed().as_secs_f64() * 1000.0,
                    "stream resolution changed; rebuilt viewer texture and viewport"
                );
            }
            redraw_state.on_frame_presented();
            if uploaded {
                ts.present_us = unix_now_us();
                if let Some(p) = &mut sample {
                    p.consumed(&rname, ts);
                }
                let offset = clock_offset_us.load(Ordering::Acquire);
                stats.push_timestamps_with_decode_start(ts, offset, decode_start_us);
                if osd_enabled {
                    osd_sampler.record_presented(Instant::now(), ts, offset, decode_start_us);
                }
                if let Ok(mut rec) = shared.recorder_slot.lock() {
                    if let Some(r) = rec.as_mut().filter(|_| latest.is_current(frame_generation)) {
                        r.record_presented(ts, offset, decode_start_us);
                    }
                }
            }
        } else if redraw_state.take_redraw() {
            match &mut display {
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                ViewerDisplay::CudaGl(gl) => {
                    gl.redraw_current_surface(gl_hud_overlay.as_ref(), gl_overlay.as_ref());
                }
                ViewerDisplay::Sdl(canvas) => {
                    if let (Some(frame), Some(tc), Some(tex)) =
                        (last_frame.as_ref(), texture_creator.get(), texture.as_mut())
                    {
                        if frame.width == tex_w
                            && frame.height == tex_h
                            && frame.format == tex_format
                        {
                            render_viewport_with_cursor(
                                canvas,
                                tex,
                                frame.width,
                                frame.height,
                                osd_overlay_ref.as_ref(),
                                overlay_ref.as_ref(),
                            )?;
                        } else {
                            let _ = present_frame(
                                canvas,
                                &mut SdlTexTarget {
                                    creator: tc,
                                    texture: tex,
                                    tex_w: &mut tex_w,
                                    tex_h: &mut tex_h,
                                    tex_format: &mut tex_format,
                                },
                                frame,
                                osd_overlay_ref.as_ref(),
                                overlay_ref.as_ref(),
                            )?;
                        }
                    } else if let Some(osd) = osd_overlay_ref.as_ref() {
                        render_osd_only(canvas, osd)?;
                    }
                }
            }
        }

        if let Ok(mut rec) = shared.recorder_slot.lock() {
            if let Some(r) = rec.as_mut() {
                r.maybe_emit_interval();
            }
        }

        let cur_host_locked = host_locked.load(Ordering::Acquire);
        let locked_changed = cur_host_locked != last_host_locked;
        if locked_changed {
            last_host_locked = cur_host_locked;
        }
        let monitor_meta_changed = shared.monitor_meta_dirty.swap(false, Ordering::AcqRel);
        if (osd_enabled || last_input_block.is_some())
            && (locked_changed || resolution_changed || monitor_meta_changed)
        {
            osd_force_refresh = true;
        }
        if locked_changed
            || resolution_changed
            || monitor_meta_changed
            || last_hud.elapsed() >= Duration::from_millis(500)
        {
            sync_title!(cur_banner.as_deref());
        }

        if latest.prepare_sdl_wait(
            closed,
            viewer_needs_immediate_iteration(
                redraw_state.needs_redraw(),
                osd_force_refresh,
                show_osd,
                stream_paused,
            ),
        ) {
            let now = Instant::now();
            let mouse_due = if enable_input && is_connected {
                coalescer.next_due_in(now)
            } else {
                None
            };
            let clip_due = if enable_input
                && is_connected
                && (window_focused || clip_sync.should_poll_unfocused())
            {
                Some(Duration::from_millis(250).saturating_sub(now.duration_since(last_clip_poll)))
            } else {
                None
            };
            let osd_due = if osd_enabled && !stream_paused {
                Some(OSD_REFRESH_INTERVAL.saturating_sub(now.duration_since(last_osd_refresh)))
            } else {
                None
            };
            let wait_ms = viewer_event_wait_ms(mouse_due, clip_due, osd_due);
            if wait_ms > 0 {
                pending_first_event = event_pump.wait_event_timeout(wait_ms);
            }
        }
    }

    if enable_input {
        if grabbed {
            key_grab.set_grabbed(display.window_mut(), false);
        }
        coalescer.emit_release_all(ctrl_tx, &mut tracker);
    }

    Ok(())
}
