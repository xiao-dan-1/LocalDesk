//! Platform probes are isolated from classification so either policy can be tested anywhere.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum DoctorSeverity {
    Pass,
    Warn,
    Fail,
    Info,
}

use DoctorSeverity::*;
#[derive(Debug)]
pub struct DoctorCheck {
    pub id: &'static str,
    pub title: String,
    pub severity: DoctorSeverity,
    pub detail: String,
    pub remediation: Option<String>,
}

#[derive(Debug)]
pub struct DoctorReport {
    pub platform: &'static str,
    pub checks: Vec<DoctorCheck>,
    pub blocking_count: usize,
    pub warning_count: usize,
}

impl DoctorReport {
    fn new(platform: &'static str) -> Self {
        Self {
            platform,
            checks: vec![],
            blocking_count: 0,
            warning_count: 0,
        }
    }
    fn add(
        &mut self,
        id: &'static str,
        title: &str,
        severity: DoctorSeverity,
        detail: impl Into<String>,
        fix: &str,
    ) {
        self.blocking_count += usize::from(severity == Fail);
        self.warning_count += usize::from(severity == Warn);
        self.checks
            .push(DoctorCheck {
                id,
                title: title.into(),
                severity,
                detail: detail.into(),
                remediation: (!fix.is_empty() && matches!(severity, Warn | Fail))
                    .then(|| fix.to_owned()),
            });
    }
}

#[derive(Default)]
pub struct LinuxReadiness {
    pub session_type: Option<String>,
    pub wayland_display: Option<String>,
    pub portal: bool,
    pub rd_present: bool,
    pub rd_private: bool,
    pub rd_path: String,
    pub sc_path: Option<String>,
    pub outputs: Option<Result<Vec<String>, String>>,
    pub gdm: bool,
    pub locked: Option<bool>,
    pub enabled: String,
    pub active: String,
    pub autologin: Option<String>,
    pub autolock: String,
    pub config: String,
}

pub fn build_linux_doctor_report(r: LinuxReadiness) -> DoctorReport {
    let mut out = DoctorReport::new("Linux Wayland Unattended");
    let wayland = r.session_type.as_deref() == Some("wayland")
        && r.wayland_display.is_some();
    out.add(
        "session",
        "Graphical session",
        if wayland { Pass } else { Fail },
        format!(
            "XDG_SESSION_TYPE={}, WAYLAND_DISPLAY={}", r.session_type.as_deref()
            .unwrap_or("<unset>"), r.wayland_display.as_deref().unwrap_or("<unset>")
        ),
        "Run inside a GNOME Wayland user session",
    );
    out.add(
        "portal",
        "Desktop portal",
        if r.portal { Pass } else { Fail },
        if r.portal {
            "org.freedesktop.portal.Desktop reachable"
        } else {
            "org.freedesktop.portal.Desktop unreachable"
        },
        "Check the session D-Bus and desktop portal",
    );
    let (severity, detail, fix) = match (r.rd_present, r.rd_private) {
        (false, _) => {
            (Fail, "missing", "Run localdesk host interactively and grant share consent")
        }
        (true, false) => {
            (Warn, "present, expected mode 0600", "Restrict permissions to 0600")
        }
        _ => (Pass, "present and 0600", ""),
    };
    out.add(
        "rd",
        "RemoteDesktop restore_token",
        severity,
        format!("{detail} ({})", r.rd_path),
        fix,
    );
    if let Some(path) = r.sc_path {
        out.add("sc", "ScreenCast restore_token (screen-only fallback)", Pass, path, "");
    }
    let (severity, detail) = match r.outputs {
        Some(Ok(ms)) if !ms.is_empty() => (Pass, ms.join(", ")),
        Some(Ok(_)) => (Fail, "Mutter DisplayConfig reported 0 active monitors".into()),
        Some(Err(e)) => (Warn, format!("failed to query Mutter DisplayConfig ({e})")),
        None => (Warn, "unknown".into()),
    };
    out.add(
        "outputs",
        "Display outputs",
        severity,
        detail,
        "Check Mutter DisplayConfig",
    );
    let lock = match r.locked {
        Some(true) => "locked",
        Some(false) => "unlocked",
        None => "lock state unknown",
    };
    out.add(
        "gdm",
        "GDM remote unlock",
        if r.gdm { Pass } else { Warn },
        if r.gdm {
            format!("org.gnome.DisplayManager reachable ({lock})")
        } else {
            "org.gnome.DisplayManager unavailable".into()
        },
        "Check GDM on the system bus",
    );
    out.add(
        "unit",
        "systemd --user unit",
        if r.enabled == "enabled" && r.active == "active" { Pass } else { Warn },
        format!("localdesk-host.service enabled={}, active={}", r.enabled, r.active),
        "Install via ./scripts/install-linux-user-service.sh --install",
    );
    out.add(
        "autolock",
        "Cold-reboot auto-login + lock",
        if r.autologin.is_some() && r.autolock == "enabled" { Pass } else { Warn },
        format!(
            "GDM AutomaticLogin={}, localdesk-autolock.service={}", r.autologin
            .as_deref().unwrap_or("not configured"), r.autolock
        ),
        &format!("Check AutomaticLogin in {} and install --with-autolock", r.config),
    );
    out
}

pub fn build_windows_doctor_report(
    integrity: Option<(String, bool)>,
    desktop: Result<String, String>,
) -> DoctorReport {
    let mut out = DoctorReport::new("Windows Host");
    let (label, elevated) = integrity
        .unwrap_or_else(|| ("unknown (failed to query process token)".into(), false));
    out.add(
        "integrity",
        "Process integrity level",
        if elevated { Pass } else { Warn },
        label,
        "Windows UIPI may block SendInput to elevated windows. Re-register scripts/install-win11-logon-task.ps1 with -RunLevel Highest or run as administrator",
    );
    let (level, detail) = match desktop {
        Ok(s) => (Pass, s),
        Err(s) => (Warn, s),
    };
    out.add(
        "desktop",
        "Input desktop",
        level,
        detail,
        "Check Secure Desktop, UAC or lock screen",
    );
    out.add(
        "scope",
        "Scope note",
        Info,
        "Interactive High IL covers elevated desktop apps. UAC Secure Desktop (Winlogon) requires a SYSTEM service.",
        "",
    );
    out
}

#[cfg(target_os = "linux")]
pub async fn collect_doctor_report() -> DoctorReport {
    let r = localdesk_capture_linux::inspect_wayland_unattended_readiness().await;
    let path = |p: Option<std::path::PathBuf>| {
        p.map(|p| p.display().to_string()).unwrap_or_else(|| "<unknown>".into())
    };
    let autologin = r
        .gdm_autologin
        .filter(|v| v.enabled)
        .and_then(|v| v.user)
        .filter(|u| r.current_user.as_ref().is_none_or(|v| v == u));
    let state = |v: Option<String>| v.unwrap_or_else(|| "unknown".into());
    build_linux_doctor_report(LinuxReadiness {
        session_type: r.session_type,
        wayland_display: r.wayland_display,
        portal: r.portal_reachable,
        rd_present: r.rd_token.non_empty,
        rd_private: r.rd_token.mode_0600_ok,
        rd_path: path(r.rd_token.path),
        sc_path: r.sc_token.non_empty.then(|| path(r.sc_token.path)),
        outputs: Some(
            r
                .monitors
                .map(|ms| {
                    ms
                        .iter()
                        .map(|m| format!("{} ({}x{})", m.connector, m.width, m.height))
                        .collect()
                }),
        ),
        gdm: r.can_unlock_gdm,
        locked: r.screen_locked,
        enabled: state(r.host_service_enabled),
        active: state(r.host_service_active),
        autologin,
        autolock: state(r.autolock_service_enabled),
        config: path(r.gdm_conf_path.or_else(|| Some("/etc/gdm3/custom.conf".into()))),
    })
}

#[cfg(windows)]
pub async fn collect_doctor_report() -> DoctorReport {
    use localdesk_capture_windows::{InputDesktopProbe::*, sanitize_ascii_label};
    let r = localdesk_capture_windows::inspect_windows_host_readiness();
    build_windows_doctor_report(
        r.integrity_level.map(|il| (il.to_string(), il.is_elevated_or_higher())),
        match r.input_desktop {
            DefaultDesktop => Ok("Default (interactive user desktop active)".into()),
            NonDefaultDesktop(name) => Err(sanitize_ascii_label(&name, 32)),
            AccessDenied => Err("AccessDenied".into()),
            Failed(e) => Err(format!("OpenInputDesktop failed (win32_err={e})")),
        },
    )
}

pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = format!("LocalDesk {} Doctor\n", report.platform);
    for c in &report.checks {
        let tag = match c.severity {
            Pass => "PASS",
            Warn => "WARN",
            Fail => "FAIL",
            Info => "INFO",
        };
        out.push_str(&format!("[{tag}] {}: {}\n", c.title, c.detail));
        if let Some(fix) = &c.remediation {
            out.push_str(&format!("       Fix: {fix}\n"));
        }
    }
    out.push_str(
        &format!(
            "Summary: {} blocking failure(s), {} warning(s)\n", report.blocking_count,
            report.warning_count
        ),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linux_missing_and_insecure_token_are_distinct() {
        let absent = build_linux_doctor_report(LinuxReadiness {
            outputs: Some(Ok(vec![])),
            ..Default::default()
        });
        assert_eq!((absent.blocking_count, absent.warning_count), (4, 3));
        let r = build_linux_doctor_report(LinuxReadiness {
            rd_present: true,
            ..Default::default()
        });
        assert_eq!((r.blocking_count, r.warning_count), (2, 5));
        assert!(format_doctor_report(&r).contains("0600"));
    }
    #[test]
    fn windows_warns_without_blocking() {
        let r = build_windows_doctor_report(None, Err("AccessDenied".into()));
        assert_eq!((r.blocking_count, r.warning_count), (0, 2));
        assert_eq!(
            build_windows_doctor_report(Some(("High".into(), true)), Ok("Default"
            .into())).warning_count, 0
        );
    }
}
