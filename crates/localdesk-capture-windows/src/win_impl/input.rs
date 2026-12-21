//! Monitor-relative SendInput injection, release tracking and block status.

use super::surface::enable_dpi_awareness;
use super::uipi_probe::{
    current_process_integrity_level, inspect_window_privilege, probe_input_desktop,
};
use crate::{
    evaluate_windows_input_block, monitor_norm_to_virtual_abs, MonitorBounds, WindowsIntegrityLevel,
};
use anyhow::{bail, Result};
use localdesk_core::{InputBlockStatus, InputInjector};
use localdesk_proto::keymap::hid_to_win_scancode;
use localdesk_proto::{InputEvent, InputStateTracker, MouseButton};
use std::mem::size_of;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::Win32::Foundation::{GetLastError, SetLastError, POINT, WIN32_ERROR};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_MOVE_NOCOALESCE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetCursorPos, GetForegroundWindow, GetSystemMetrics, WindowFromPoint, GA_ROOT,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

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

pub(super) fn absolute_move_flags(tracker: &InputStateTracker) -> MOUSE_EVENT_FLAGS {
    let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    if tracker.has_pressed_buttons() {
        // A release can reposition immediately after the last drag sample.
        // Windows otherwise folds both moves into one WM_MOUSEMOVE.
        flags | MOUSEEVENTF_MOVE_NOCOALESCE
    } else {
        flags
    }
}

/// Windows `SendInput` keyboard/mouse/wheel injector bound to the captured monitor.
pub struct WindowsInputInjector {
    pub(super) monitor: Arc<Mutex<MonitorBounds>>,
    pub(super) tracker: InputStateTracker,
    pub(super) submit: fn(INPUT) -> Result<(), u32>,
    pub(super) self_il: Option<WindowsIntegrityLevel>,
    pub(super) last_send_zero: Option<(Instant, u32)>,
}

impl WindowsInputInjector {
    pub fn new_shared(monitor: Arc<Mutex<MonitorBounds>>) -> Self {
        enable_dpi_awareness();
        let self_il = current_process_integrity_level();
        match self_il {
            Some(il) if !il.is_elevated_or_higher() => {
                info!(target: super::LOG_TARGET, integrity_level = %il, "windows input injector initialized");
                warn!(target: super::LOG_TARGET,
                    integrity_level = %il,
                    "windows host is running at {} IL without admin elevation; Windows UIPI will block remote input to elevated windows (such as v2rayN or Task Manager). Re-register the logon task with -RunLevel Highest via scripts/install-win11-logon-task.ps1 or run as administrator",
                    il.short_label()
                );
            }
            Some(il) => {
                info!(target: super::LOG_TARGET, integrity_level = %il, "windows input injector initialized (elevated)");
            }
            None => {
                warn!(target: super::LOG_TARGET, "windows input injector initialized (could not determine process integrity level)");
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
