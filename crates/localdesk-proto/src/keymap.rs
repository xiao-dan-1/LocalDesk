//! Cross-platform USB HID Usage Page 0x07 scancode mappings.
//!
//! Wire `InputEvent::Key { scancode, .. }` uses USB HID Keyboard/Keypad usage
//! IDs (matching SDL2 `Scancode` enum discriminants) so Viewer and Host stay
//! layout-independent across Linux (`evdev` + XKB on host) and Windows (Set 1
//! Make/Break scancodes).

use crate::MouseButton;

/// USB HID usage code for letter L.
pub const HID_KEY_L: u32 = 0x0F;
/// USB HID usage code for Escape.
pub const HID_KEY_ESCAPE: u32 = 0x29;
/// USB HID usage code for Tab.
pub const HID_KEY_TAB: u32 = 0x2B;
/// USB HID usage code for Left Control.
pub const HID_KEY_LEFT_CTRL: u32 = 0xE0;
/// USB HID usage code for Left Shift.
pub const HID_KEY_LEFT_SHIFT: u32 = 0xE1;
/// USB HID usage code for Left Alt.
pub const HID_KEY_LEFT_ALT: u32 = 0xE2;
/// USB HID usage code for Left GUI (Windows / Super).
pub const HID_KEY_LEFT_GUI: u32 = 0xE3;
/// USB HID usage code for Right Control.
pub const HID_KEY_RIGHT_CTRL: u32 = 0xE4;
/// USB HID usage code for Right Shift.
pub const HID_KEY_RIGHT_SHIFT: u32 = 0xE5;
/// USB HID usage code for Right Alt.
pub const HID_KEY_RIGHT_ALT: u32 = 0xE6;
/// USB HID usage code for Right GUI (Windows / Super).
pub const HID_KEY_RIGHT_GUI: u32 = 0xE7;

/// Windows PS/2 Set 1 hardware scancode (`KEYBDINPUT::wScan` + `KEYEVENTF_EXTENDEDKEY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinScanCode {
    pub code: u16,
    pub extended: bool,
}

#[derive(Debug, Clone, Copy)]
struct KeyEntry {
    web: &'static str,
    hid: u32,
    evdev: u32,
    win_scan: u16,
    win_ext: bool,
}

/// Physical KeyboardEvent.code names. ISO # shares Backslash on the web.
/// IntlHash also permits explicitly addressing that HID usage from the CLI.
pub fn web_code_to_hid(code: &str) -> Option<u32> {
    KEY_TABLE.iter().find(|key| key.web == code).map(|key| key.hid)
}

#[test]
fn all_web_keys_are_unique_and_addressable() {
    for key in KEY_TABLE {
        assert_eq!(web_code_to_hid(key.web), Some(key.hid));
    }
    for (code, hid) in [("KeyA",4),("ControlLeft",224),("MetaLeft",227),("NumpadEnter",88),("F12",69),("Digit0",39),("ArrowUp",82)] {
        assert_eq!(web_code_to_hid(code),Some(hid));
    }
    assert_eq!(web_code_to_hid("keyA"),None);
}

const KEY_TABLE: &[KeyEntry] = &[
    // Letters A-Z (USB HID 0x04..=0x1D)
    KeyEntry { web: "KeyA", hid: 0x04, evdev: 30, win_scan: 0x1E, win_ext: false }, // A
    KeyEntry { web: "KeyB", hid: 0x05, evdev: 48, win_scan: 0x30, win_ext: false }, // B
    KeyEntry { web: "KeyC", hid: 0x06, evdev: 46, win_scan: 0x2E, win_ext: false }, // C
    KeyEntry { web: "KeyD", hid: 0x07, evdev: 32, win_scan: 0x20, win_ext: false }, // D
    KeyEntry { web: "KeyE", hid: 0x08, evdev: 18, win_scan: 0x12, win_ext: false }, // E
    KeyEntry { web: "KeyF", hid: 0x09, evdev: 33, win_scan: 0x21, win_ext: false }, // F
    KeyEntry { web: "KeyG", hid: 0x0A, evdev: 34, win_scan: 0x22, win_ext: false }, // G
    KeyEntry { web: "KeyH", hid: 0x0B, evdev: 35, win_scan: 0x23, win_ext: false }, // H
    KeyEntry { web: "KeyI", hid: 0x0C, evdev: 23, win_scan: 0x17, win_ext: false }, // I
    KeyEntry { web: "KeyJ", hid: 0x0D, evdev: 36, win_scan: 0x24, win_ext: false }, // J
    KeyEntry { web: "KeyK", hid: 0x0E, evdev: 37, win_scan: 0x25, win_ext: false }, // K
    KeyEntry { web: "KeyL", hid: HID_KEY_L, evdev: 38, win_scan: 0x26, win_ext: false }, // L
    KeyEntry { web: "KeyM", hid: 0x10, evdev: 50, win_scan: 0x32, win_ext: false }, // M
    KeyEntry { web: "KeyN", hid: 0x11, evdev: 49, win_scan: 0x31, win_ext: false }, // N
    KeyEntry { web: "KeyO", hid: 0x12, evdev: 24, win_scan: 0x18, win_ext: false }, // O
    KeyEntry { web: "KeyP", hid: 0x13, evdev: 25, win_scan: 0x19, win_ext: false }, // P
    KeyEntry { web: "KeyQ", hid: 0x14, evdev: 16, win_scan: 0x10, win_ext: false }, // Q
    KeyEntry { web: "KeyR", hid: 0x15, evdev: 19, win_scan: 0x13, win_ext: false }, // R
    KeyEntry { web: "KeyS", hid: 0x16, evdev: 31, win_scan: 0x1F, win_ext: false }, // S
    KeyEntry { web: "KeyT", hid: 0x17, evdev: 20, win_scan: 0x14, win_ext: false }, // T
    KeyEntry { web: "KeyU", hid: 0x18, evdev: 22, win_scan: 0x16, win_ext: false }, // U
    KeyEntry { web: "KeyV", hid: 0x19, evdev: 47, win_scan: 0x2F, win_ext: false }, // V
    KeyEntry { web: "KeyW", hid: 0x1A, evdev: 17, win_scan: 0x11, win_ext: false }, // W
    KeyEntry { web: "KeyX", hid: 0x1B, evdev: 45, win_scan: 0x2D, win_ext: false }, // X
    KeyEntry { web: "KeyY", hid: 0x1C, evdev: 21, win_scan: 0x15, win_ext: false }, // Y
    KeyEntry { web: "KeyZ", hid: 0x1D, evdev: 44, win_scan: 0x2C, win_ext: false }, // Z
    // Number row 1-9, 0 (USB HID 0x1E..=0x27)
    KeyEntry { web: "Digit1", hid: 0x1E, evdev: 2, win_scan: 0x02, win_ext: false },  // 1
    KeyEntry { web: "Digit2", hid: 0x1F, evdev: 3, win_scan: 0x03, win_ext: false },  // 2
    KeyEntry { web: "Digit3", hid: 0x20, evdev: 4, win_scan: 0x04, win_ext: false },  // 3
    KeyEntry { web: "Digit4", hid: 0x21, evdev: 5, win_scan: 0x05, win_ext: false },  // 4
    KeyEntry { web: "Digit5", hid: 0x22, evdev: 6, win_scan: 0x06, win_ext: false },  // 5
    KeyEntry { web: "Digit6", hid: 0x23, evdev: 7, win_scan: 0x07, win_ext: false },  // 6
    KeyEntry { web: "Digit7", hid: 0x24, evdev: 8, win_scan: 0x08, win_ext: false },  // 7
    KeyEntry { web: "Digit8", hid: 0x25, evdev: 9, win_scan: 0x09, win_ext: false },  // 8
    KeyEntry { web: "Digit9", hid: 0x26, evdev: 10, win_scan: 0x0A, win_ext: false }, // 9
    KeyEntry { web: "Digit0", hid: 0x27, evdev: 11, win_scan: 0x0B, win_ext: false }, // 0
    // Control & punctuation (USB HID 0x28..=0x39)
    KeyEntry { web: "Enter", hid: 0x28, evdev: 28, win_scan: 0x1C, win_ext: false }, // Return
    KeyEntry { web: "Escape", hid: HID_KEY_ESCAPE, evdev: 1, win_scan: 0x01, win_ext: false },  // Escape
    KeyEntry { web: "Backspace", hid: 0x2A, evdev: 14, win_scan: 0x0E, win_ext: false }, // Backspace
    KeyEntry { web: "Tab", hid: HID_KEY_TAB, evdev: 15, win_scan: 0x0F, win_ext: false }, // Tab
    KeyEntry { web: "Space", hid: 0x2C, evdev: 57, win_scan: 0x39, win_ext: false }, // Space
    KeyEntry { web: "Minus", hid: 0x2D, evdev: 12, win_scan: 0x0C, win_ext: false }, // Minus
    KeyEntry { web: "Equal", hid: 0x2E, evdev: 13, win_scan: 0x0D, win_ext: false }, // Equals
    KeyEntry { web: "BracketLeft", hid: 0x2F, evdev: 26, win_scan: 0x1A, win_ext: false }, // LeftBracket
    KeyEntry { web: "BracketRight", hid: 0x30, evdev: 27, win_scan: 0x1B, win_ext: false }, // RightBracket
    KeyEntry { web: "Backslash", hid: 0x31, evdev: 43, win_scan: 0x2B, win_ext: false }, // Backslash
    KeyEntry { web: "IntlHash", hid: 0x32, evdev: 43, win_scan: 0x2B, win_ext: false }, // NonUsHash (ISO)
    KeyEntry { web: "Semicolon", hid: 0x33, evdev: 39, win_scan: 0x27, win_ext: false }, // Semicolon
    KeyEntry { web: "Quote", hid: 0x34, evdev: 40, win_scan: 0x28, win_ext: false }, // Apostrophe
    KeyEntry { web: "Backquote", hid: 0x35, evdev: 41, win_scan: 0x29, win_ext: false }, // Grave
    KeyEntry { web: "Comma", hid: 0x36, evdev: 51, win_scan: 0x33, win_ext: false }, // Comma
    KeyEntry { web: "Period", hid: 0x37, evdev: 52, win_scan: 0x34, win_ext: false }, // Period
    KeyEntry { web: "Slash", hid: 0x38, evdev: 53, win_scan: 0x35, win_ext: false }, // Slash
    KeyEntry { web: "CapsLock", hid: 0x39, evdev: 58, win_scan: 0x3A, win_ext: false }, // CapsLock
    // Function keys F1-F12 (USB HID 0x3A..=0x45)
    KeyEntry { web: "F1", hid: 0x3A, evdev: 59, win_scan: 0x3B, win_ext: false }, // F1
    KeyEntry { web: "F2", hid: 0x3B, evdev: 60, win_scan: 0x3C, win_ext: false }, // F2
    KeyEntry { web: "F3", hid: 0x3C, evdev: 61, win_scan: 0x3D, win_ext: false }, // F3
    KeyEntry { web: "F4", hid: 0x3D, evdev: 62, win_scan: 0x3E, win_ext: false }, // F4
    KeyEntry { web: "F5", hid: 0x3E, evdev: 63, win_scan: 0x3F, win_ext: false }, // F5
    KeyEntry { web: "F6", hid: 0x3F, evdev: 64, win_scan: 0x40, win_ext: false }, // F6
    KeyEntry { web: "F7", hid: 0x40, evdev: 65, win_scan: 0x41, win_ext: false }, // F7
    KeyEntry { web: "F8", hid: 0x41, evdev: 66, win_scan: 0x42, win_ext: false }, // F8
    KeyEntry { web: "F9", hid: 0x42, evdev: 67, win_scan: 0x43, win_ext: false }, // F9
    KeyEntry { web: "F10", hid: 0x43, evdev: 68, win_scan: 0x44, win_ext: false }, // F10
    KeyEntry { web: "F11", hid: 0x44, evdev: 87, win_scan: 0x57, win_ext: false }, // F11
    KeyEntry { web: "F12", hid: 0x45, evdev: 88, win_scan: 0x58, win_ext: false }, // F12
    // System & navigation cluster (USB HID 0x46..=0x52)
    KeyEntry { web: "PrintScreen", hid: 0x46, evdev: 99, win_scan: 0x37, win_ext: true },  // PrintScreen
    KeyEntry { web: "ScrollLock", hid: 0x47, evdev: 70, win_scan: 0x46, win_ext: false }, // ScrollLock
    KeyEntry { web: "Pause", hid: 0x48, evdev: 119, win_scan: 0x45, win_ext: true }, // Pause
    KeyEntry { web: "Insert", hid: 0x49, evdev: 110, win_scan: 0x52, win_ext: true }, // Insert
    KeyEntry { web: "Home", hid: 0x4A, evdev: 102, win_scan: 0x47, win_ext: true }, // Home
    KeyEntry { web: "PageUp", hid: 0x4B, evdev: 104, win_scan: 0x49, win_ext: true }, // PageUp
    KeyEntry { web: "Delete", hid: 0x4C, evdev: 111, win_scan: 0x53, win_ext: true }, // Delete
    KeyEntry { web: "End", hid: 0x4D, evdev: 107, win_scan: 0x4F, win_ext: true }, // End
    KeyEntry { web: "PageDown", hid: 0x4E, evdev: 109, win_scan: 0x51, win_ext: true }, // PageDown
    KeyEntry { web: "ArrowRight", hid: 0x4F, evdev: 106, win_scan: 0x4D, win_ext: true }, // Right
    KeyEntry { web: "ArrowLeft", hid: 0x50, evdev: 105, win_scan: 0x4B, win_ext: true }, // Left
    KeyEntry { web: "ArrowDown", hid: 0x51, evdev: 108, win_scan: 0x50, win_ext: true }, // Down
    KeyEntry { web: "ArrowUp", hid: 0x52, evdev: 103, win_scan: 0x48, win_ext: true }, // Up
    // Keypad (USB HID 0x53..=0x63)
    KeyEntry { web: "NumLock", hid: 0x53, evdev: 69, win_scan: 0x45, win_ext: false }, // NumLock
    KeyEntry { web: "NumpadDivide", hid: 0x54, evdev: 98, win_scan: 0x35, win_ext: true },  // KpDivide
    KeyEntry { web: "NumpadMultiply", hid: 0x55, evdev: 55, win_scan: 0x37, win_ext: false }, // KpMultiply
    KeyEntry { web: "NumpadSubtract", hid: 0x56, evdev: 74, win_scan: 0x4A, win_ext: false }, // KpMinus
    KeyEntry { web: "NumpadAdd", hid: 0x57, evdev: 78, win_scan: 0x4E, win_ext: false }, // KpPlus
    KeyEntry { web: "NumpadEnter", hid: 0x58, evdev: 96, win_scan: 0x1C, win_ext: true },  // KpEnter
    KeyEntry { web: "Numpad1", hid: 0x59, evdev: 79, win_scan: 0x4F, win_ext: false }, // Kp1
    KeyEntry { web: "Numpad2", hid: 0x5A, evdev: 80, win_scan: 0x50, win_ext: false }, // Kp2
    KeyEntry { web: "Numpad3", hid: 0x5B, evdev: 81, win_scan: 0x51, win_ext: false }, // Kp3
    KeyEntry { web: "Numpad4", hid: 0x5C, evdev: 75, win_scan: 0x4B, win_ext: false }, // Kp4
    KeyEntry { web: "Numpad5", hid: 0x5D, evdev: 76, win_scan: 0x4C, win_ext: false }, // Kp5
    KeyEntry { web: "Numpad6", hid: 0x5E, evdev: 77, win_scan: 0x4D, win_ext: false }, // Kp6
    KeyEntry { web: "Numpad7", hid: 0x5F, evdev: 71, win_scan: 0x47, win_ext: false }, // Kp7
    KeyEntry { web: "Numpad8", hid: 0x60, evdev: 72, win_scan: 0x48, win_ext: false }, // Kp8
    KeyEntry { web: "Numpad9", hid: 0x61, evdev: 73, win_scan: 0x49, win_ext: false }, // Kp9
    KeyEntry { web: "Numpad0", hid: 0x62, evdev: 82, win_scan: 0x52, win_ext: false }, // Kp0
    KeyEntry { web: "NumpadDecimal", hid: 0x63, evdev: 83, win_scan: 0x53, win_ext: false }, // KpPeriod
    // ISO / Application (USB HID 0x64..=0x65)
    KeyEntry { web: "IntlBackslash", hid: 0x64, evdev: 86, win_scan: 0x56, win_ext: false },  // NonUsBackslash
    KeyEntry { web: "ContextMenu", hid: 0x65, evdev: 127, win_scan: 0x5D, win_ext: true },  // Application (Menu)
    // Modifiers (USB HID 0xE0..=0xE7)
    KeyEntry { web: "ControlLeft", hid: HID_KEY_LEFT_CTRL, evdev: 29, win_scan: 0x1D, win_ext: false },  // LCtrl
    KeyEntry { web: "ShiftLeft", hid: HID_KEY_LEFT_SHIFT, evdev: 42, win_scan: 0x2A, win_ext: false }, // LShift
    KeyEntry { web: "AltLeft", hid: HID_KEY_LEFT_ALT, evdev: 56, win_scan: 0x38, win_ext: false },    // LAlt
    KeyEntry { web: "MetaLeft", hid: HID_KEY_LEFT_GUI, evdev: 125, win_scan: 0x5B, win_ext: true },    // LGui
    KeyEntry { web: "ControlRight", hid: HID_KEY_RIGHT_CTRL, evdev: 97, win_scan: 0x1D, win_ext: true },   // RCtrl
    KeyEntry { web: "ShiftRight", hid: HID_KEY_RIGHT_SHIFT, evdev: 54, win_scan: 0x36, win_ext: false }, // RShift
    KeyEntry { web: "AltRight", hid: HID_KEY_RIGHT_ALT, evdev: 100, win_scan: 0x38, win_ext: true },   // RAlt
    KeyEntry { web: "MetaRight", hid: HID_KEY_RIGHT_GUI, evdev: 126, win_scan: 0x5C, win_ext: true },   // RGui
];

const EVDEV_LUT: [u16; 256] = {
    let mut lut = [0u16; 256];
    let mut i = KEY_TABLE.len();
    while i > 0 {
        i -= 1;
        let e = KEY_TABLE[i];
        if (e.hid as usize) < 256 {
            lut[e.hid as usize] = e.evdev as u16;
        }
    }
    lut
};

const WIN_SCAN_LUT: [(u16, bool); 256] = {
    let mut lut = [(0u16, false); 256];
    let mut i = KEY_TABLE.len();
    while i > 0 {
        i -= 1;
        let e = KEY_TABLE[i];
        if (e.hid as usize) < 256 {
            lut[e.hid as usize] = (e.win_scan, e.win_ext);
        }
    }
    lut
};

const REV_WIN_EXT0_LUT: [u16; 256] = {
    let mut lut = [0u16; 256];
    let mut i = KEY_TABLE.len();
    while i > 0 {
        i -= 1;
        let e = KEY_TABLE[i];
        if !e.win_ext && (e.win_scan as usize) < 256 {
            lut[e.win_scan as usize] = e.hid as u16;
        }
    }
    lut
};

const REV_WIN_EXT1_LUT: [u16; 256] = {
    let mut lut = [0u16; 256];
    let mut i = KEY_TABLE.len();
    while i > 0 {
        i -= 1;
        let e = KEY_TABLE[i];
        if e.win_ext && (e.win_scan as usize) < 256 {
            lut[e.win_scan as usize] = e.hid as u16;
        }
    }
    lut
};

/// Converts a USB HID Usage Page `0x07` keycode to a Linux evdev keycode (`KEY_*`).
#[inline]
pub fn hid_to_evdev(hid: u32) -> Option<u32> {
    let idx = usize::try_from(hid).ok()?;
    let val = *EVDEV_LUT.get(idx)?;
    (val != 0).then_some(u32::from(val))
}

/// Converts a USB HID Usage Page `0x07` keycode to a Windows Set 1 hardware scancode.
#[inline]
pub fn hid_to_win_scancode(hid: u32) -> Option<WinScanCode> {
    let idx = usize::try_from(hid).ok()?;
    let &(code, extended) = WIN_SCAN_LUT.get(idx)?;
    (code != 0).then_some(WinScanCode { code, extended })
}

/// Returns `true` for USB HID Left/Right GUI keys (Windows / Super).
#[inline]
pub fn is_gui_key(hid: u32) -> bool {
    matches!(hid, HID_KEY_LEFT_GUI | HID_KEY_RIGHT_GUI)
}

/// Converts a Windows Set 1 hardware scancode (`wScan` + `LLKHF_EXTENDED`) to a USB HID keycode.
#[inline]
pub fn win_scancode_to_hid(scan_code: u16, extended: bool) -> Option<u32> {
    let idx = usize::from(scan_code);
    let table = if extended {
        &REV_WIN_EXT1_LUT
    } else {
        &REV_WIN_EXT0_LUT
    };
    let hid = *table.get(idx)?;
    (hid != 0).then_some(u32::from(hid))
}

/// Converts a Windows `KBDLLHOOKSTRUCT` (`vkCode`, `scanCode`, `LLKHF_EXTENDED`) to a USB HID keycode.
///
/// Explicit virtual-key fast paths handle system and modifier keys reliably even when a keyboard
/// driver or layout reports non-standard Set 1 scancodes, then fall back to Set 1 scancode lookup.
pub fn win_kbdll_to_hid(vk_code: u32, scan_code: u16, extended: bool) -> Option<u32> {
    let hid = match vk_code {
        0x5B => HID_KEY_LEFT_GUI,    // VK_LWIN
        0x5C => HID_KEY_RIGHT_GUI,   // VK_RWIN
        0xA2 => HID_KEY_LEFT_CTRL,   // VK_LCONTROL
        0xA3 => HID_KEY_RIGHT_CTRL,  // VK_RCONTROL
        0xA0 => HID_KEY_LEFT_SHIFT,  // VK_LSHIFT
        0xA1 => HID_KEY_RIGHT_SHIFT, // VK_RSHIFT
        0xA4 => HID_KEY_LEFT_ALT,    // VK_LMENU
        0xA5 => HID_KEY_RIGHT_ALT,   // VK_RMENU
        0x09 => HID_KEY_TAB,         // VK_TAB
        0x1B => HID_KEY_ESCAPE,      // VK_ESCAPE
        0x5D => 0x65,                // VK_APPS (Menu)
        0x2C => 0x46,                // VK_SNAPSHOT (PrintScreen)
        0x13 => 0x48,                // VK_PAUSE
        _ => return win_scancode_to_hid(scan_code & 0x7F, extended),
    };
    Some(hid)
}

/// Converts a `MouseButton` to its Linux evdev button code (`BTN_LEFT..BTN_EXTRA`).
pub fn mouse_button_to_evdev(btn: MouseButton) -> i32 {
    match btn {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::X1 => 0x113,
        MouseButton::X2 => 0x114,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn all_standard_keys_map_uniquely_to_evdev_and_windows() {
        let mut hids = HashSet::new();
        let mut evdevs = HashSet::new();
        let mut win_scans = HashSet::new();

        for entry in KEY_TABLE {
            assert!(hids.insert(entry.hid), "duplicate hid 0x{:02X}", entry.hid);
            if entry.hid == 0x32 {
                // NonUsHash shares physical ANSI Backslash slot on US keyboards.
                continue;
            }
            assert!(
                evdevs.insert(entry.evdev),
                "duplicate evdev {} for hid 0x{:02X}",
                entry.evdev,
                entry.hid
            );
            let win = WinScanCode {
                code: entry.win_scan,
                extended: entry.win_ext,
            };
            assert!(
                win_scans.insert(win),
                "duplicate win scancode {:?} for hid 0x{:02X}",
                win,
                entry.hid
            );
        }

        assert_eq!(hid_to_evdev(0x04), Some(30)); // A
        assert_eq!(hid_to_evdev(0x28), Some(28)); // Enter
        assert_eq!(hid_to_evdev(0x29), Some(1)); // Escape
        assert_eq!(hid_to_evdev(HID_KEY_LEFT_CTRL), Some(29));
        assert_eq!(hid_to_evdev(HID_KEY_LEFT_SHIFT), Some(42));
        assert_eq!(hid_to_evdev(HID_KEY_RIGHT_CTRL), Some(97));
        assert_eq!(mouse_button_to_evdev(MouseButton::Left), 0x110);
        assert_eq!(mouse_button_to_evdev(MouseButton::X2), 0x114);
    }

    #[test]
    fn windows_extended_key_flags_accurate() {
        assert_eq!(
            hid_to_win_scancode(HID_KEY_LEFT_CTRL),
            Some(WinScanCode {
                code: 0x1D,
                extended: false
            })
        );
        assert_eq!(
            hid_to_win_scancode(HID_KEY_RIGHT_CTRL),
            Some(WinScanCode {
                code: 0x1D,
                extended: true
            })
        );
        assert_eq!(
            hid_to_win_scancode(0x4A), // Home
            Some(WinScanCode {
                code: 0x47,
                extended: true
            })
        );
        assert_eq!(
            hid_to_win_scancode(0x5F), // Kp7
            Some(WinScanCode {
                code: 0x47,
                extended: false
            })
        );
        assert_eq!(
            hid_to_win_scancode(0x28), // Return
            Some(WinScanCode {
                code: 0x1C,
                extended: false
            })
        );
        assert_eq!(
            hid_to_win_scancode(0x58), // KpEnter
            Some(WinScanCode {
                code: 0x1C,
                extended: true
            })
        );
        assert_eq!(
            hid_to_win_scancode(0xE3), // LGui
            Some(WinScanCode {
                code: 0x5B,
                extended: true
            })
        );
    }

    #[test]
    fn gui_key_classification_and_evdev_mapping() {
        assert!(is_gui_key(HID_KEY_LEFT_GUI));
        assert!(is_gui_key(HID_KEY_RIGHT_GUI));
        assert!(!is_gui_key(HID_KEY_LEFT_CTRL));
        assert!(!is_gui_key(HID_KEY_RIGHT_CTRL));
        assert!(!is_gui_key(HID_KEY_L));
        assert_eq!(hid_to_evdev(HID_KEY_LEFT_GUI), Some(125));
        assert_eq!(hid_to_evdev(HID_KEY_RIGHT_GUI), Some(126));
    }

    #[test]
    fn win_scancode_reverse_lookup_roundtrips_key_table() {
        for entry in KEY_TABLE {
            if entry.hid == 0x32 {
                // NonUsHash shares Set 1 scancode 0x2B with ANSI Backslash (0x31).
                continue;
            }
            assert_eq!(
                win_scancode_to_hid(entry.win_scan, entry.win_ext),
                Some(entry.hid),
                "reverse lookup mismatch for hid 0x{:02X} scan=0x{:02X} ext={}",
                entry.hid,
                entry.win_scan,
                entry.win_ext
            );
        }
    }

    #[test]
    fn win_kbdll_to_hid_handles_system_modifiers_and_extended_keys() {
        // Explicit VK fast paths (even with unusual/zero scancodes)
        assert_eq!(win_kbdll_to_hid(0x5B, 0x5B, true), Some(HID_KEY_LEFT_GUI));
        assert_eq!(win_kbdll_to_hid(0x5C, 0x5C, true), Some(HID_KEY_RIGHT_GUI));
        assert_eq!(win_kbdll_to_hid(0x5B, 0, false), Some(HID_KEY_LEFT_GUI));
        assert_eq!(win_kbdll_to_hid(0xA2, 0x1D, false), Some(HID_KEY_LEFT_CTRL));
        assert_eq!(win_kbdll_to_hid(0xA3, 0x1D, true), Some(HID_KEY_RIGHT_CTRL));
        assert_eq!(win_kbdll_to_hid(0xA0, 0x2A, false), Some(HID_KEY_LEFT_SHIFT));
        assert_eq!(win_kbdll_to_hid(0xA1, 0x36, false), Some(HID_KEY_RIGHT_SHIFT));
        assert_eq!(win_kbdll_to_hid(0xA4, 0x38, false), Some(HID_KEY_LEFT_ALT));
        assert_eq!(win_kbdll_to_hid(0xA5, 0x38, true), Some(HID_KEY_RIGHT_ALT));
        assert_eq!(win_kbdll_to_hid(0x09, 0x0F, false), Some(HID_KEY_TAB));
        assert_eq!(win_kbdll_to_hid(0x1B, 0x01, false), Some(HID_KEY_ESCAPE));

        // Scancode fallback for letters, digits, and extended arrows
        assert_eq!(win_kbdll_to_hid(b'A' as u32, 0x1E, false), Some(0x04));
        assert_eq!(win_kbdll_to_hid(b'D' as u32, 0x20, false), Some(0x07));
        assert_eq!(win_kbdll_to_hid(b'L' as u32, 0x26, false), Some(HID_KEY_L));
        assert_eq!(win_kbdll_to_hid(b'1' as u32, 0x02, false), Some(0x1E));
        assert_eq!(win_kbdll_to_hid(0x25, 0x4B, true), Some(0x50)); // Left
        assert_eq!(win_kbdll_to_hid(0x27, 0x4D, true), Some(0x4F)); // Right
        assert_eq!(win_kbdll_to_hid(0x26, 0x48, true), Some(0x52)); // Up
        assert_eq!(win_kbdll_to_hid(0x28, 0x50, true), Some(0x51)); // Down
    }

    #[test]
    fn lut_matches_linear_scan_exhaustively() {
        for hid in 0..=512u32 {
            let linear_evdev = KEY_TABLE.iter().find(|e| e.hid == hid).map(|e| e.evdev);
            assert_eq!(hid_to_evdev(hid), linear_evdev, "evdev mismatch hid={hid}");
            let linear_win = KEY_TABLE.iter().find(|e| e.hid == hid).map(|e| WinScanCode {
                code: e.win_scan,
                extended: e.win_ext,
            });
            assert_eq!(hid_to_win_scancode(hid), linear_win, "win mismatch hid={hid}");
        }
        for ext in [false, true] {
            for scan in 0..=300u16 {
                let linear_rev = KEY_TABLE
                    .iter()
                    .find(|e| e.win_scan == scan && e.win_ext == ext)
                    .map(|e| e.hid);
                assert_eq!(
                    win_scancode_to_hid(scan, ext),
                    linear_rev,
                    "rev mismatch scan={scan} ext={ext}"
                );
            }
        }
    }
}
