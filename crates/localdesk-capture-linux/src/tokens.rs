//! Portal failure classification and restore-token policy shared by startup and recovery.

use anyhow::{Context, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PortalStartFailureKind {
    Locked,
    Transient,
    ConsentRequired,
}

pub(super) fn is_transient_inhibit_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.to_string().to_ascii_lowercase().contains("inhibited")
    })
}

pub(super) fn classify_portal_start_error(err: &anyhow::Error, screen_locked: bool) -> PortalStartFailureKind {
    if screen_locked || is_transient_inhibit_error(err) {
        return PortalStartFailureKind::Locked;
    }
    let is_transient = err.chain().any(|cause| {
        let msg = cause.to_string().to_ascii_lowercase();
        msg.contains("serviceunknown")
            || msg.contains("namehasnoowner")
            || msg.contains("no reply")
            || msg.contains("noreply")
            || msg.contains("failed to connect")
            || msg.contains("connection refused")
            || msg.contains("broken pipe")
            || msg.contains("pipewire")
            || msg.contains("disconnected")
            || msg.contains("temporarily unavailable")
            || msg.contains("not ready")
    });
    if is_transient {
        return PortalStartFailureKind::Transient;
    }

    let is_start_consent_phase = err.chain().any(|cause| {
        let msg = cause.to_string().to_ascii_lowercase();
        msg.contains("missing wayland")
            || msg.contains("unattended ")
            || msg.contains("start screencast portal prompt")
            || msg.contains("read screencast start response")
            || msg.contains("start remotedesktop portal prompt")
            || msg.contains("read remotedesktop start response")
    });
    if is_start_consent_phase {
        PortalStartFailureKind::ConsentRequired
    } else {
        PortalStartFailureKind::Transient
    }
}

pub(super) fn required_token_filename(enable_input: bool) -> &'static str {
    if enable_input {
        "wayland_rd_restore_token"
    } else {
        "wayland_restore_token"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TokenFileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

pub(super) fn read_token_fingerprint(path: &Path) -> Option<TokenFileFingerprint> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() == 0 {
        return None;
    }
    let _ = load_restore_token(path)?;
    Some(TokenFileFingerprint {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

pub(super) fn handle_portal_token_after_start(
    response_token: Option<&str>,
    token_path: Option<&PathBuf>,
    saved_token_present: bool,
    allow_clear_token: bool,
    unattended: bool,
    failure_kind: Option<PortalStartFailureKind>,
    label: &str,
) {
    if failure_kind.is_some() {
        if !unattended
            && allow_clear_token
            && saved_token_present
            && failure_kind == Some(PortalStartFailureKind::ConsentRequired)
        {
            if let Some(path) = token_path {
                warn!(target: crate::LOG_TARGET, path = %path.display(), "clearing stale Wayland {label} restore_token after failed start");
                clear_restore_token(path);
            }
        }
        return;
    }
    if let (Some(new_token), Some(path)) = (response_token, token_path) {
        if let Err(err) = save_restore_token(path, new_token) {
            warn!(target: crate::LOG_TARGET, error = %err, path = %path.display(), "failed to save Wayland {label} restore_token");
        } else {
            info!(target: crate::LOG_TARGET, path = %path.display(), "saved Wayland {label} restore_token for silent reconnect");
        }
    }
}

pub(super) fn default_token_path() -> Option<PathBuf> {
    token_path_for("wayland_restore_token")
}

pub(super) fn token_path_for(filename: &str) -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("localdesk").join(filename));
        }
    }
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".config/localdesk").join(filename))
}

pub(super) fn load_restore_token(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub(super) fn save_restore_token(path: &Path, token: &str) -> Result<()> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create dir {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("token");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("create temp {}", tmp_path.display()))?;
        file.write_all(trimmed.as_bytes())
            .and_then(|_| file.sync_all())
            .with_context(|| format!("write temp {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;
    Ok(())
}

pub(super) fn clear_restore_token(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
#[test]
fn pbt_restore_token() {
    crate::pbt::check(|c| {
        let token = format!("token-{}", c.at(0));
        let path = std::env::temp_dir().join(format!(
            "localdesk-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("token");
        handle_portal_token_after_start(
            Some(&token),
            Some(&file),
            false,
            false,
            false,
            None,
            "test",
        );
        assert_eq!(load_restore_token(&file).as_ref(), Some(&token));
        let (allow, unattended) = (c.at(1) & 1 == 0, c.at(2) & 1 == 0);
        handle_portal_token_after_start(
            None,
            Some(&file),
            true,
            allow,
            unattended,
            Some(PortalStartFailureKind::ConsentRequired),
            "test",
        );
        assert_eq!(
            load_restore_token(&file),
            (!allow || unattended).then_some(token)
        );
        if file.exists() {
            std::fs::remove_file(&file).unwrap();
        }
        std::fs::remove_dir(path).unwrap();
    });
}
