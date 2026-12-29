//! Host supervision descriptions only. No services or tasks are started here.
use std::path::{Path, PathBuf};
use anyhow::{Result, ensure};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostBackendKind {
    SystemdUser,
    ScheduledTask,
    ManagedChild,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostServiceState {
    NotInstalled,
    Stopped,
    Running,
    Unknown,
}

pub fn systemd_user_unit_path(config_home: &Path) -> PathBuf {
    config_home.join("systemd/user/localdesk-host.service")
}

pub fn render_systemd_user_unit(exe: &Path) -> Result<String> {
    let path = exe.to_str().ok_or_else(|| anyhow::anyhow!("non-UTF8 executable path"))?;
    ensure!(
        path.starts_with('/') && !path.chars().any(char::is_control),
        "invalid executable path"
    );
    let escaped = path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    Ok(
        include_str!("../../../scripts/localdesk-host.service")
            .lines()
            .map(|line| {
                if line.starts_with("ExecStart=") {
                    format!("ExecStart=\"{escaped}\" host --unattended\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect(),
    )
}

pub fn systemd_user_state(load: &str, active: &str) -> HostServiceState {
    use HostServiceState::*;
    match (load.trim(), active.trim()) {
        ("not-found", _) => NotInstalled,
        ("loaded", "active") => Running,
        ("loaded", "inactive" | "failed") => Stopped,
        _ => Unknown,
    }
}

pub fn windows_task_query() -> [&'static str; 8] {
    ["schtasks.exe", "/Query", "/TN", "LocalDeskHost", "/FO", "CSV", "/NH", "/V"]
}

pub fn parse_windows_task_state(success: bool, output: &str) -> HostServiceState {
    use HostServiceState::*;
    if !success {
        return if output.contains("cannot find the file specified")
            || output.contains("找不到指定的文件")
        {
            NotInstalled
        } else {
            Unknown
        };
    }
    // /V columns begin with HostName, TaskName, Next Run Time, Status.
    let mut fields = output.trim().trim_matches('"').split("\",\"");
    if !matches!(fields.nth(1), Some("\\LocalDeskHost" | "LocalDeskHost")) {
        return Unknown;
    }
    match fields.nth(1) {
        Some("Running" | "正在运行" | "运行中") => Running,
        Some("Ready" | "Disabled" | "就绪" | "已禁用") => Stopped,
        _ => Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use HostServiceState::*;
    #[test]
    fn systemd_render_and_states() {
        assert_eq!(
            systemd_user_unit_path(Path::new("/config")),
            Path::new("/config/systemd/user/localdesk-host.service")
        );
        assert!(
            render_systemd_user_unit(Path::new("/foo %h$bar")).unwrap()
            .contains("ExecStart=\"/foo %%h$$bar\" host --unattended\n")
        );
        for bad in ["foo", "/foo\nExecStart=x"] {
            assert!(render_systemd_user_unit(Path::new(bad)).is_err());
        }
        assert_eq!(systemd_user_state("not-found", ""), NotInstalled);
        for (s, expected) in [
            ("active", Running),
            ("failed", Stopped),
            ("inactive", Stopped),
            ("activating", Unknown),
        ] {
            assert_eq!(systemd_user_state("loaded", s), expected)
        }
    }
    #[test]
    fn windows_query_and_states() {
        assert_eq!(
            windows_task_query().join(" "),
            "schtasks.exe /Query /TN LocalDeskHost /FO CSV /NH /V"
        );
        for (s, expected) in [
            ("Running", Running),
            ("正在运行", Running),
            ("Ready", Stopped),
            ("Disabled", Stopped),
            ("?", Unknown),
        ] {
            assert_eq!(
                parse_windows_task_state(true,&
                format!(r#""PC","\LocalDeskHost","N/A","{s}","data""#)), expected
            );
        }
        assert_eq!(parse_windows_task_state(false, "Access denied"), Unknown);
        assert_eq!(
            parse_windows_task_state(false,
            "The system cannot find the file specified."), NotInstalled
        );
        assert_eq!(parse_windows_task_state(true, ""), Unknown);
    }
}
