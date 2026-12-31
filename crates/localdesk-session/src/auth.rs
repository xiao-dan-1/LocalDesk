//! Host identity, connection setup and the interactive unlock flow.

use localdesk_transport::{DisconnectKind, ConnectFailure, PairingRejectedError};
#[derive(Debug)]
pub enum SessionConfigError {
    MissingToken(SocketAddr),
    UnknownHost(String),
    FingerprintConflict(SocketAddr),
    InvalidAlias,
    InvalidTarget,
    KnownHostStore,
}

impl std::fmt::Display for SessionConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingToken(addr) => write!(f, "missing pairing token for {addr}"),
            Self::UnknownHost(name) => write!(f, "unknown host {name}"),
            Self::FingerprintConflict(addr) => write!(f, "fingerprint mismatch for {addr}"),
            Self::InvalidAlias => f.write_str("invalid host alias"),
            Self::KnownHostStore => f.write_str("known host store failed"),
            Self::InvalidTarget => f.write_str("invalid host target"),
        }
    }
}

impl std::error::Error for SessionConfigError {}

pub fn classify_connect_error(err: &anyhow::Error) -> DisconnectKind {
    if err.is::<PairingRejectedError>() {
        DisconnectKind::AuthRejected
    } else if matches!(err.downcast_ref::<SessionConfigError>(), Some(SessionConfigError::KnownHostStore)) {
        DisconnectKind::KnownHostStore
    } else if err.is::<SessionConfigError>()
        || err.downcast_ref::<ConnectFailure>().is_some_and(|kind| !kind.is_retryable())
    {
        DisconnectKind::ProtocolError
    } else {
        DisconnectKind::Recoverable(String::new())
    }
}

pub fn is_non_retryable_connect_error(err: &anyhow::Error) -> bool {
    !classify_connect_error(err).is_retryable()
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

#[derive(Default)]
pub struct MemoryKnownHostStore {
    entries: std::sync::Mutex<Option<KnownHosts>>,
}

impl KnownHostStore for MemoryKnownHostStore {
    fn load(&self) -> Result<Option<KnownHosts>> {
        Ok(self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn save(&self, hosts: &KnownHosts) -> Result<()> {
        *self.entries.lock().unwrap_or_else(|e| e.into_inner()) = Some(hosts.clone());
        Ok(())
    }
}

fn store_name(hosts: &KnownHosts) -> String {
    if hosts.path().as_os_str().is_empty() {
        "<memory-store>".into()
    } else {
        hosts.path().display().to_string()
    }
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
    let mut addr = opts.addr;
    let fingerprint = opts.fingerprint.as_deref();
    let token_opt = opts.token.as_deref();
    let alias_override = opts.alias.as_deref();
    let tofu = opts.tofu;
    if let Some(explicit) = alias_override {
        validate_host_alias(explicit.trim()).context(SessionConfigError::InvalidAlias)?;
    }
    let mut known_hosts = if opts.persist_known_host {
        Some(store.load().context(SessionConfigError::KnownHostStore)?.unwrap_or_else(KnownHosts::empty_in_memory))
    } else {
        None
    };
    let saved_entry = known_hosts.as_ref().and_then(|kh| kh.get(&addr)).cloned();

    let explicit = fingerprint.map(|fp| fp.replace(':', "").to_ascii_lowercase());
    if let (Some(fp), Some(saved)) = (&explicit, &saved_entry) {
        if saved.fingerprint != *fp {
            let name = known_hosts.as_ref().map(store_name).unwrap_or_else(|| "known_hosts".into());
            return Err(SessionConfigError::FingerprintConflict(addr)).with_context(|| format!(
                "fingerprint mismatch for {addr} (saved {}, provided {fp}); remove stale entry from {name} if the host identity intentionally changed",
                saved.fingerprint
            ));
        }
    }
    // An address hint can reuse credentials only through a full, explicit pin.
    let saved_entry = saved_entry.or_else(|| {
        Some(
            known_hosts
                .as_ref()?
                .find_by_fingerprint(explicit.as_deref()?)?
                .entry
                .clone(),
        )
    });
    let pin = explicit.or_else(|| saved_entry.as_ref().map(|e| e.fingerprint.clone()));
    if pin.is_none() && !tofu {
        return Err(SessionConfigError::UnknownHost(addr.to_string())).with_context(|| format!(
            "unknown host {addr}: provide a pairing token and either trust the first connection or pin the SHA-256 certificate fingerprint"
        ));
    }
    let token = token_opt.map(str::to_owned)
        .or_else(|| saved_entry.as_ref().map(|e| e.token.clone()))
        .ok_or(SessionConfigError::MissingToken(addr))?;
    let (sess, welcome, fingerprint) = if let Some(fp) = pin {
        let mut alternatives = known_hosts
            .as_ref()
            .and_then(|kh| kh.find_by_fingerprint(&fp))
            .filter(|h| h.primary_addr == addr)
            .into_iter()
            .flat_map(|h| h.addrs.iter().copied().skip(1));
        let (sess, welcome) = loop {
            match QuicClient::connect_with_capabilities(
                addr,
                &fp,
                &token,
                client_name,
                caps.clone(),
            )
            .await
            {
                Ok(session) => break session,
                Err(err) => {
                    if !is_non_retryable_connect_error(&err) {
                        if let Some(next) = alternatives.next() {
                            addr = next;
                            continue;
                        }
                    }
                    return Err(err).context("connect to LocalDesk host");
                }
            }
        };
        (sess, welcome, fp)
    } else {
        QuicClient::connect_tofu_with_capabilities(addr, &token, client_name, caps)
            .await.context("TOFU connect to LocalDesk host")?
    };
    if let Some(kh) = &mut known_hosts {
        let alias = resolve_entry_alias(
            kh,
            addr,
            alias_override,
            saved_entry.and_then(|e| e.alias),
            &welcome,
        )?;
        kh.upsert(
            addr,
            KnownHostEntry {
                fingerprint,
                token,
                alias,
            },
        )?;
        if let Err(err) = store.save(kh) {
            sess.close("known_hosts save failed");
            return Err(err).context(SessionConfigError::KnownHostStore).with_context(|| format!("save known_hosts to {}", store_name(kh)));
        }
        info!(target: super::LOG_TARGET, %addr, path = %store_name(kh), "saved host to known_hosts");
    }
    Ok((sess, welcome))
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

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{ChromaFormat, ClientCapabilities, VideoCodec};
    use localdesk_transport::{HostIdentity, HostInfo, QuicHost};

    #[tokio::test]
    async fn memory_tofu_roundtrip() -> Result<()> {
        let id = HostIdentity::generate()?;
        let host = QuicHost::bind("127.0.0.1:0".parse()?, id.clone(), HostInfo {
            host_name: "loopback".into(), width: 320, height: 180, codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420, encoder_name: "test".into(),
        })?;
        let store = MemoryKnownHostStore::default();
        assert!(store.load()?.is_none());
        let addr = host.local_addr()?;
        let mut opts = UnlockOptions {
            addr, token: Some(id.pairing_token.clone()), fingerprint: None,
            alias: Some("my-host".into()), persist_known_host: true, tofu: true,
        };
        for _ in 0..2 {
            let (server, client) = tokio::join!(host.accept(),
                connect_with_store(&opts, "mobile", ClientCapabilities::mobile(), &store));
            assert!(server?.require_inline_headers);
            client?.0.close("done");
            let entries = store.load()?.context("TOFU pin was not saved")?;
            assert_eq!(entries.get(&addr), Some(&KnownHostEntry {
                fingerprint: id.fingerprint_sha256.clone(), token: id.pairing_token.clone(),
                alias: Some("my-host".into()),
            }));
            opts.token = None;
            opts.tofu = false;
            opts.alias = None;
        }
        opts.fingerprint = Some("AA".repeat(32));
        let err = connect_with_store(&opts, "mobile", ClientCapabilities::mobile(), &store)
            .await.err().context("conflict")?;
        assert!(matches!(err.downcast_ref::<SessionConfigError>(), Some(SessionConfigError::FingerprintConflict(_))));
        assert!(err.to_string().contains("<memory-store>"));
        assert!(FileKnownHostStore.save(&KnownHosts::empty_in_memory()).is_err());
        Ok(())
    }
    #[tokio::test]
    async fn dhcp_only_promotes_after_full_pin() -> Result<()> {
        let id = HostIdentity::generate()?;
        let host = QuicHost::bind(
            "127.0.0.1:0".parse()?,
            id.clone(),
            HostInfo {
                host_name: "new".into(),
                width: 320,
                height: 180,
                codec: VideoCodec::H264,
                chroma: ChromaFormat::Yuv420,
                encoder_name: "test".into(),
            },
        )?;
        let old = "127.0.0.1:1".parse()?;
        let store = MemoryKnownHostStore::default();
        let mut kh = KnownHosts::empty_in_memory();
        kh.upsert(
            old,
            KnownHostEntry {
                fingerprint: id.fingerprint_sha256.clone(),
                token: id.pairing_token.clone(),
                alias: Some("desk".into()),
            },
        )?;
        store.save(&kh)?;
        let mut opts = UnlockOptions {
            addr: host.local_addr()?,
            fingerprint: Some(id.fingerprint_sha256[..12].into()),
            token: None,
            alias: None,
            tofu: false,
            persist_known_host: true,
        };
        assert!(
            connect_with_store(&opts, "test", ClientCapabilities::desktop(), &store)
                .await
                .is_err()
        );
        assert_eq!(store.load()?.unwrap().find_by_alias("desk").unwrap().0, old);
        opts.fingerprint = Some(id.fingerprint_sha256.clone());
        let (server, client) = tokio::join!(
            host.accept(),
            connect_with_store(&opts, "test", ClientCapabilities::desktop(), &store)
        );
        let _session = server?;
        client?.0.close("done");
        let kh = store.load()?.unwrap();
        assert_eq!(kh.entries().len(), 1);
        assert_eq!(kh.find_by_alias("desk").unwrap().0, opts.addr);
        assert_eq!(kh.candidate_addrs(&id.fingerprint_sha256), [opts.addr, old]);
        Ok(())
    }
}
