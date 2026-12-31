//! Windows desktop capture (DXGI Desktop Duplication) and input injection (`SendInput`).

mod dib;
pub mod display_mode;
#[cfg(any(windows, test))]
mod dxgi;
mod key_grab_state;
mod monitor;
mod pointer;
#[cfg(test)]
mod tests;
mod uipi;
#[cfg(target_os = "windows")]
mod win_impl;

pub use dib::{bgra_to_cf_dib, cf_dib_to_bgra};
pub use key_grab_state::{
    HookKeyAction, RawWinKeyEvent, WinKeyGrabState, WIN_ALTGR_FAKE_LCTRL_SCAN, WIN_HID_ESCAPE,
    WIN_HID_LEFT_GUI, WIN_HID_RIGHT_GUI, WIN_HID_TAB, WIN_VK_ESCAPE, WIN_VK_LCONTROL, WIN_VK_LMENU,
    WIN_VK_LWIN, WIN_VK_RCONTROL, WIN_VK_RMENU, WIN_VK_RWIN, WIN_VK_TAB,
};
pub use monitor::{
    monitor_norm_to_virtual_abs, select_monitor_index, DxgiInitialFrameGate, MonitorBounds,
    MonitorInfo,
};
pub use pointer::{
    pointer_shape_to_rgba, ConvertedCursorBitmap, PointerShape, PointerShapeKind, PointerState,
};
pub use uipi::{
    evaluate_windows_input_block, sanitize_ascii_label, InputDesktopProbe, TargetProcessPrivilege,
    WindowPrivilegeObservation, WindowsDoctorReport, WindowsIntegrityLevel,
};

#[cfg(target_os = "windows")]
pub use win_impl::{
    current_process_integrity_level, enable_dpi_awareness, inspect_windows_host_readiness,
    list_dxgi_monitors, probe_input_desktop, DxgiCapturer, GrabbedKeyEvent, WinClipboardChange,
    WindowsClipboard, WindowsInputInjector, WindowsKeyGrabHook,
};

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;
