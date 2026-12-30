//! Pure bindings shared by the SDL event loop and Desktop settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerShortcutAction {
    ToggleFullscreen,
    ToggleOneToOne,
    ToggleOsd,
    SwitchMonitor,
    RequestKeyframe,
    ToggleKeyboardGrab,
    ExitDisconnected,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutKey {
    Letter(char),
    Digit(u8),
    RightCtrl,
    Escape,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModifierMask {
    pub ctrl: bool,
    pub shift: bool,
}
impl ModifierMask {
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
    };
    pub const CTRL_SHIFT: Self = Self {
        ctrl: true,
        shift: true,
    };
    fn contains(self, required: Self) -> bool {
        (!required.ctrl || self.ctrl) && (!required.shift || self.shift)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShortcutBinding {
    pub key: ShortcutKey,
    pub modifiers: ModifierMask,
}
#[derive(Clone, Copy, Debug)]
pub struct ShortcutSpec {
    pub action: ViewerShortcutAction,
    pub name: &'static str,
    pub input: Option<ShortcutBinding>,
    pub view: Option<ShortcutBinding>,
    pub when: &'static str,
}
use ViewerShortcutAction::*;
const fn normal(
    action: ViewerShortcutAction,
    name: &'static str,
    key: ShortcutKey,
) -> ShortcutSpec {
    ShortcutSpec {
        action,
        name,
        input: Some(ShortcutBinding {
            key,
            modifiers: ModifierMask::CTRL_SHIFT,
        }),
        view: Some(ShortcutBinding {
            key,
            modifiers: ModifierMask::NONE,
        }),
        when: if matches!(action, ToggleOsd) {
            "断线时也可用"
        } else {
            "连接中"
        },
    }
}
pub const DEFAULT_VIEWER_SHORTCUTS: &[ShortcutSpec] = &[
    normal(ToggleFullscreen, "全屏", ShortcutKey::Letter('F')),
    normal(ToggleOneToOne, "原始大小", ShortcutKey::Digit(1)),
    normal(ToggleOsd, "性能信息", ShortcutKey::Letter('I')),
    normal(SwitchMonitor, "切换显示器", ShortcutKey::Letter('M')),
    normal(RequestKeyframe, "请求关键帧", ShortcutKey::Letter('K')),
    ShortcutSpec {
        action: ToggleKeyboardGrab,
        name: "切换键盘抓取",
        input: Some(ShortcutBinding {
            key: ShortcutKey::RightCtrl,
            modifiers: ModifierMask::NONE,
        }),
        view: None,
        when: "输入已连接，400 ms 内双击",
    },
    ShortcutSpec {
        action: ExitDisconnected,
        name: "退出查看器",
        input: None,
        view: Some(ShortcutBinding {
            key: ShortcutKey::Escape,
            modifiers: ModifierMask::NONE,
        }),
        when: "仅查看或已断线",
    },
];
impl std::fmt::Display for ShortcutBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.modifiers.ctrl {
            f.write_str("Ctrl + ")?;
        }
        if self.modifiers.shift {
            f.write_str("Shift + ")?;
        }
        match self.key {
            ShortcutKey::Digit(n) => write!(f, "{n}"),
            ShortcutKey::Letter(c) => write!(f, "{c}"),
            ShortcutKey::RightCtrl => f.write_str("右 Ctrl"),
            ShortcutKey::Escape => f.write_str("Esc"),
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum ShortcutConflict {
    Duplicate(ShortcutKey),
    BareInput(ShortcutKey),
}
pub fn validate_shortcuts(specs: &[ShortcutSpec]) -> Result<(), ShortcutConflict> {
    for (i, s) in specs.iter().enumerate() {
        for (input, binding) in [(true, s.input), (false, s.view)] {
            let Some(b) = binding else { continue };
            if input
                && b.modifiers == ModifierMask::NONE
                && matches!(b.key, ShortcutKey::Letter(_) | ShortcutKey::Digit(_))
            {
                return Err(ShortcutConflict::BareInput(b.key));
            }
            // Extra modifiers are tolerated, so two bindings of one key overlap.
            if specs[..i].iter().any(|other| {
                (if input { other.input } else { other.view }).is_some_and(|v| v.key == b.key)
            }) {
                return Err(ShortcutConflict::Duplicate(b.key));
            }
        }
    }
    Ok(())
}
/// A right-Ctrl match is one tap. The UI owns the double-tap clock.
pub fn match_viewer_shortcut(
    key: ShortcutKey,
    modifiers: ModifierMask,
    enable_input: bool,
    grabbed: bool,
    connected: bool,
    repeat: bool,
) -> Option<ViewerShortcutAction> {
    DEFAULT_VIEWER_SHORTCUTS.iter().find_map(|s| {
        let binding = match s.action {
            ExitDisconnected if !(enable_input && connected) => s.view,
            ExitDisconnected => None,
            ToggleKeyboardGrab if connected && !repeat => s.input.filter(|_| enable_input),
            ToggleKeyboardGrab => None,
            _ if repeat || (!connected && s.action != ToggleOsd) || (enable_input && grabbed) => {
                None
            }
            _ if enable_input => s.input,
            _ => s.view,
        }?;
        (binding.key == key && modifiers.contains(binding.modifiers)).then_some(s.action)
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_rejects_conflicts() {
        let table = DEFAULT_VIEWER_SHORTCUTS;
        assert_eq!(validate_shortcuts(table), Ok(()));
        for input in [true, false] {
            let mut copy = table[0];
            if input {
                copy.view = None
            } else {
                copy.input = None
            }
            assert!(matches!(
                validate_shortcuts(&[table[0], copy]),
                Err(ShortcutConflict::Duplicate(_))
            ));
        }
        for mut spec in [table[0], table[1]] {
            spec.input = spec.view;
            assert!(matches!(
                validate_shortcuts(&[spec]),
                Err(ShortcutConflict::BareInput(_))
            ));
        }
    }
    #[test]
    fn match_modes() {
        for spec in DEFAULT_VIEWER_SHORTCUTS {
            for input in [true, false] {
                let Some(b) = (if input { spec.input } else { spec.view }) else {
                    continue;
                };
                let run = |grab, connected, repeat| {
                    match_viewer_shortcut(b.key, b.modifiers, input, grab, connected, repeat)
                };
                assert_eq!(run(false, true, false), Some(spec.action));
                if spec.action != ExitDisconnected {
                    assert_eq!(run(false, true, true), None);
                }
                if input && spec.action != ToggleKeyboardGrab {
                    assert_eq!(run(true, true, false), None);
                    assert_eq!(
                        match_viewer_shortcut(b.key, ModifierMask::NONE, true, false, true, false),
                        None
                    );
                }
                if spec.action == ToggleOsd {
                    assert_eq!(run(false, false, false), Some(ToggleOsd));
                }
            }
        }
        assert_eq!(
            match_viewer_shortcut(
                ShortcutKey::Escape,
                ModifierMask::NONE,
                true,
                true,
                false,
                false
            ),
            Some(ExitDisconnected)
        );
    }
}

#[cfg(test)]
#[test]
fn pbt_shortcut_modes() {
    crate::pbt::check(|c| {
        let bit = |i| c.at(i) & 1 != 0;
        let (input, grab, connected, repeat) = (bit(0), bit(1), bit(2), bit(3));
        let m = ModifierMask {
            ctrl: bit(4),
            shift: bit(5),
        };
        let action = |key| match_viewer_shortcut(key, m, input, grab, connected, repeat);
        assert_eq!(
            action(ShortcutKey::Letter('I')),
            (!repeat && (!input || !grab && m.ctrl && m.shift)).then_some(ToggleOsd)
        );
        assert_eq!(
            action(ShortcutKey::RightCtrl),
            (input && connected && !repeat).then_some(ToggleKeyboardGrab)
        );
        assert_eq!(
            action(ShortcutKey::Digit(1)),
            (connected && !repeat && (!input || !grab && m.ctrl && m.shift))
                .then_some(ToggleOneToOne)
        );
    });
}
