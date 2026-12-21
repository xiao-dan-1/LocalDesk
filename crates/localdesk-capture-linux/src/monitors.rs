//! Mutter monitor discovery and unattended Wayland readiness checks.

use super::runtime::build_uncached_proxy;
use super::tokens::{load_restore_token, token_path_for};
use super::unlock::{can_unlock_via_gdm, parse_gdm_autologin_conf, GdmAutoLoginConfig};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;

/// Metadata describing an active Wayland monitor reported by GNOME Mutter DisplayConfig.
#[derive(Debug, Clone, PartialEq)]
pub struct WaylandMonitorInfo {
    pub index: usize,
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
    pub left: i32,
    pub top: i32,
    pub scale: f64,
    pub is_primary: bool,
}

pub(super) struct RawMutterMode {
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) refresh_hz: f64,
    pub(super) is_current: bool,
}

pub(super) struct RawMutterMonitor {
    pub(super) connector: String,
    pub(super) vendor: String,
    pub(super) product: String,
    pub(super) modes: Vec<RawMutterMode>,
}

pub(super) struct RawLogicalMonitor {
    pub(super) left: i32,
    pub(super) top: i32,
    pub(super) scale: f64,
    pub(super) is_primary: bool,
    pub(super) connectors: Vec<String>,
}

pub(super) fn parse_mutter_monitors(
    monitors: &[RawMutterMonitor],
    logical: &[RawLogicalMonitor],
) -> Vec<WaylandMonitorInfo> {
    let mut result = Vec::with_capacity(monitors.len());
    for (index, mon) in monitors.iter().enumerate() {
        let mode = mon
            .modes
            .iter()
            .find(|m| m.is_current)
            .or_else(|| mon.modes.first());
        let (width, height, refresh_hz) = match mode {
            Some(m) => (m.width.max(0) as u32, m.height.max(0) as u32, m.refresh_hz),
            None => (0, 0, 0.0),
        };
        let log = logical
            .iter()
            .find(|l| l.connectors.iter().any(|c| c == &mon.connector));
        let (left, top, scale, is_primary) = match log {
            Some(l) => (l.left, l.top, l.scale, l.is_primary),
            None => (0, 0, 1.0, false),
        };
        result.push(WaylandMonitorInfo {
            index,
            connector: mon.connector.clone(),
            vendor: mon.vendor.clone(),
            product: mon.product.clone(),
            width,
            height,
            refresh_hz,
            left,
            top,
            scale,
            is_primary,
        });
    }
    result
}

/// Queries active Wayland monitors via `org.gnome.Mutter.DisplayConfig.GetCurrentState`.
pub async fn list_wayland_monitors() -> Result<Vec<WaylandMonitorInfo>> {
    type MutterMode = (
        String,
        i32,
        i32,
        f64,
        f64,
        Vec<f64>,
        HashMap<String, zbus::zvariant::OwnedValue>,
    );
    type MutterMonitor = (
        (String, String, String, String),
        Vec<MutterMode>,
        HashMap<String, zbus::zvariant::OwnedValue>,
    );
    type MutterLogicalMonitor = (
        i32,
        i32,
        f64,
        u32,
        bool,
        Vec<(String, String, String, String)>,
        HashMap<String, zbus::zvariant::OwnedValue>,
    );
    type MutterDisplayState = (
        u32,
        Vec<MutterMonitor>,
        Vec<MutterLogicalMonitor>,
        HashMap<String, zbus::zvariant::OwnedValue>,
    );

    let conn = zbus::Connection::session()
        .await
        .context("connect to session D-Bus for DisplayConfig")?;
    let reply = conn
        .call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.gnome.Mutter.DisplayConfig"),
            "GetCurrentState",
            &(),
        )
        .await
        .context("call org.gnome.Mutter.DisplayConfig.GetCurrentState")?;
    let (_serial, raw_monitors, raw_logical, _props): MutterDisplayState = reply
        .body()
        .deserialize()
        .context("deserialize Mutter DisplayConfig.GetCurrentState")?;

    let monitors: Vec<RawMutterMonitor> = raw_monitors
        .into_iter()
        .map(|((connector, vendor, product, _serial), modes, _props)| RawMutterMonitor {
            connector,
            vendor,
            product,
            modes: modes
                .into_iter()
                .map(|(_id, width, height, refresh_hz, _pref, _scales, mprops)| {
                    let is_current = mprops
                        .get("is-current")
                        .and_then(|v| v.downcast_ref::<bool>().ok())
                        .unwrap_or(false);
                    RawMutterMode {
                        width,
                        height,
                        refresh_hz,
                        is_current,
                    }
                })
                .collect(),
        })
        .collect();

    let logical: Vec<RawLogicalMonitor> = raw_logical
        .into_iter()
        .map(
            |(left, top, scale, _transform, is_primary, attached, _props)| RawLogicalMonitor {
                left,
                top,
                scale,
                is_primary,
                connectors: attached.into_iter().map(|(c, _, _, _)| c).collect(),
            },
        )
        .collect();

    Ok(parse_mutter_monitors(&monitors, &logical))
}

/// Removes saved Wayland portal `restore_token` files so the next host session
/// opens the GNOME portal monitor picker (`--monitor reselect`).
pub fn clear_wayland_restore_tokens() -> Result<usize> {
    let mut removed = 0usize;
    for filename in ["wayland_rd_restore_token", "wayland_restore_token"] {
        if let Some(path) = token_path_for(filename) {
            if path.exists() {
                fs::remove_file(&path).with_context(|| {
                    format!("remove saved Wayland restore token {}", path.display())
                })?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Read-only status of a saved Wayland portal `restore_token` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenFileStatus {
    pub path: Option<PathBuf>,
    pub exists: bool,
    pub non_empty: bool,
    pub mode_0600_ok: bool,
}

/// Read-only Wayland unattended readiness report used by `localdesk doctor`.
#[derive(Debug, Clone)]
pub struct WaylandDoctorReport {
    pub session_type: Option<String>,
    pub wayland_display: Option<String>,
    pub rd_token: TokenFileStatus,
    pub sc_token: TokenFileStatus,
    pub portal_reachable: bool,
    pub screen_locked: Option<bool>,
    pub can_unlock_gdm: bool,
    pub monitors: std::result::Result<Vec<WaylandMonitorInfo>, String>,
    pub gdm_conf_path: Option<PathBuf>,
    pub gdm_autologin: Option<GdmAutoLoginConfig>,
    pub current_user: Option<String>,
    pub host_service_enabled: Option<String>,
    pub host_service_active: Option<String>,
    pub autolock_service_enabled: Option<String>,
}

fn inspect_token_file(filename: &str) -> TokenFileStatus {
    let path = token_path_for(filename);
    let Some(ref p) = path else {
        return TokenFileStatus {
            path: None,
            exists: false,
            non_empty: false,
            mode_0600_ok: false,
        };
    };
    let exists = p.exists();
    let non_empty = load_restore_token(p).is_some();
    #[cfg(unix)]
    let mode_0600_ok = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p)
            .map(|m| (m.permissions().mode() & 0o777) == 0o600)
            .unwrap_or(false)
    };
    #[cfg(not(unix))]
    let mode_0600_ok = exists;

    TokenFileStatus {
        path,
        exists,
        non_empty,
        mode_0600_ok,
    }
}

async fn query_portal_reachable() -> bool {
    let Ok(conn) = zbus::Connection::session().await else {
        return false;
    };
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &("org.freedesktop.portal.Desktop",),
    )
    .await
    .and_then(|msg| msg.body().deserialize::<bool>())
    .unwrap_or(false)
}

async fn query_screen_locked_opt() -> Option<bool> {
    let conn = zbus::Connection::session().await.ok()?;
    let proxy = build_uncached_proxy(
        &conn,
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    )
    .await
    .ok()?;
    proxy.call::<_, _, bool>("GetActive", &()).await.ok()
}

async fn query_systemctl_user(args: &[&str]) -> Option<String> {
    let out = tokio::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !stdout.is_empty() {
        Some(stdout)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.is_empty() {
            None
        } else {
            Some(stderr)
        }
    }
}

/// Inspects the local Linux GNOME Wayland environment for unattended readiness without modifying state.
pub async fn inspect_wayland_unattended_readiness() -> WaylandDoctorReport {
    let session_type = std::env::var("XDG_SESSION_TYPE")
        .ok()
        .filter(|s| !s.is_empty());
    let wayland_display = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|s| !s.is_empty());
    let rd_token = inspect_token_file("wayland_rd_restore_token");
    let sc_token = inspect_token_file("wayland_restore_token");

    let (
        portal_reachable,
        screen_locked,
        can_unlock_gdm,
        monitors_res,
        host_service_enabled,
        host_service_active,
        autolock_service_enabled,
    ) = tokio::join!(
        query_portal_reachable(),
        query_screen_locked_opt(),
        can_unlock_via_gdm(),
        list_wayland_monitors(),
        query_systemctl_user(&["is-enabled", "localdesk-host.service"]),
        query_systemctl_user(&["is-active", "localdesk-host.service"]),
        query_systemctl_user(&["is-enabled", "localdesk-autolock.service"]),
    );

    let monitors = monitors_res.map_err(|e| format!("{e:#}"));
    let mut gdm_conf_path = None;
    let mut gdm_autologin = None;
    for candidate in ["/etc/gdm3/custom.conf", "/etc/gdm/custom.conf"] {
        let path = PathBuf::from(candidate);
        if path.exists() {
            gdm_conf_path = Some(path.clone());
            if let Ok(contents) = fs::read_to_string(&path) {
                gdm_autologin = Some(parse_gdm_autologin_conf(&contents));
            }
            break;
        }
    }
    let current_user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|s| !s.is_empty());

    WaylandDoctorReport {
        session_type,
        wayland_display,
        rd_token,
        sc_token,
        portal_reachable,
        screen_locked,
        can_unlock_gdm,
        monitors,
        gdm_conf_path,
        gdm_autologin,
        current_user,
        host_service_enabled,
        host_service_active,
        autolock_service_enabled,
    }
}
