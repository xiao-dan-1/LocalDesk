//! Host identity, connection setup and the interactive unlock flow.

use localdesk_transport::{ConnectFailure, PairingRejectedError};
#[derive(Debug)]
pub enum SessionConfigError {
    MissingToken(SocketAddr),
    UnknownHost(String),
    FingerprintConflict(SocketAddr),
    InvalidAlias,
    InvalidTarget,
}

impl std::fmt::Display for SessionConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingToken(addr) => write!(f, "missing --token for {addr}"),
            Self::UnknownHost(name) => write!(f, "unknown host {name}"),
            Self::FingerprintConflict(addr) => write!(f, "fingerprint mismatch for {addr}"),
            Self::InvalidAlias => f.write_str("invalid host alias"),
            Self::InvalidTarget => f.write_str("invalid host target"),
        }
    }
}

impl std::error::Error for SessionConfigError {}

pub fn is_non_retryable_connect_error(err: &anyhow::Error) -> bool {
    err.is::<SessionConfigError>()
        || err.is::<PairingRejectedError>()
        || err
            .downcast_ref::<ConnectFailure>()
            .is_some_and(|kind| !kind.is_retryable())
}

use anyhow::{bail, Context, Result};
use localdesk_proto::{ControlMsg, UNLOCK_CLIENT_NAME};
use localdesk_transport::{
    default_config_dir, sanitize_host_alias, validate_host_alias, ClientSession, KnownHostEntry,
    KnownHosts, QuicClient,
};
use std::net::SocketAddr;
use std::time::Duration;
use tracing::info;

#[derive(Clone)]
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
        validate_host_alias(&trimmed).context(SessionConfigError::InvalidAlias)?;
        return Ok(Some(trimmed));
    }
    if existing_alias.is_some() {
        return Ok(existing_alias);
    }
    if let ControlMsg::Welcome { host_name, .. } | ControlMsg::WelcomeV5 { host_name, .. } = welcome
    {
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

pub async fn connect_client_session(
    addr: SocketAddr,
    fingerprint: Option<&str>,
    token_opt: Option<&str>,
    alias_override: Option<&str>,
    tofu: bool,
    persist_known_host: bool,
    client_name: &str,
) -> Result<(ClientSession, ControlMsg)> {
    let opts = UnlockOptions {
        addr,
        fingerprint: fingerprint.map(str::to_owned),
        token: token_opt.map(str::to_owned),
        alias: alias_override.map(str::to_owned),
        tofu,
        persist_known_host,
    };
    connect_with_store(
        &opts,
        client_name,
        localdesk_proto::ClientCapabilities::desktop(),
        &FileKnownHostStore,
    )
    .await
}

pub trait KnownHostStore: Send + Sync {
    fn load(&self) -> Result<Option<KnownHosts>>;
    fn save(&self, hosts: &KnownHosts) -> Result<()>;
}

pub struct FileKnownHostStore;
impl KnownHostStore for FileKnownHostStore {
    fn load(&self) -> Result<Option<KnownHosts>> {
        default_config_dir()
            .map(|dir| KnownHosts::load(dir.join("known_hosts")))
            .transpose()
    }
    fn save(&self, hosts: &KnownHosts) -> Result<()> {
        hosts.save()
    }
}

pub async fn connect_with_store(
    opts: &UnlockOptions,
    client_name: &str,
    caps: localdesk_proto::ClientCapabilities,
    store: &dyn KnownHostStore,
) -> Result<(ClientSession, ControlMsg)> {
    let addr = opts.addr;
    let fingerprint = opts.fingerprint.as_deref();
    let token_opt = opts.token.as_deref();
    let alias_override = opts.alias.as_deref();
    let tofu = opts.tofu;
    if let Some(explicit) = alias_override {
        validate_host_alias(explicit.trim()).context(SessionConfigError::InvalidAlias)?;
    }
    let mut known_hosts = if opts.persist_known_host {
        store.load()?
    } else {
        None
    };
    let saved_entry = known_hosts.as_ref().and_then(|kh| kh.get(&addr)).cloned();

    if let Some(explicit_fp) = fingerprint {
        let normalized_fp = explicit_fp.replace(':', "").to_ascii_lowercase();
        if let Some(ref saved) = saved_entry {
            if saved.fingerprint != normalized_fp {
                let kh_path = known_hosts
                    .as_ref()
                    .map(|kh| kh.path().display().to_string())
                    .unwrap_or_else(|| "known_hosts".to_string());
                return Err(SessionConfigError::FingerprintConflict(addr)).with_context(|| format!(
                    "fingerprint mismatch for {addr} (saved {}, provided {normalized_fp}); remove stale entry from {kh_path} if the host identity intentionally changed",
                    saved.fingerprint
                ));
            }
        }
        let token = token_opt
            .map(ToString::to_string)
            .or_else(|| saved_entry.as_ref().map(|e| e.token.clone()))
            .ok_or(SessionConfigError::MissingToken(addr))?;
        let res =
            QuicClient::connect_with_capabilities(addr, &normalized_fp, &token, client_name, caps)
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
            store.save(kh)?;
        }
        Ok(res)
    } else if let Some(saved) = saved_entry {
        let token = token_opt
            .map(ToString::to_string)
            .unwrap_or_else(|| saved.token.clone());
        info!(target: super::LOG_TARGET, %addr, fingerprint = %saved.fingerprint, "reusing pinned known_hosts identity");
        let res = QuicClient::connect_with_capabilities(
            addr,
            &saved.fingerprint,
            &token,
            client_name,
            caps,
        )
        .await
        .context("connect to known LocalDesk host")?;
        let token_changed = token_opt.is_some() && token != saved.token;
        if let Some(ref mut kh) = known_hosts {
            let alias = resolve_entry_alias(kh, addr, alias_override, saved.alias.clone(), &res.1)?;
            if token_changed || alias != saved.alias {
                kh.upsert(
                    addr,
                    KnownHostEntry {
                        fingerprint: saved.fingerprint,
                        token,
                        alias,
                    },
                );
                store.save(kh)?;
            }
        }
        Ok(res)
    } else if tofu {
        let token = token_opt
            .map(ToString::to_string)
            .ok_or(SessionConfigError::MissingToken(addr))
            .context("--tofu requires --token <PAIRING_TOKEN> on first connect")?;
        let (sess, welcome, pinned_fp) =
            QuicClient::connect_tofu_with_capabilities(addr, &token, client_name, caps)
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
            store.save(kh)?;
            info!(target: super::LOG_TARGET, path = %kh.path().display(), ?alias, "saved host to known_hosts");
        }
        Ok((sess, welcome))
    } else {
        Err(SessionConfigError::UnknownHost(addr.to_string())).with_context(|| format!(
            "unknown host {addr}: pass --tofu --token <TOKEN> for first connect, or --fingerprint <SHA256> --token <TOKEN>"
        ))
    }
}

pub async fn run_unlock_with_password(
    opts: UnlockOptions,
    password: impl FnOnce(&str) -> Result<String> + Send + 'static,
) -> Result<String> {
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
        ControlMsg::Welcome { host_name, .. } | ControlMsg::WelcomeV5 { host_name, .. } => {
            host_name
        }
        other => bail!("unexpected welcome message: {other:?}"),
    };

    let password = tokio::task::spawn_blocking(move || password(&host_name))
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
        Ok(Ok((true, message))) => Ok(message),
        Ok(Ok((false, message))) => bail!("{message}"),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!("timed out waiting for unlock response from {}", opts.addr),
    }
}
