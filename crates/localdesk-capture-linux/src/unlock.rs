//! GNOME lock queries, login session selection and GDM reauthentication.

use super::gdm;
use super::runtime::build_uncached_proxy;
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{Read, Write};
use std::process::Stdio;
struct PasswordPayload(Vec<u8>);
impl Drop for PasswordPayload {
    fn drop(&mut self) {
        localdesk_proto::zeroize_volatile_bytes(&mut self.0);
    }
}
use std::thread;
use std::time::Duration;
use tracing::{info, warn};

async fn query_gnome_screen_locked() -> Result<bool> {
    let conn = zbus::Connection::session()
        .await
        .context("connect to session D-Bus for ScreenSaver.GetActive")?;
    let proxy = build_uncached_proxy(
        &conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    .context("connect to org.gnome.ScreenSaver")?;
    proxy
        .call::<_, _, bool>("GetActive", &())
        .await
        .context("call org.gnome.ScreenSaver.GetActive")
}

/// Returns `true` when `org.gnome.ScreenSaver` reports an active lock screen.
pub async fn is_gnome_screen_locked() -> bool {
    query_gnome_screen_locked().await.unwrap_or(false)
}

/// Returns `true` when `org.gnome.DisplayManager` is reachable on the system bus.
pub async fn can_unlock_via_gdm() -> bool {
    let Ok(conn) = zbus::Connection::system().await else {
        return false;
    };
    conn.call_method(
        Some("org.gnome.DisplayManager"),
        "/org/gnome/DisplayManager/Manager",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.gnome.DisplayManager.Manager", "Version"),
    )
    .await
    .is_ok()
}

/// Parsed `[daemon]` AutomaticLogin settings from `/etc/gdm3/custom.conf` or `/etc/gdm/custom.conf`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GdmAutoLoginConfig {
    pub enabled: bool,
    pub user: Option<String>,
}

/// Parses GDM's `custom.conf` `[daemon]` section for `AutomaticLoginEnable` and `AutomaticLogin`.
pub fn parse_gdm_autologin_conf(contents: &str) -> GdmAutoLoginConfig {
    let mut cfg = GdmAutoLoginConfig::default();
    let mut in_daemon = false;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_daemon = line[1..line.len() - 1].trim().eq_ignore_ascii_case("daemon");
            continue;
        }
        if !in_daemon {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.split('#').next().unwrap_or("").trim();
        if key.eq_ignore_ascii_case("AutomaticLoginEnable") {
            cfg.enabled = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
        } else if key.eq_ignore_ascii_case("AutomaticLogin") && !val.is_empty() {
            cfg.user = Some(val.to_string());
        }
    }
    cfg
}

pub(super) fn parse_cgroup_session_id(cgroup_contents: &str) -> Option<String> {
    for line in cgroup_contents.lines() {
        let Some((_, path)) = line.rsplit_once(':') else {
            continue;
        };
        if path.contains("user@") {
            return None;
        }
        for segment in path.split('/') {
            if let Some(rest) = segment
                .strip_prefix("session-")
                .and_then(|s| s.strip_suffix(".scope"))
            {
                if !rest.is_empty() {
                    return Some(rest.to_string());
                }
            }
        }
    }
    None
}

pub(super) fn should_hop_to_user_manager(current_session: Option<&str>, display_session: Option<&str>) -> bool {
    match (current_session, display_session) {
        (None, _) => false,
        (Some(cur), Some(disp)) => cur != disp,
        (Some(_), None) => true,
    }
}

async fn query_login1_display_session_id() -> Option<String> {
    let conn = zbus::Connection::system().await.ok()?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1/user/self",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.User", "Display"),
        )
        .await
        .ok()?;
    let val: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    let (session_id, _path) =
        <(String, zbus::zvariant::OwnedObjectPath)>::try_from(val).ok()?;
    if session_id.is_empty() {
        None
    } else {
        Some(session_id)
    }
}

/// Returns `true` when this process is bound to a non-graphical logind session
/// (e.g. an SSH `session-*.scope`), so GDM `OpenReauthenticationChannel` must
/// be invoked from `systemd --user` to target the user's graphical session.
pub async fn needs_user_manager_hop() -> bool {
    if std::env::var_os("LOCALDESK_FORCE_GDM_HOP").is_some() {
        return true;
    }
    let Ok(cgroup) = fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    let Some(current) = parse_cgroup_session_id(&cgroup) else {
        return false;
    };
    let display = query_login1_display_session_id().await;
    should_hop_to_user_manager(Some(&current), display.as_deref())
}

/// Unlocks the active GNOME user session via GDM's unprivileged P2P D-Bus
/// reauthentication channel (`OpenReauthenticationChannel` -> `gdm-password`),
/// routing through `systemd-run --user` when the Host runs in a non-graphical
/// logind session scope (such as an SSH PTY).
pub async fn unlock_via_gdm(password: &str) -> Result<()> {
    if needs_user_manager_hop().await {
        info!(target: crate::LOG_TARGET,
            "host is running in a non-graphical logind session; delegating GDM unlock to systemd --user manager"
        );
        match unlock_via_gdm_via_systemd_run(password).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                let not_found = err.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
                });
                if not_found {
                    warn!(target: crate::LOG_TARGET,
                        error = %err,
                        "systemd-run unavailable; falling back to direct GDM reauthentication"
                    );
                    return unlock_via_gdm_direct(password).await;
                }
                return Err(err);
            }
        }
    }
    unlock_via_gdm_direct(password).await
}

async fn unlock_via_gdm_via_systemd_run(password: &str) -> Result<()> {
    let exe = std::env::current_exe()
        .context("resolve current executable for systemd-run GDM unlock helper")?;
    let mut payload = Vec::with_capacity(password.len() + 1);
    payload.extend_from_slice(password.as_bytes());
    payload.push(b'\n');
    let payload = PasswordPayload(payload);

    tokio::task::spawn_blocking(move || {
        let mut child = std::process::Command::new("systemd-run")
            .args(["--user", "--quiet", "--wait", "--pipe", "--collect", "--"])
            .arg(&exe)
            .arg("__gdm-unlock-helper")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn systemd-run --user for GDM unlock helper")?;

        let write_res = if let Some(mut stdin) = child.stdin.take() {
            let res = stdin.write_all(&payload.0).and_then(|_| stdin.flush());
            drop(stdin);
            res
        } else {
            Ok(())
        };
        drop(payload);

        if let Err(err) = write_res {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err).context("write password to systemd-run GDM unlock helper");
        }

        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(22);
        let status = loop {
            match child
                .try_wait()
                .context("poll systemd-run GDM unlock helper")?
            {
                Some(status) => break status,
                None if start.elapsed() >= timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("systemd-run GDM unlock helper timed out");
                }
                None => thread::sleep(Duration::from_millis(50)),
            }
        };

        if status.success() {
            return Ok(());
        }

        let mut stderr_buf = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut stderr_buf);
        }
        let msg = stderr_buf.trim();
        if msg.is_empty() {
            bail!("GDM unlock helper failed with status {status}");
        }
        bail!("{msg}")
    })
    .await
    .context("join systemd-run GDM unlock helper task")?
}

/// Directly performs GDM P2P D-Bus reauthentication from the current process
/// and verifies that GNOME ScreenSaver actually transitions to unlocked.
pub async fn unlock_via_gdm_direct(password: &str) -> Result<()> {
    let username = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if username.is_empty() {
        bail!("cannot determine current Linux username for GDM reauthentication");
    }

    let sys_conn = zbus::Connection::system()
        .await
        .context("connect to system D-Bus for GDM unlock")?;
    let mgr_proxy = build_uncached_proxy(
        &sys_conn,
        "org.gnome.DisplayManager",
        "/org/gnome/DisplayManager/Manager",
        "org.gnome.DisplayManager.Manager",
    )
    .await
    .context("connect to org.gnome.DisplayManager.Manager")?;

    let address: String = mgr_proxy
        .call("OpenReauthenticationChannel", &(username.as_str(),))
        .await
        .context("call GDM OpenReauthenticationChannel")?;

    let channel = zbus::connection::Builder::address(address.as_str())
        .context("parse GDM reauthentication socket address")?;
    gdm::SubscribedGdmVerifier::subscribe(channel)
        .await?
        .begin_verification(&username)
        .await?
        .unlock(password, query_gnome_screen_locked)
        .await
}
