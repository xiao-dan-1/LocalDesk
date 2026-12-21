//! Foreground-aware keyboard grab and modifier state transitions.

/// Win32 virtual-key codes inspected by the keyboard-grab hook state machine.
pub const WIN_VK_TAB: u32 = 0x09;
pub const WIN_VK_ESCAPE: u32 = 0x1B;
pub const WIN_VK_LWIN: u32 = 0x5B;
pub const WIN_VK_RWIN: u32 = 0x5C;
pub const WIN_VK_LCONTROL: u32 = 0xA2;
pub const WIN_VK_RCONTROL: u32 = 0xA3;
pub const WIN_VK_LMENU: u32 = 0xA4;
pub const WIN_VK_RMENU: u32 = 0xA5;

/// USB HID keycodes synthesized by the Windows keyboard-grab hook.
pub const WIN_HID_ESCAPE: u32 = 0x29;
pub const WIN_HID_TAB: u32 = 0x2B;
pub const WIN_HID_LEFT_GUI: u32 = 0xE3;
pub const WIN_HID_RIGHT_GUI: u32 = 0xE7;

/// Windows AltGr synthesizes an LCtrl event with `scanCode == 0x21D` before RAlt.
pub const WIN_ALTGR_FAKE_LCTRL_SCAN: u16 = 0x21D;

/// Normalized event payload fed into [`WinKeyGrabState::handle_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawWinKeyEvent {
    pub vk_code: u32,
    pub scan_code: u16,
    pub alt_down: bool,
    pub pressed: bool,
    pub hid: Option<u32>,
}

/// Decision returned by [`WinKeyGrabState::handle_event`] for a `WH_KEYBOARD_LL` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKeyAction {
    /// Let Windows process the key normally (and let SDL2 see it).
    PassThrough,
    /// Swallow the key from the local OS and forward `(hid, pressed)` to the remote host.
    SwallowAndForward { hid: u32, pressed: bool },
    /// Swallow the key silently (e.g. OS key-repeat while a grabbed system key is held).
    SwallowSilent,
    /// Foreground focus no longer matches the Viewer while grabbed keys were active;
    /// pass the event through and trigger remote `ReleaseAll`.
    PassThroughAndRelease,
}

/// Zero-allocation state machine deciding which keys a foreground-scoped Windows
/// `WH_KEYBOARD_LL` hook intercepts vs passes through while Keyboard Grab is active.
#[derive(Debug, Default)]
pub struct WinKeyGrabState {
    held_gui: u8,
    held_alt: u8,
    held_ctrl: u8,
    swallowed_non_gui: [u32; 32],
    swallowed_len: usize,
}

impl WinKeyGrabState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.held_gui = 0;
        self.held_alt = 0;
        self.held_ctrl = 0;
        self.swallowed_non_gui = [0; 32];
        self.swallowed_len = 0;
    }

    pub fn has_swallowed(&self) -> bool {
        self.held_gui != 0 || self.swallowed_len > 0
    }

    fn contains_swallowed(&self, hid: u32) -> bool {
        self.swallowed_non_gui[..self.swallowed_len].contains(&hid)
    }

    fn insert_swallowed(&mut self, hid: u32) -> bool {
        if self.contains_swallowed(hid) {
            return true;
        }
        if self.swallowed_len >= self.swallowed_non_gui.len() {
            return false;
        }
        self.swallowed_non_gui[self.swallowed_len] = hid;
        self.swallowed_len += 1;
        true
    }

    fn remove_swallowed(&mut self, hid: u32) -> bool {
        let slice = &self.swallowed_non_gui[..self.swallowed_len];
        let Some(idx) = slice.iter().position(|&x| x == hid) else {
            return false;
        };
        let last = self.swallowed_len - 1;
        self.swallowed_non_gui[idx] = self.swallowed_non_gui[last];
        self.swallowed_non_gui[last] = 0;
        self.swallowed_len = last;
        true
    }

    fn swallow_non_gui_press(&mut self, hid: u32) -> HookKeyAction {
        if self.contains_swallowed(hid) {
            return HookKeyAction::SwallowSilent;
        }
        if !self.insert_swallowed(hid) {
            // Table full: refuse to swallow so an untracked press can never stick on key-up.
            return HookKeyAction::PassThrough;
        }
        HookKeyAction::SwallowAndForward { hid, pressed: true }
    }

    fn update_modifier_pass_through(&mut self, vk_code: u32, pressed: bool) {
        match vk_code {
            WIN_VK_LCONTROL => {
                if pressed {
                    self.held_ctrl |= 1;
                } else {
                    self.held_ctrl &= !1;
                }
            }
            WIN_VK_RCONTROL => {
                if pressed {
                    self.held_ctrl |= 2;
                } else {
                    self.held_ctrl &= !2;
                }
            }
            WIN_VK_LMENU => {
                if pressed {
                    self.held_alt |= 1;
                } else {
                    self.held_alt &= !1;
                }
            }
            WIN_VK_RMENU => {
                if pressed {
                    self.held_alt |= 2;
                } else {
                    self.held_alt &= !2;
                }
            }
            _ => {}
        }
    }

    /// Evaluates one keyboard hook event.
    ///
    /// Guarantees:
    /// - When `foreground_matches == false`, never intercepts keys and emits `PassThroughAndRelease`
    ///   if any swallowed keys were active so remote never stays stuck.
    /// - Always passes `WIN_VK_RCONTROL` through so the `2xRCtrl` escape hotkey reaches SDL2.
    /// - Swallows `Win`/`Super` and `Win+<Key>` chords strictly in press/release pairs while focused.
    pub fn handle_event(&mut self, foreground_matches: bool, ev: RawWinKeyEvent) -> HookKeyAction {
        if !foreground_matches {
            let had_swallowed = self.has_swallowed();
            self.reset();
            return if had_swallowed {
                HookKeyAction::PassThroughAndRelease
            } else {
                HookKeyAction::PassThrough
            };
        }

        if ev.vk_code == WIN_VK_LCONTROL && ev.scan_code == WIN_ALTGR_FAKE_LCTRL_SCAN {
            return HookKeyAction::PassThrough;
        }

        if ev.vk_code == WIN_VK_RCONTROL {
            self.update_modifier_pass_through(ev.vk_code, ev.pressed);
            return HookKeyAction::PassThrough;
        }

        if let Some((bit, gui_hid)) = match ev.vk_code {
            WIN_VK_LWIN => Some((1u8, WIN_HID_LEFT_GUI)),
            WIN_VK_RWIN => Some((2u8, WIN_HID_RIGHT_GUI)),
            _ => None,
        } {
            if ev.pressed {
                if (self.held_gui & bit) != 0 {
                    return HookKeyAction::SwallowSilent;
                }
                self.held_gui |= bit;
                return HookKeyAction::SwallowAndForward {
                    hid: gui_hid,
                    pressed: true,
                };
            }
            if (self.held_gui & bit) != 0 {
                self.held_gui &= !bit;
                return HookKeyAction::SwallowAndForward {
                    hid: gui_hid,
                    pressed: false,
                };
            }
            // GUI key was already pressed before Grab became active; let local OS release it.
            return HookKeyAction::PassThrough;
        }

        if self.held_gui != 0 {
            if let Some(hid) = ev.hid {
                if ev.pressed {
                    return self.swallow_non_gui_press(hid);
                }
                if self.remove_swallowed(hid) {
                    return HookKeyAction::SwallowAndForward {
                        hid,
                        pressed: false,
                    };
                }
            }
            self.update_modifier_pass_through(ev.vk_code, ev.pressed);
            return HookKeyAction::PassThrough;
        }

        if !ev.pressed {
            if let Some(hid) = ev.hid {
                if self.remove_swallowed(hid) {
                    return HookKeyAction::SwallowAndForward {
                        hid,
                        pressed: false,
                    };
                }
            }
            self.update_modifier_pass_through(ev.vk_code, false);
            return HookKeyAction::PassThrough;
        }

        let is_alt = self.held_alt != 0 || ev.alt_down;
        let is_ctrl = self.held_ctrl != 0;
        if is_alt && ev.vk_code == WIN_VK_TAB {
            return self.swallow_non_gui_press(WIN_HID_TAB);
        }
        if is_alt && ev.vk_code == WIN_VK_ESCAPE {
            return self.swallow_non_gui_press(WIN_HID_ESCAPE);
        }
        if is_ctrl && ev.vk_code == WIN_VK_ESCAPE {
            return self.swallow_non_gui_press(WIN_HID_ESCAPE);
        }

        self.update_modifier_pass_through(ev.vk_code, true);
        HookKeyAction::PassThrough
    }
}
