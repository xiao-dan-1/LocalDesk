//! Window title, monitor selection, keyboard grabs and event scheduling.

#[cfg(target_os = "windows")]
use super::shared::wake_viewer_latest;
use super::shared::{lock_unpoison, ViewerDisplayMeta};
use super::LatestFrameSlot;
use localdesk_core::{LatencyReport, LatencyStats};
use localdesk_proto::keymap::is_gui_key;
use localdesk_proto::MonitorInfoMsg;
use sdl2::keyboard::{Keycode, Mod};
#[cfg(target_os = "windows")]
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};
#[cfg(target_os = "windows")]
use tracing::warn;

#[derive(Default, Debug)]
pub(crate) struct ViewerRedrawState {
    needs_redraw: bool,
}

impl ViewerRedrawState {
    pub(crate) fn request_redraw(&mut self) {
        self.needs_redraw = true;
    }

    #[cfg(test)]
    pub(crate) fn should_wait_for_frame(&self, has_pending_frame: bool) -> bool {
        !has_pending_frame && !self.needs_redraw
    }

    pub(crate) fn needs_redraw(&self) -> bool {
        self.needs_redraw
    }

    pub(crate) fn on_frame_presented(&mut self) {
        self.needs_redraw = false;
    }

    pub(crate) fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.needs_redraw)
    }
}

pub(crate) fn viewer_sdl_hints() -> &'static [(&'static str, &'static str)] {
    &[
        ("SDL_RENDER_SCALE_QUALITY", "2"),
        ("SDL_IME_SHOW_UI", "0"),
        ("SDL_ALLOW_ALT_TAB_WHILE_GRABBED", "0"),
        ("SDL_GRAB_KEYBOARD", "1"),
        #[cfg(target_os = "windows")]
        ("SDL_RENDER_DRIVER", "direct3d11"),
    ]
}

pub(crate) fn should_stop_text_input(enable_input: bool) -> bool {
    enable_input
}

pub(super) struct ViewerTitleState<'a> {
    pub(super) stream_w: u32,
    pub(super) stream_h: u32,
    pub(super) one_to_one: bool,
    pub(super) fullscreen: bool,
    pub(super) enable_input: bool,
    pub(super) grabbed: bool,
    pub(super) host_locked: bool,
    pub(super) input_blocked: bool,
    pub(super) reconnect_banner: Option<&'a str>,
}

pub(super) fn refresh_viewer_title(
    window: &mut sdl2::video::Window,
    display_meta: &Mutex<ViewerDisplayMeta>,
    state: ViewerTitleState<'_>,
    stats: &LatencyStats,
    last_hud: &mut Instant,
) {
    let report = stats.report();
    let (host_name, encoder_label, monitor_badge) = {
        let g = lock_unpoison(display_meta);
        (
            g.host_name.clone(),
            g.encoder_label.clone(),
            format_monitor_badge(&g.monitors, g.active_monitor),
        )
    };
    let title = format_viewer_title(&ViewerTitleParams {
        host_name: &host_name,
        stream_w: state.stream_w,
        stream_h: state.stream_h,
        encoder_label: &encoder_label,
        one_to_one: state.one_to_one,
        fullscreen: state.fullscreen,
        enable_input: state.enable_input,
        grabbed: state.grabbed,
        host_locked: state.host_locked,
        input_blocked: state.input_blocked,
        reconnect_banner: state.reconnect_banner,
        monitor_badge: monitor_badge.as_deref(),
        report: report.as_ref(),
    });
    let _ = window.set_title(&title);
    *last_hud = Instant::now();
}

/// Returns true when the SDL loop must process another iteration without
/// waiting for events. A stale OSD refresh flag must not spin the loop when
/// OSD is hidden or streaming is paused.
pub(crate) fn viewer_needs_immediate_iteration(
    redraw_needed: bool,
    osd_force_refresh: bool,
    show_osd: bool,
    stream_paused: bool,
) -> bool {
    redraw_needed || (osd_force_refresh && show_osd && !stream_paused)
}

pub(crate) fn viewer_event_wait_ms(
    mouse_due_in: Option<Duration>,
    clip_poll_due_in: Option<Duration>,
    osd_due_in: Option<Duration>,
) -> u32 {
    let mut min_dur = Duration::from_millis(100);
    for d in [mouse_due_in, clip_poll_due_in, osd_due_in]
        .into_iter()
        .flatten()
    {
        if d < min_dur {
            min_dur = d;
        }
    }
    if min_dur.is_zero() {
        return 0;
    }
    let millis = min_dur.as_micros().div_ceil(1000);
    (millis as u32).clamp(1, 100)
}

use localdesk_control::shortcuts::{
    match_viewer_shortcut, ModifierMask, ShortcutKey, ViewerShortcutAction,
};

pub(super) fn viewer_shortcut(
    keycode: Option<Keycode>,
    keymod: Mod,
    right_ctrl: bool,
    enable_input: bool,
    grabbed: bool,
    connected: bool,
    repeat: bool,
) -> Option<ViewerShortcutAction> {
    let key = if right_ctrl {
        ShortcutKey::RightCtrl
    } else {
        match keycode? {
            Keycode::I => ShortcutKey::Letter('I'),
            Keycode::K => ShortcutKey::Letter('K'),
            Keycode::M => ShortcutKey::Letter('M'),
            Keycode::F => ShortcutKey::Letter('F'),
            Keycode::Num1 => ShortcutKey::Digit(1),
            Keycode::Escape => ShortcutKey::Escape,
            _ => return None,
        }
    };
    let mods = ModifierMask {
        ctrl: keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD),
        shift: keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD),
    };
    match_viewer_shortcut(key, mods, enable_input, grabbed, connected, repeat)
}

#[cfg(test)]
pub(crate) fn is_osd_toggle_shortcut(
    enable_input: bool,
    grabbed: bool,
    repeat: bool,
    keycode: Option<Keycode>,
    keymod: Mod,
) -> bool {
    viewer_shortcut(keycode, keymod, false, enable_input, grabbed, true, repeat)
        == Some(ViewerShortcutAction::ToggleOsd)
}

/// Filters SDL2 keyboard events for mode isolation and Windows hook deduplication.
///
/// - In Non-Grab mode (`!grabbed`), GUI (`Win`/`Super`) keys belong to the local OS and must never
///   leak to the remote host.
/// - When the foreground-scoped Windows `WH_KEYBOARD_LL` hook is active (`hook_active`), GUI keys
///   are forwarded strictly by the hook channel so SDL2 cannot deliver duplicates.
pub(crate) fn should_forward_sdl_key(grabbed: bool, hook_active: bool, hid: u32) -> bool {
    if is_gui_key(hid) {
        grabbed && !hook_active
    } else {
        true
    }
}

pub(crate) struct ViewerTitleParams<'a> {
    pub host_name: &'a str,
    pub stream_w: u32,
    pub stream_h: u32,
    pub encoder_label: &'a str,
    pub one_to_one: bool,
    pub fullscreen: bool,
    pub enable_input: bool,
    pub grabbed: bool,
    pub host_locked: bool,
    pub input_blocked: bool,
    pub reconnect_banner: Option<&'a str>,
    pub monitor_badge: Option<&'a str>,
    pub report: Option<&'a LatencyReport>,
}

pub(super) fn active_monitor_position(monitors: &[MonitorInfoMsg], active: u32) -> Option<usize> {
    if monitors.len() <= 1 {
        return None;
    }
    let pos = monitors
        .iter()
        .position(|m| m.index == active)
        .unwrap_or(0);
    Some(pos)
}

pub(crate) fn next_monitor_index(monitors: &[MonitorInfoMsg], active: u32) -> Option<u32> {
    let pos = active_monitor_position(monitors, active)?;
    Some(monitors[(pos + 1) % monitors.len()].index)
}

pub(crate) fn format_monitor_badge(
    monitors: &[MonitorInfoMsg],
    active: u32,
) -> Option<String> {
    let pos = active_monitor_position(monitors, active)?;
    let name = monitors[pos].name.trim();
    let short_name = name.strip_prefix("\\\\.\\").unwrap_or(name);
    if short_name.is_empty() {
        Some(format!("Mon {}/{}", pos + 1, monitors.len()))
    } else {
        Some(format!("Mon {}/{}: {}", pos + 1, monitors.len(), short_name))
    }
}

pub(super) fn next_monitor_from_meta(display_meta: &Mutex<ViewerDisplayMeta>) -> Option<u32> {
    let g = lock_unpoison(display_meta);
    next_monitor_index(&g.monitors, g.active_monitor)
}

/// Formats the Viewer window title, placing `RECONNECTING`, `HOST LOCKED`, or `GRABBED` and
/// escape hints at the front so narrow windows never truncate active status.
pub(crate) fn format_viewer_title(p: &ViewerTitleParams<'_>) -> String {
    let scale_mode = if p.one_to_one { "1:1" } else { "Fit" };
    let metrics = match p.report {
        Some(r) => format!(
            " | {:.1} fps | enc {:.1}/{:.1}ms net {:.1}/{:.1}ms dec {:.1}/{:.1}ms tot {:.1}/{:.1}ms",
            r.fps,
            r.encode.p50_ms,
            r.encode.p95_ms,
            r.net.p50_ms,
            r.net.p95_ms,
            r.decode.p50_ms,
            r.decode.p95_ms,
            r.total.p50_ms,
            r.total.p95_ms
        ),
        None => String::new(),
    };
    let fs_prefix = if p.fullscreen { "[FS] " } else { "" };
    let mon_prefix = match p.monitor_badge {
        Some(b) => format!("[{b}] "),
        None => String::new(),
    };
    if let Some(banner) = p.reconnect_banner {
        return format!(
            "[{banner} | Esc=Quit] {fs_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]",
            p.host_name, p.stream_w, p.stream_h, p.encoder_label
        );
    }
    if p.host_locked {
        return format!(
            "[HOST LOCKED | run: localdesk unlock] {fs_prefix}{mon_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]{metrics}",
            p.host_name, p.stream_w, p.stream_h, p.encoder_label
        );
    }
    let block_prefix = if p.input_blocked {
        "[INPUT BLOCKED] "
    } else {
        ""
    };
    match (p.enable_input, p.grabbed) {
        (false, _) => {
            let hint = if p.monitor_badge.is_some() {
                "1=1:1 F=FS K=Keyframe M=Mon I=OSD"
            } else {
                "1=1:1 F=FS K=Keyframe I=OSD"
            };
            format!(
                "{block_prefix}{fs_prefix}{mon_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]{metrics} [{hint}]",
                p.host_name, p.stream_w, p.stream_h, p.encoder_label
            )
        }
        (true, false) => {
            let hint = if p.monitor_badge.is_some() {
                "2xRCtrl=Grab | Win=Local | C+S+1=1:1 | C+S+F=FS | C+S+M=Mon | C+S+I=OSD"
            } else {
                "2xRCtrl=Grab | Win=Local | C+S+1=1:1 | C+S+F=FS | C+S+I=OSD"
            };
            format!(
                "{block_prefix}{fs_prefix}{mon_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]{metrics} [{hint}]",
                p.host_name, p.stream_w, p.stream_h, p.encoder_label
            )
        }
        (true, true) => format!(
            "{block_prefix}[GRABBED | 2xRCtrl=Release] {fs_prefix}{mon_prefix}LocalDesk | {} ({}x{}) [{} {scale_mode}]{metrics}",
            p.host_name, p.stream_w, p.stream_h, p.encoder_label
        ),
    }
}

#[cfg(target_os = "windows")]
fn sdl_window_hwnd(window: &sdl2::video::Window) -> Option<isize> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct WinWmInfoWin {
        window: *mut std::ffi::c_void,
        hdc: *mut std::ffi::c_void,
        hinstance: *mut std::ffi::c_void,
    }

    #[repr(C)]
    union WinWmInfoUnion {
        win: WinWmInfoWin,
        raw: [u8; 64],
    }

    const _: () = assert!(std::mem::size_of::<WinWmInfoUnion>() == 64);

    #[repr(C)]
    struct SdlWinSysWmInfo {
        version: sdl2::sys::SDL_version,
        subsystem: u32,
        info: WinWmInfoUnion,
    }

    extern "C" {
        fn SDL_GetWindowWMInfo(window: *mut sdl2::sys::SDL_Window, info: *mut SdlWinSysWmInfo) -> i32;
    }

    const SDL_SYSWM_WINDOWS: u32 = 1;
    let mut info: SdlWinSysWmInfo = unsafe { std::mem::zeroed() };
    unsafe {
        sdl2::sys::SDL_GetVersion(&mut info.version);
        if SDL_GetWindowWMInfo(window.raw(), &mut info) == 0 {
            return None;
        }
    }
    let hwnd = unsafe { info.info.win.window };
    if info.subsystem != SDL_SYSWM_WINDOWS || hwnd.is_null() {
        return None;
    }
    Some(hwnd as isize)
}

#[cfg(target_os = "windows")]
pub(super) struct ViewerKeyGrab {
    viewer_hwnd: Option<isize>,
    wake_notify: Arc<dyn Fn() + Send + Sync>,
    hook: Option<localdesk_capture_windows::WindowsKeyGrabHook>,
    scratch: Vec<localdesk_capture_windows::GrabbedKeyEvent>,
}

#[cfg(target_os = "windows")]
impl ViewerKeyGrab {
    pub(super) fn new(window: &sdl2::video::Window, latest: LatestFrameSlot) -> Self {
        let viewer_hwnd = sdl_window_hwnd(window);
        if viewer_hwnd.is_none() {
            warn!(target: super::LOG_TARGET, "SDL_GetWindowWMInfo did not return a Win32 HWND; Windows key-grab will fall back to SDL2 grab");
        }
        let wake_notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_viewer_latest(&latest, false);
        });
        Self {
            viewer_hwnd,
            wake_notify,
            hook: None,
            scratch: Vec::with_capacity(32),
        }
    }

    pub(super) fn set_grabbed(&mut self, window: &mut sdl2::video::Window, enable: bool) {
        if !enable {
            self.hook.take();
            window.set_keyboard_grab(false);
            return;
        }
        if let Some(hwnd) = self.viewer_hwnd {
            if self.hook.is_none() {
                match localdesk_capture_windows::WindowsKeyGrabHook::start(
                    hwnd,
                    Arc::clone(&self.wake_notify),
                ) {
                    Ok(hook) => {
                        self.hook = Some(hook);
                        window.set_keyboard_grab(false);
                    }
                    Err(err) => {
                        warn!(target: super::LOG_TARGET, error = %err, "Windows key-grab hook failed; falling back to SDL2 grab");
                        window.set_keyboard_grab(true);
                    }
                }
            }
        } else {
            window.set_keyboard_grab(true);
        }
    }

    pub(super) fn is_hook_active(&self) -> bool {
        self.hook.is_some()
    }

    pub(super) fn drain_events(&mut self, out: &mut Vec<(u32, bool)>) -> bool {
        let Some(ref hook) = self.hook else {
            return false;
        };
        self.scratch.clear();
        let release_needed = hook.drain_events(&mut self.scratch);
        for ev in self.scratch.drain(..) {
            out.push((ev.hid, ev.pressed));
        }
        release_needed
    }
}

#[cfg(not(target_os = "windows"))]
pub(super) struct ViewerKeyGrab;

#[cfg(not(target_os = "windows"))]
impl ViewerKeyGrab {
    pub(super) fn new(_window: &sdl2::video::Window, _latest: LatestFrameSlot) -> Self {
        Self
    }

    pub(super) fn set_grabbed(&mut self, window: &mut sdl2::video::Window, enable: bool) {
        window.set_keyboard_grab(enable);
    }

    pub(super) fn is_hook_active(&self) -> bool {
        false
    }

    pub(super) fn drain_events(&mut self, _out: &mut Vec<(u32, bool)>) -> bool {
        false
    }
}
