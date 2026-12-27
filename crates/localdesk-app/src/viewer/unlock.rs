//! Host identity, connection setup and the interactive unlock flow.

use super::ViewerConfigError;
use anyhow::{bail, Context, Result};
use localdesk_proto::{ControlMsg, UNLOCK_CLIENT_NAME};
use localdesk_transport::{
    default_config_dir, sanitize_host_alias, validate_host_alias, ClientSession, KnownHostEntry,
    KnownHosts, QuicClient,
};
use std::net::SocketAddr;
use std::time::Duration;
use tracing::info;

#[derive(Clone, Debug)]
pub struct UnlockOptions {
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub token: Option<String>,
    pub alias: Option<String>,
    pub tofu: bool,
    pub persist_known_host: bool,
}

fn resolve_entry_alias(
    kh: &KnownHosts,
    addr: SocketAddr,
    alias_override: Option<&str>,
    existing_alias: Option<String>,
    welcome: &ControlMsg,
) -> Result<Option<String>> {
    if let Some(explicit) = alias_override {
        let trimmed = explicit.trim().to_string();
        validate_host_alias(&trimmed).context(ViewerConfigError::InvalidAlias)?;
        return Ok(Some(trimmed));
    }
    if existing_alias.is_some() {
        return Ok(existing_alias);
    }
    if let ControlMsg::Welcome { host_name, .. } | ControlMsg::WelcomeV5 {host_name,..} = welcome {
        if let Some(candidate) = sanitize_host_alias(host_name) {
            let taken_by_other = kh
                .find_by_alias(&candidate)
                .is_some_and(|(other_addr, _)| other_addr != addr);
            if !taken_by_other {
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

pub(crate) async fn connect_client_session(
    addr: SocketAddr,
    fingerprint: Option<&str>,
    token_opt: Option<&str>,
    alias_override: Option<&str>,
    tofu: bool,
    persist_known_host: bool,
    client_name: &str,
) -> Result<(ClientSession, ControlMsg)> {
    if let Some(explicit) = alias_override {
        validate_host_alias(explicit.trim()).context(ViewerConfigError::InvalidAlias)?;
    }

    let mut known_hosts = if persist_known_host {
        default_config_dir()
            .map(|dir| KnownHosts::load(dir.join("known_hosts")))
            .transpose()?
    } else {
        None
    };

    let saved_entry = known_hosts
        .as_ref()
        .and_then(|kh| kh.get(&addr))
        .cloned();

    if let Some(explicit_fp) = fingerprint {
        let normalized_fp = explicit_fp.replace(':', "").to_ascii_lowercase();
        if let Some(ref saved) = saved_entry {
            if saved.fingerprint != normalized_fp {
                let kh_path = known_hosts
                    .as_ref()
                    .map(|kh| kh.path().display().to_string())
                    .unwrap_or_else(|| "known_hosts".to_string());
                return Err(ViewerConfigError::FingerprintConflict(addr)).with_context(|| format!(
                    "fingerprint mismatch for {addr} (saved {}, provided {normalized_fp}); remove stale entry from {kh_path} if the host identity intentionally changed",
                    saved.fingerprint
                ));
            }
        }
        let token = token_opt
            .map(ToString::to_string)
            .or_else(|| saved_entry.as_ref().map(|e| e.token.clone()))
            .ok_or(ViewerConfigError::MissingToken(addr))?;
        let res = QuicClient::connect(addr, &normalized_fp, &token, client_name)
            .await
            .context("connect to LocalDesk host")?;
        if let Some(ref mut kh) = known_hosts {
            let alias = resolve_entry_alias(
                kh,
                addr,
                alias_override,
                saved_entry.and_then(|e| e.alias),
                &res.1,
            )?;
            kh.upsert(
                addr,
                KnownHostEntry {
                    fingerprint: normalized_fp,
                    token,
                    alias,
                },
            );
            kh.save()?;
        }
        Ok(res)
    } else if let Some(saved) = saved_entry {
        let token = token_opt
            .map(ToString::to_string)
            .unwrap_or_else(|| saved.token.clone());
        info!(target: super::LOG_TARGET, %addr, fingerprint = %saved.fingerprint, "reusing pinned known_hosts identity");
        let res = QuicClient::connect(addr, &saved.fingerprint, &token, client_name)
            .await
            .context("connect to known LocalDesk host")?;
        let token_changed = token_opt.is_some() && token != saved.token;
        if let Some(ref mut kh) = known_hosts {
            let alias = resolve_entry_alias(
                kh,
                addr,
                alias_override,
                saved.alias.clone(),
                &res.1,
            )?;
            if token_changed || alias != saved.alias {
                kh.upsert(
                    addr,
                    KnownHostEntry {
                        fingerprint: saved.fingerprint,
                        token,
                        alias,
                    },
                );
                kh.save()?;
            }
        }
        Ok(res)
    } else if tofu {
        let token = token_opt
            .map(ToString::to_string)
            .ok_or(ViewerConfigError::MissingToken(addr))
            .context("--tofu requires --token <PAIRING_TOKEN> on first connect")?;
        let (sess, welcome, pinned_fp) = QuicClient::connect_tofu(addr, &token, client_name)
            .await
            .context("TOFU connect to LocalDesk host")?;
        info!(target: super::LOG_TARGET, %addr, fingerprint = %pinned_fp, "TOFU pinned new host certificate");
        if let Some(ref mut kh) = known_hosts {
            let alias = resolve_entry_alias(kh, addr, alias_override, None, &welcome)?;
            kh.upsert(
                addr,
                KnownHostEntry {
                    fingerprint: pinned_fp,
                    token,
                    alias: alias.clone(),
                },
            );
            kh.save()?;
            info!(target: super::LOG_TARGET, path = %kh.path().display(), ?alias, "saved host to known_hosts");
        }
        Ok((sess, welcome))
    } else {
        Err(ViewerConfigError::UnknownHost(addr.to_string())).with_context(|| format!(
            "unknown host {addr}: pass --tofu --token <TOKEN> for first connect, or --fingerprint <SHA256> --token <TOKEN>"
        ))
    }
}

pub async fn run_unlock(opts: UnlockOptions) -> Result<()> {
    let (mut session, welcome) = connect_client_session(
        opts.addr,
        opts.fingerprint.as_deref(),
        opts.token.as_deref(),
        opts.alias.as_deref(),
        opts.tofu,
        opts.persist_known_host,
        UNLOCK_CLIENT_NAME,
    )
    .await?;

    let host_name = match welcome {
        ControlMsg::Welcome { host_name, .. } | ControlMsg::WelcomeV5 {host_name,..} => host_name,
        other => bail!("unexpected welcome message: {other:?}"),
    };

    let password = tokio::task::spawn_blocking(move || read_password_masked(&host_name))
        .await
        .context("join password prompt task")??;
    if password.is_empty() {
        session.close("empty password");
        bail!("unlock password must not be empty");
    }

    session
        .control_tx
        .send_control(&ControlMsg::UnlockRequest { password })
        .await
        .context("send unlock request")?;

    let outcome = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match session.control_rx.recv_control().await {
                Ok(ControlMsg::UnlockResult { ok, message }) => return Ok((ok, message)),
                Ok(_) => continue,
                Err(err) => return Err(err).context("wait for unlock response"),
            }
        }
    })
    .await;

    session.close("unlock complete");

    match outcome {
        Ok(Ok((true, message))) => {
            println!("Unlock succeeded: {message}");
            Ok(())
        }
        Ok(Ok((false, message))) => bail!("{message}"),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!("timed out waiting for unlock response from {}", opts.addr),
    }
}

fn read_password_masked(host_name: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};

    let mut line = String::new();
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        stdin
            .lock()
            .read_line(&mut line)
            .context("read unlock password from stdin")?;
        return Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string());
    }

    eprint!("Password for remote host '{host_name}': ");
    let _ = std::io::stderr().flush();

    #[cfg(unix)]
    struct EchoGuard;
    #[cfg(unix)]
    impl EchoGuard {
        fn disable() -> Result<Self> {
            let status = std::process::Command::new("stty")
                .arg("-echo")
                .status()
                .context("disable terminal echo via stty")?;
            if !status.success() {
                bail!("stty -echo failed with status {status}");
            }
            Ok(Self)
        }
    }
    #[cfg(unix)]
    impl Drop for EchoGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("stty").arg("echo").status();
        }
    }

    #[cfg(windows)]
    type EchoGuard = crate::win_console::ConsoleEchoGuard;

    #[cfg(any(unix, windows))]
    let _echo_guard = EchoGuard::disable()?;

    let read_res = stdin.lock().read_line(&mut line);
    eprintln!();
    read_res.context("read unlock password")?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
}
