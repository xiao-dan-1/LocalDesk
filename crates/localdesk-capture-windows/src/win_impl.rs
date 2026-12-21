//! Windows adapters and shared Win32 string conversion.

mod capturer;
mod clipboard;
mod input;
mod key_grab;
mod pipeline;
mod surface;
mod uipi_probe;

pub use capturer::DxgiCapturer;
pub use clipboard::{WinClipboardChange, WindowsClipboard};
pub use input::WindowsInputInjector;
pub use key_grab::{GrabbedKeyEvent, WindowsKeyGrabHook};
pub use pipeline::list_dxgi_monitors;
pub use surface::enable_dpi_awareness;
pub use uipi_probe::{
    current_process_integrity_level, inspect_windows_host_readiness, probe_input_desktop,
};

// Preserve the original tracing target for platform logs.
const LOG_TARGET: &str = module_path!();

// Keep the original win_impl::* test paths when filtering Windows tests.
#[cfg(test)]
use crate::MonitorBounds;
#[cfg(test)]
use input::absolute_move_flags;
#[cfg(test)]
use localdesk_core::InputInjector;
#[cfg(test)]
use localdesk_proto::{InputEvent, InputStateTracker, MouseButton};
#[cfg(test)]
use std::sync::{Arc, Mutex};
#[cfg(test)]
use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
#[cfg(test)]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_MOVE_NOCOALESCE, MOUSEEVENTF_VIRTUALDESK,
};

fn utf16_cstr(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[test]
fn only_held_mouse_buttons_disable_windows_move_coalescing() {
    let mut tracker = InputStateTracker::new();
    let hover = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let drag = hover | MOUSEEVENTF_MOVE_NOCOALESCE;
    let button = |button, pressed| InputEvent::MouseButton { button, pressed };
    tracker.apply(&InputEvent::Key {
        scancode: 4,
        pressed: true,
    });
    assert_eq!(absolute_move_flags(&tracker), hover);
    tracker.apply(&button(MouseButton::Left, true));
    assert_eq!(absolute_move_flags(&tracker), drag);
    tracker.apply(&button(MouseButton::X2, true));
    tracker.apply(&button(MouseButton::Left, false));
    assert_eq!(absolute_move_flags(&tracker), drag);
    tracker.apply(&button(MouseButton::X2, false));
    assert_eq!(absolute_move_flags(&tracker), hover);
    tracker.apply(&button(MouseButton::Right, true));
    tracker.release_all();
    assert_eq!(absolute_move_flags(&tracker), hover);
}

#[test]
fn refused_input_keeps_only_the_releases_still_owed_to_windows() {
    let mut device = WindowsInputInjector {
        monitor: Arc::new(Mutex::new(MonitorBounds {
            left: 0,
            top: 0,
            width: 2560,
            height: 1440,
        })),
        tracker: InputStateTracker::new(),
        submit: |_| Err(0),
        self_il: None,
        last_send_zero: None,
    };
    let button = |button, pressed| InputEvent::MouseButton { button, pressed };
    assert!(device.inject(&button(MouseButton::Left, true)).is_err());
    assert_eq!(device.last_send_zero.map(|(_, code)| code), Some(0));
    assert_eq!(device.tracker.active_count(), 0);

    device.submit = |input| {
        assert_eq!(input.r#type, INPUT_MOUSE);
        if unsafe { input.Anonymous.mi.dwFlags } == MOUSEEVENTF_LEFTUP {
            Err(ERROR_ACCESS_DENIED.0)
        } else {
            Ok(())
        }
    };
    device.inject(&button(MouseButton::Left, true)).unwrap();
    device.inject(&button(MouseButton::Right, true)).unwrap();
    assert!(device.last_send_zero.is_none());
    assert!(device.inject(&button(MouseButton::Left, false)).is_err());
    assert!(device.inject(&InputEvent::ReleaseAll).is_err());
    assert_eq!(
        device.tracker.pending_releases(),
        [button(MouseButton::Left, false)]
    );
    device.submit = |_| Ok(());
    device.release_all().unwrap();
    assert_eq!(device.tracker.active_count(), 0);
}
