//! Windows integrity levels and input-block classification.

use localdesk_core::InputBlockStatus;

/// Windows Mandatory Integrity Control (MIC) integrity level RID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WindowsIntegrityLevel(pub u32);

impl WindowsIntegrityLevel {
    pub const UNTRUSTED: Self = Self(0x0000);
    pub const LOW: Self = Self(0x1000);
    pub const MEDIUM: Self = Self(0x2000);
    pub const MEDIUM_PLUS: Self = Self(0x2100);
    pub const HIGH: Self = Self(0x3000);
    pub const SYSTEM: Self = Self(0x4000);
    pub const PROTECTED: Self = Self(0x5000);

    pub fn is_elevated_or_higher(self) -> bool {
        self.0 >= Self::HIGH.0
    }

    pub fn short_label(self) -> &'static str {
        if self.0 >= Self::PROTECTED.0 {
            "Protected"
        } else if self.0 >= Self::SYSTEM.0 {
            "System"
        } else if self.0 >= Self::HIGH.0 {
            "High"
        } else if self.0 >= Self::MEDIUM_PLUS.0 {
            "Medium+"
        } else if self.0 >= Self::MEDIUM.0 {
            "Medium"
        } else if self.0 >= Self::LOW.0 {
            "Low"
        } else {
            "Untrusted"
        }
    }
}

impl std::fmt::Display for WindowsIntegrityLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (0x{:04X})", self.short_label(), self.0)
    }
}

/// Privilege inspection result for a target window's owning process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetProcessPrivilege {
    Known(WindowsIntegrityLevel),
    AccessDenied,
    Unavailable,
}

/// Active Windows input desktop probe result (`Default` vs Secure Desktop).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputDesktopProbe {
    DefaultDesktop,
    NonDefaultDesktop(String),
    AccessDenied,
    Failed(u32),
}

/// Observed process name and privilege level for a window (foreground or under cursor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPrivilegeObservation {
    pub process_name: Option<String>,
    pub privilege: TargetProcessPrivilege,
}

/// Windows Host privilege and input desktop readiness summary for `localdesk doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsDoctorReport {
    pub integrity_level: Option<WindowsIntegrityLevel>,
    pub input_desktop: InputDesktopProbe,
}

/// Sanitizes an arbitrary label to printable ASCII (`0x20..=0x7E`) for OSD/log safety.
pub fn sanitize_ascii_label(raw: &str, max_len: usize) -> String {
    if max_len == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut last_was_q = false;
    for ch in raw.trim().chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii() && !ch.is_ascii_control() {
            out.push(ch);
            last_was_q = false;
        } else if !last_was_q {
            out.push('?');
            last_was_q = true;
        }
    }
    out.trim().to_string()
}

/// Pure classifier determining whether Windows UIPI or a Secure Desktop is blocking `SendInput`.
pub fn evaluate_windows_input_block(
    self_il: Option<WindowsIntegrityLevel>,
    desktop: &InputDesktopProbe,
    foreground: Option<&WindowPrivilegeObservation>,
    under_cursor: Option<&WindowPrivilegeObservation>,
    recent_send_input_zero_err: Option<u32>,
) -> InputBlockStatus {
    match desktop {
        InputDesktopProbe::AccessDenied => {
            return InputBlockStatus {
                blocked: true,
                reason: "Secure Desktop (UAC/Winlogon) blocks input".to_string(),
            };
        }
        InputDesktopProbe::NonDefaultDesktop(name) => {
            let clean = sanitize_ascii_label(name, 20);
            let reason = if clean.is_empty() {
                "Secure Desktop (UAC/Winlogon) blocks input".to_string()
            } else {
                format!("Secure Desktop ({clean}) blocks input")
            };
            return InputBlockStatus {
                blocked: true,
                reason,
            };
        }
        InputDesktopProbe::DefaultDesktop | InputDesktopProbe::Failed(_) => {}
    }

    if let Some(host_il) = self_il {
        for obs in [foreground, under_cursor].into_iter().flatten() {
            let proc_label = obs
                .process_name
                .as_deref()
                .map(|s| sanitize_ascii_label(s, 20))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "elevated app".to_string());
            match obs.privilege {
                TargetProcessPrivilege::Known(target_il) if target_il.0 > host_il.0 => {
                    return InputBlockStatus {
                        blocked: true,
                        reason: format!(
                            "UIPI: {proc_label} ({} IL) > Host ({} IL)",
                            target_il.short_label(),
                            host_il.short_label()
                        ),
                    };
                }
                TargetProcessPrivilege::AccessDenied
                    if host_il.0 < WindowsIntegrityLevel::SYSTEM.0 =>
                {
                    return InputBlockStatus {
                        blocked: true,
                        reason: format!(
                            "UIPI: {proc_label} (higher IL) > Host ({} IL)",
                            host_il.short_label()
                        ),
                    };
                }
                TargetProcessPrivilege::Known(_)
                | TargetProcessPrivilege::AccessDenied
                | TargetProcessPrivilege::Unavailable => {}
            }
        }
    }

    if let Some(err) = recent_send_input_zero_err {
        return InputBlockStatus {
            blocked: true,
            reason: format!("SendInput blocked by Windows (err={err})"),
        };
    }

    InputBlockStatus::default()
}
