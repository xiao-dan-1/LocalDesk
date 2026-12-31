#![forbid(unsafe_code)]

pub mod pairing_uri;
mod auth_limit;
pub mod lan_mdns;
pub mod wol;
pub use auth_limit::{constant_time_eq, AuthLimitConfig};
use auth_limit::{AuthDecision, PairingAuthLimiter};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
pub mod bulk;
pub mod deadline;
pub mod pli;
use localdesk_proto::{ClientCapabilities, SessionRole, NegotiatedVideo, StreamProfile, UNLOCK_CLIENT_NAME};

#[derive(Debug, Clone, Default)]
pub struct HostCapabilities {
    pub supported_profiles: Vec<StreamProfile>,
    pub supports_intra_refresh: bool,
    pub allow_observe_only: bool,
}

pub fn negotiate_stream_profile(host: &HostCapabilities, client: &ClientCapabilities) -> Result<NegotiatedVideo, String> {
    if client.role == SessionRole::ObserveOnly && !host.allow_observe_only {
        return Err("observe-only role is not enabled on this host".into());
    }
    if client.video_disabled {
        return Ok(NegotiatedVideo::Disabled);
    }
    if client.preferred_profiles.is_empty() {
        return Err("no video profiles offered by client".into());
    }
    let profile = client.preferred_profiles.iter().find(|p| host.supported_profiles.contains(p))
        .ok_or("no common video profile")?;
    Ok(NegotiatedVideo::Stream {
        codec: profile.codec, chroma: profile.chroma,
        intra_refresh: host.supports_intra_refresh && client.allow_intra_refresh,
    })
}

pub const ALPN_LOCALDESK_V5: &[u8] = b"localdesk-v5";
use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use localdesk_core::EncodedPacket;
use localdesk_proto::{
    decode_datagram, decode_framed, decode_video_header_body, encode_datagram, encode_framed,
    encode_video_header_fixed, is_valid_png_header, unix_now_us, ChromaFormat, ControlMsg,
    DatagramMsg, PointerAction, PointerCommand, PointerMove, VideoCodec, DATAGRAM_MAX_WIRE_LEN,
    MAX_CLIPBOARD_IMAGE_BYTES, MAX_CONTROL_MSG_LEN, MAX_VIDEO_PAYLOAD_LEN,
    VIDEO_FRAME_HEADER_FRAMED_LEN,
};
use quinn::crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig};
use rand::Rng;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use sha2::{Digest, Sha256};

const ALPN_LOCALDESK_V1: &[u8] = b"localdesk-v1";
const ALPN_LOCALDESK_V3: &[u8] = b"localdesk-v3";

const ALPN_LOCALDESK_V4: &[u8] = b"localdesk-v4";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NegotiatedProtocol {
    V1,
    V3,
    V4,
    V5,
}

impl NegotiatedProtocol {
    fn from_connection(conn: &quinn::Connection) -> Self {
        match conn
            .handshake_data()
            .and_then(|hs| hs.downcast::<HandshakeData>().ok())
            .and_then(|hs| hs.protocol)
            .as_deref()
        {
            Some(ALPN_LOCALDESK_V5) => Self::V5,
            Some(ALPN_LOCALDESK_V4) => Self::V4,
            Some(ALPN_LOCALDESK_V3) => Self::V3,
            _ => Self::V1,
        }
    }

    fn check(self, msg: &ControlMsg) -> Result<()> {
        if self != Self::V5 && msg.is_v5_only() {
            bail!("capability negotiation requires localdesk-v5");
        }
        if !matches!(self, Self::V4 | Self::V5) && msg.is_v4_only() {
            bail!("resolution matching requires localdesk-v4");
        }
        Ok(())
    }
}

// v2 motion cannot be ordered against a click. Mixed peers use reliable v1.
fn supported_protocols() -> Vec<Vec<u8>> {
    vec![
        ALPN_LOCALDESK_V5.to_vec(),
        ALPN_LOCALDESK_V4.to_vec(),
        ALPN_LOCALDESK_V3.to_vec(),
        ALPN_LOCALDESK_V1.to_vec(),
    ]
}

const QUIC_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(3);
const QUIC_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone, Copy)]
struct EndpointSettings {
    protocols: fn() -> Vec<Vec<u8>>,
    handshake_timeout: Duration,
    keep_alive_interval: Duration,
    max_idle_timeout: Duration,
    datagrams: bool,
}

impl Default for EndpointSettings {
    fn default() -> Self {
        Self {
            protocols: supported_protocols,
            handshake_timeout: Duration::from_secs(5),
            keep_alive_interval: QUIC_KEEP_ALIVE_INTERVAL,
            max_idle_timeout: QUIC_MAX_IDLE_TIMEOUT,
            datagrams: true,
        }
    }
}

const BULK_STREAM_TIMEOUT: Duration = Duration::from_secs(10);
const BULK_MAGIC: [u8; 4] = *b"LDBK";
const BULK_KIND_CLIPBOARD_IMAGE_PNG: u8 = 1;

/// The single crypto provider used by every LocalDesk TLS endpoint.
#[expect(deprecated, reason = "ring is the locked provider for LocalDesk v1.18.1")]
pub fn ring_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn ensure_crypto_provider() {
    let _ = ring_crypto_provider().install_default();
}

/// Self-signed TLS identity and one-time pairing token for a QUIC host.
#[derive(Clone)]
pub struct HostIdentity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: Vec<u8>,
    pub fingerprint_sha256: String,
    pub pairing_token: String,
}

impl std::fmt::Debug for HostIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostIdentity")
            .field("fingerprint_sha256", &self.fingerprint_sha256)
            .field("pairing_token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl HostIdentity {
    /// Generates a fresh self-signed TLS certificate (`localdesk.local`) and
    /// a 6-digit numeric pairing token.
    pub fn generate() -> Result<Self> {
        let certified = rcgen::generate_simple_self_signed(vec!["localdesk.local".to_string()])
            .context("generate self-signed host certificate")?;
        let cert_der = certified.cert.der().clone();
        let key_der = certified.key_pair.serialize_der();
        let digest = Sha256::digest(cert_der.as_ref());
        let fingerprint_sha256 = hex_encode(&digest);
        let pairing_token = random_pairing_token();

        Ok(Self {
            cert_der,
            key_der,
            fingerprint_sha256,
            pairing_token,
        })
    }

    /// Returns a copy of this identity with an explicit pairing token override.
    pub fn with_token(mut self, token: String) -> Result<Self> {
        validate_pairing_token(&token)?;
        localdesk_proto::zeroize_volatile_str(&mut self.pairing_token);
        self.pairing_token = token;
        Ok(self)
    }

    /// Loads persisted TLS identity and pairing token from `dir`, or generates and saves
    /// them (`0700` dir, `0600` key/token files on Unix) when absent.
    pub fn load_or_generate(dir: &Path, token_override: Option<&str>) -> Result<Self> {
        ensure_private_dir(dir)?;
        let cert_path = dir.join("host_cert.der");
        let key_path = dir.join("host_key.der");
        let token_path = dir.join("host_token");

        let (cert_der, key_der) = if cert_path.is_file() && key_path.is_file() {
            let cert_bytes = fs::read(&cert_path)
                .with_context(|| format!("read host cert {}", cert_path.display()))?;
            let key_bytes = fs::read(&key_path)
                .with_context(|| format!("read host key {}", key_path.display()))?;
            if cert_bytes.is_empty() || key_bytes.is_empty() {
                bail!(
                    "empty persisted host cert/key in {}; remove them to regenerate",
                    dir.display()
                );
            }
            (CertificateDer::from(cert_bytes), key_bytes)
        } else {
            let fresh = Self::generate()?;
            write_private_file(&cert_path, fresh.cert_der.as_ref(), false)?;
            write_private_file(&key_path, &fresh.key_der, true)?;
            (fresh.cert_der.clone(), fresh.key_der.clone())
        };

        let fingerprint_sha256 = certificate_fingerprint(cert_der.as_ref());

        let pairing_token = if let Some(override_tok) = token_override {
            let trimmed = override_tok.trim();
            validate_pairing_token(trimmed)?;
            trimmed.to_string()
        } else if token_path.is_file() {
            let saved = fs::read_to_string(&token_path)
                .with_context(|| format!("read host token {}", token_path.display()))?;
            let trimmed = saved.trim();
            if trimmed.is_empty() || validate_pairing_token(trimmed).is_err() {
                let fresh_tok = random_pairing_token();
                write_private_file(&token_path, fresh_tok.as_bytes(), true)?;
                fresh_tok
            } else {
                trimmed.to_string()
            }
        } else {
            let fresh_tok = random_pairing_token();
            write_private_file(&token_path, fresh_tok.as_bytes(), true)?;
            fresh_tok
        };

        Ok(Self {
            cert_der,
            key_der,
            fingerprint_sha256,
            pairing_token,
        })
    }
}

impl Drop for HostIdentity {
    fn drop(&mut self) {
        localdesk_proto::zeroize_volatile_bytes(&mut self.key_der);
        localdesk_proto::zeroize_volatile_str(&mut self.pairing_token);
    }
}

/// Validates that a pairing token is non-empty and free of whitespace or control characters
/// (preventing `known_hosts` field splitting or line injection).
pub fn validate_pairing_token(token: &str) -> Result<()> {
    if token.is_empty() {
        bail!("pairing token must not be empty");
    }
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("pairing token must not contain whitespace or control characters");
    }
    Ok(())
}

/// Returns the per-user LocalDesk config directory (`~/.config/localdesk` on Unix,
/// `%APPDATA%\localdesk` on Windows).
pub fn default_config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            if !appdata.is_empty() {
                return Some(PathBuf::from(appdata).join("localdesk"));
            }
        }
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|home| PathBuf::from(home).join(".config").join("localdesk"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return Some(PathBuf::from(xdg).join("localdesk"));
            }
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| PathBuf::from(home).join(".config").join("localdesk"))
    }
}

/// Validates an optional host alias (1..=64 ASCII `[A-Za-z0-9._-]`, not a socket/IP address).
pub fn validate_host_alias(alias: &str) -> Result<()> {
    if alias.is_empty() || alias.len() > 64 {
        bail!("host alias must be 1..=64 characters");
    }
    if !alias
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        bail!("host alias '{alias}' may only contain ASCII letters, digits, '.', '_', or '-'");
    }
    if alias.parse::<SocketAddr>().is_ok() || alias.parse::<IpAddr>().is_ok() {
        bail!("host alias '{alias}' must not look like an IP or socket address");
    }
    Ok(())
}

/// Sanitizes an arbitrary host name into a valid `known_hosts` alias, if possible.
pub fn sanitize_host_alias(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(64));
    let mut prev_dash = false;
    for b in raw.trim().bytes() {
        if out.len() >= 64 {
            break;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
            out.push(b as char);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| matches!(c, '.' | '_' | '-'));
    if trimmed.is_empty() {
        return None;
    }
    let candidate = trimmed.to_string();
    validate_host_alias(&candidate).ok()?;
    Some(candidate)
}

/// Saved Viewer trust-on-first-use record for a remote Host endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct KnownHostEntry {
    pub fingerprint: String,
    pub token: String,
    pub alias: Option<String>,
}

impl std::fmt::Debug for KnownHostEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KnownHostEntry")
            .field("fingerprint", &self.fingerprint)
            .field("token", &"<redacted>")
            .field("alias", &self.alias)
            .finish()
    }
}

/// A single authenticated identity. Only its primary address crosses the v1 FFI.
#[derive(Debug, Clone)]
pub struct KnownHost {
    pub primary_addr: SocketAddr,
    pub addrs: Vec<SocketAddr>,
    pub entry: KnownHostEntry,
    pub mac: Option<String>,
}

#[derive(Debug, Clone)]
pub struct KnownHosts {
    path: PathBuf,
    records: BTreeMap<String, KnownHost>,
    primary_view: std::sync::OnceLock<BTreeMap<String, KnownHostEntry>>,
}

impl KnownHosts {
    pub fn empty_in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            records: BTreeMap::new(),
            primary_view: Default::default(),
        }
    }
    pub fn from_entries(
        path: impl Into<PathBuf>,
        entries: BTreeMap<String, KnownHostEntry>,
    ) -> Result<Self> {
        let mut hosts = Self {
            path: path.into(),
            ..Self::empty_in_memory()
        };
        for (key, entry) in entries {
            let addr = key.parse().context("invalid known host address")?;
            anyhow::ensure!(hosts.get(&addr).is_none(), "duplicate address {addr}");
            hosts.upsert(addr, entry)?;
        }
        Ok(hosts)
    }
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let mut hosts = Self {
            path: path.into(),
            ..Self::empty_in_memory()
        };
        let raw = match fs::read_to_string(&hosts.path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(hosts),
            Err(e) => return Err(e).context("read known_hosts"),
        };
        for (i, line) in raw.lines().enumerate() {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            hosts
                .read_line(line)
                .with_context(|| format!("invalid known_hosts line {}", i + 1))?;
        }
        Ok(hosts)
    }

    fn read_line(&mut self, line: &str) -> Result<()> {
        let mut parts = line.split_whitespace();
        let first = parts.next().context("missing address")?;
        let fp = parts
            .next()
            .context("missing fingerprint")?
            .to_ascii_lowercase();
        let v2 = first == "v2";
        let addr = if v2 {
            parts.next().context("missing primary")?
        } else {
            first
        }
        .parse::<SocketAddr>()?;
        let token = parts.next().context("missing token")?.to_owned();
        let mut alias = None;
        let mut mac = None;
        let mut extra = None;
        if v2 {
            anyhow::ensure!(
                line.trim() == line
                    && !line.contains("  ")
                    && !line
                        .chars()
                        .any(|c| c.is_control() || (c.is_whitespace() && c != ' ')),
                "invalid separators"
            );
            for field in parts {
                match field.split_once('=') {
                    Some(("alias", v)) if alias.is_none() => alias = Some(v.to_owned()),
                    Some(("mac", v)) if mac.is_none() => mac = Some(wol::normalize_mac(v)?),
                    Some(("addrs", v)) if extra.is_none() => {
                        let mut list = Vec::new();
                        for s in v.split(',') {
                            let a = s.parse::<SocketAddr>()?;
                            anyhow::ensure!(
                                a.port() != 0 && !a.ip().is_unspecified() && !list.contains(&a),
                                "invalid candidate"
                            );
                            list.push(a);
                        }
                        anyhow::ensure!(
                            list.len() + usize::from(!list.contains(&addr)) <= 8,
                            "too many candidates"
                        );
                        extra = Some(list);
                    }
                    _ => bail!("invalid v2 field"),
                }
            }
        } else {
            alias = parts.next().map(str::to_owned);
            anyhow::ensure!(parts.next().is_none(), "extra fields");
        }
        let entry = KnownHostEntry {
            fingerprint: fp,
            token,
            alias,
        };
        if let Some(list) = extra {
            for a in list.into_iter().rev().filter(|a| *a != addr) {
                self.upsert(a, entry.clone())?;
            }
        }
        self.upsert(addr, entry)?;
        if mac.is_some() {
            self.set_mac(addr, mac)?;
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn entries(&self) -> &BTreeMap<String, KnownHostEntry> {
        self.primary_view.get_or_init(|| {
            self.records
                .values()
                .map(|h| (h.primary_addr.to_string(), h.entry.clone()))
                .collect()
        })
    }
    pub fn identities(&self) -> impl Iterator<Item = &KnownHost> {
        self.records.values()
    }
    fn by_addr(&self, addr: &SocketAddr) -> Option<&KnownHost> {
        self.identities().find(|h| h.addrs.contains(addr))
    }
    pub fn get(&self, addr: &SocketAddr) -> Option<&KnownHostEntry> {
        Some(&self.by_addr(addr)?.entry)
    }
    pub fn find_by_fingerprint(&self, fp: &str) -> Option<&KnownHost> {
        self.records.get(&fp.to_ascii_lowercase())
    }
    pub fn find_by_fingerprint_prefix(&self, prefix: &str) -> Option<&KnownHost> {
        if prefix.len() != 12 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let prefix = prefix.to_ascii_lowercase();
        let mut iter = self
            .records
            .range(prefix.clone()..)
            .take_while(|(fp, _)| fp.starts_with(&prefix));
        let (_, first) = iter.next()?;
        iter.next().is_none().then_some(first)
    }
    pub fn candidate_addrs(&self, target: impl ToString) -> &[SocketAddr] {
        let target = target.to_string();
        self.find_by_fingerprint(&target)
            .or_else(|| self.by_addr(&target.parse().ok()?))
            .map_or(&[], |h| h.addrs.as_slice())
    }
    pub fn find_by_alias(&self, alias: &str) -> Option<(SocketAddr, &KnownHostEntry)> {
        self.identities()
            .find(|h| {
                h.entry
                    .alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(alias.trim()))
            })
            .map(|h| (h.primary_addr, &h.entry))
    }
    pub fn remove(&mut self, addr: &SocketAddr) -> Option<KnownHostEntry> {
        let key = self.get(addr)?.fingerprint.clone();
        self.primary_view.take();
        Some(self.records.remove(&key)?.entry)
    }
    pub fn set_mac(&mut self, target: impl ToString, mac: Option<String>) -> Result<()> {
        let addr = *self
            .candidate_addrs(target)
            .first()
            .context("unknown host")?;
        let h = self
            .records
            .values_mut()
            .find(|h| h.primary_addr == addr)
            .context("unknown host")?;
        h.mac = mac.as_deref().map(wol::normalize_mac).transpose()?;
        Ok(())
    }
    pub fn set_alias(&mut self, addr: SocketAddr, alias: Option<String>) -> Result<()> {
        if let Some(a) = &alias {
            validate_host_alias(a)?;
        }
        let key = self.get(&addr).context("unknown host")?.fingerprint.clone();
        self.primary_view.take();
        for (fp, h) in &mut self.records {
            if fp == &key {
                h.entry.alias = alias.clone();
            } else if alias
                .as_ref()
                .zip(h.entry.alias.as_ref())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                h.entry.alias = None;
            }
        }
        Ok(())
    }
    pub fn upsert(&mut self, addr: SocketAddr, mut entry: KnownHostEntry) -> Result<()> {
        anyhow::ensure!(
            addr.port() != 0 && !addr.ip().is_unspecified(),
            "invalid address"
        );
        anyhow::ensure!(
            entry.fingerprint.len() == 64
                && entry.fingerprint.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid fingerprint"
        );
        entry.fingerprint.make_ascii_lowercase();
        validate_pairing_token(&entry.token)?;
        if let Some(alias) = &entry.alias {
            validate_host_alias(alias)?;
        }
        anyhow::ensure!(
            self.get(&addr)
                .is_none_or(|e| e.fingerprint == entry.fingerprint),
            "fingerprint conflict for {addr}"
        );
        self.primary_view.take();
        let mut addrs = vec![addr];
        let mut mac = None;
        if let Some(old) = self.records.remove(&entry.fingerprint) {
            addrs.extend(old.addrs.into_iter().filter(|a| *a != addr).take(7));
            entry.alias = entry.alias.or(old.entry.alias);
            mac = old.mac;
        }
        let alias = entry.alias.clone();
        self.records.insert(
            entry.fingerprint.clone(),
            KnownHost {
                primary_addr: addr,
                entry,
                addrs,
                mac,
            },
        );
        if alias.is_some() {
            self.set_alias(addr, alias)?;
        }
        Ok(())
    }
    pub fn save(&self) -> Result<()> {
        anyhow::ensure!(
            !self.path.as_os_str().is_empty(),
            "missing known_hosts path"
        );
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_private_dir(parent)?;
        }
        let mut buf = String::from("# LocalDesk TOFU known_hosts v2\n");
        for h in self.records.values() {
            let e = &h.entry;
            validate_pairing_token(&e.token)?;
            buf.push_str(&format!(
                "v2 {} {} {}",
                e.fingerprint, h.primary_addr, e.token
            ));
            if let Some(alias) = &e.alias {
                validate_host_alias(alias)?;
                buf.push_str(&format!(" alias={alias}"));
            }
            if h.addrs.len() > 1 {
                buf.push_str(&format!(
                    " addrs={}",
                    h.addrs[1..]
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            if let Some(mac) = &h.mac {
                buf.push_str(&format!(" mac={mac}"));
            }
            buf.push('\n');
        }
        write_private_file(&self.path, buf.as_bytes(), true)
    }
}

/// Fingerprint a stored DER certificate without loading the private key.
pub fn certificate_fingerprint(der: &[u8]) -> String {
    hex_encode(&Sha256::digest(der))
}

pub fn generate_pairing_token() -> String {
    random_pairing_token()
}

fn random_pairing_token() -> String {
    let token_num: u32 = rand::thread_rng().gen_range(0..1_000_000);
    format!("{token_num:06}")
}

pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("create config directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
    }
    Ok(())
}

pub fn write_private_file(path: &Path, bytes: &[u8], secret: bool) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("localdesk");
    let nonce: u32 = rand::thread_rng().gen();
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nonce:08x}", std::process::id()));

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if secret { 0o600 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = secret;

    let write_res = (|| -> Result<()> {
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("create temp file {}", tmp_path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write temp file {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync temp file {}", tmp_path.display()))?;
        drop(file);
        fs::rename(&tmp_path, path)
            .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Host metadata advertised in `ControlMsg::Welcome`.
#[derive(Debug, Clone)]
pub struct HostInfo {
    pub host_name: String,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
    pub encoder_name: String,
    pub chroma: ChromaFormat,
}

#[derive(Debug)]
enum CertVerifyMode {
    Pinned([u8; 32]),
    Tofu(Arc<Mutex<Option<String>>>),
}

/// Custom TLS verifier supporting both pinned SHA-256 fingerprints and Trust-On-First-Use.
#[derive(Debug)]
struct LocalDeskCertVerifier {
    // Quinn flattens verifier errors into transport errors. Preserve the
    // verification outcome on this connection without parsing TLS diagnostics.
    certificate_failed: AtomicBool,
    mode: CertVerifyMode,
    supported_algs: WebPkiSupportedAlgorithms,
}

impl LocalDeskCertVerifier {
    fn new(mode: CertVerifyMode) -> Self {
        Self {
            mode,
            certificate_failed: AtomicBool::new(false),
            supported_algs: ring_crypto_provider().signature_verification_algorithms,
        }
    }

    fn pinned(fingerprint_hex: &str) -> Result<Self> {
        Ok(Self::new(CertVerifyMode::Pinned(hex_decode_32(
            fingerprint_hex,
        )?)))
    }

    fn tofu() -> Self {
        Self::new(CertVerifyMode::Tofu(Arc::new(Mutex::new(None))))
    }

    fn observed_fingerprint(&self) -> Option<String> {
        match &self.mode {
            CertVerifyMode::Tofu(obs) => obs.lock().ok().and_then(|g| g.clone()),
            CertVerifyMode::Pinned(_) => None,
        }
    }
}

impl ServerCertVerifier for LocalDeskCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        let actual = Sha256::digest(end_entity.as_ref());
        match &self.mode {
            CertVerifyMode::Pinned(expected) => {
                if actual.as_slice() == expected {
                    Ok(ServerCertVerified::assertion())
                } else {
                    self.certificate_failed.store(true, Ordering::Release);
                    Err(TlsError::General(
                        "host certificate SHA-256 fingerprint mismatch".to_string(),
                    ))
                }
            }
            CertVerifyMode::Tofu(obs) => {
                if let Ok(mut guard) = obs.lock() {
                    *guard = Some(hex_encode(&actual));
                }
                Ok(ServerCertVerified::assertion())
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
            .inspect_err(|_| self.certificate_failed.store(true, Ordering::Release))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
            .inspect_err(|_| self.certificate_failed.store(true, Ordering::Release))
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

/// Sends encoded video frames over per-frame unidirectional QUIC streams.
#[derive(Clone)]
pub struct VideoSender {
    conn: quinn::Connection,
}

impl VideoSender {
    /// Stamps `send_us = unix_now_us()`, opens a unidirectional QUIC stream,
    /// writes the framed `VideoFrameHeader` followed by the raw payload bytes,
    /// and finishes the stream.
    pub async fn send_video_frame(&self, packet: &EncodedPacket) -> Result<()> {
        self.send_video_frame_until(packet, std::future::pending())
            .await?
            .context("peer stopped video frame")?;
        Ok(())
    }

    /// Return the actual stream index, or None on peer cancellation or a
    /// superseded delta. After None, resume only at an independent picture.
    /// Dropping a partial write alone would finish and retransmit its prefix.
    pub async fn send_video_frame_until(
        &self,
        packet: &EncodedPacket,
        superseded: impl std::future::Future<Output = ()> + Send,
    ) -> Result<Option<u64>> {
        let mut header = packet.header;
        header.timestamps.send_us = unix_now_us();
        header.payload_len = u32::try_from(packet.payload.len())
            .context("video payload length exceeds u32")?;
        if (header.payload_len as usize) > MAX_VIDEO_PAYLOAD_LEN {
            bail!(
                "video payload {} exceeds maximum {}",
                header.payload_len,
                MAX_VIDEO_PAYLOAD_LEN
            );
        }

        let header_bytes = encode_video_header_fixed(&header);

        let delta = !header.is_keyframe;
        let mut superseded = std::pin::pin!(superseded);
        let mut send = tokio::select! {
            biased;
            result = self.conn.open_uni() => result.context("open unidirectional video stream")?,
            _ = &mut superseded, if delta => return Ok(None),
        };
        if packet.header.is_keyframe {
            let _ = send.set_priority(2);
        }
        let mut chunks = [
            Bytes::copy_from_slice(&header_bytes),
            packet.payload.clone(),
        ];
        tokio::select! {
            biased;
            result = send.write_all_chunks(&mut chunks) => match result {
                Err(quinn::WriteError::Stopped(_)) => return Ok(None),
                result => result.context("write video frame chunks")?,
            },
            _ = &mut superseded, if delta => {
                let _ = send.reset(quinn::VarInt::from_u32(0));
                return Ok(None);
            }
        }
        send.finish().context("finish video stream")?;
        Ok(Some(send.id().index()))
    }
}

/// Receives encoded video frames from unidirectional QUIC streams.
#[derive(Clone)]
pub struct VideoReceiver {
    conn: quinn::Connection,
}

async fn read_exact_bounded(
    recv: &mut quinn::RecvStream,
    target_len: usize,
) -> Result<Vec<u8>, quinn::ReadExactError> {
    const INITIAL_ALLOC_CAP: usize = 256 * 1024;
    if target_len <= INITIAL_ALLOC_CAP {
        let mut buf = vec![0u8; target_len];
        recv.read_exact(&mut buf).await?;
        return Ok(buf);
    }
    let mut out = Vec::with_capacity(INITIAL_ALLOC_CAP);
    let mut scratch = [0u8; 64 * 1024];
    while out.len() < target_len {
        let want = (target_len - out.len()).min(scratch.len());
        let n = recv
            .read(&mut scratch[..want])
            .await?
            .ok_or(quinn::ReadExactError::FinishedEarly(out.len()))?;
        out.extend_from_slice(&scratch[..n]);
    }
    Ok(out)
}

/// Accepted unidirectional QUIC video stream awaiting header + payload read.
pub struct IncomingVideoStream {
    recv: quinn::RecvStream,
}

impl IncomingVideoStream {
    /// Returns the numeric QUIC stream ID (monotonically increasing in `open_uni()` order).
    pub fn stream_id(&self) -> u64 {
        u64::from(self.recv.id())
    }

    /// Returns the contiguous 0-based QUIC stream index for server-initiated uni streams.
    pub fn stream_index(&self) -> u64 {
        self.recv.id().index()
    }

    /// Reads the framed video header and payload, stamping `recv_us = unix_now_us()`.
    pub async fn read_frame(&mut self) -> Result<EncodedPacket> {
        VideoReceiver::read_video_stream(&mut self.recv).await
    }

    /// Sends QUIC `STOP_SENDING(code)` to cancel a superseded video stream.
    pub fn stop(&mut self, code: u32) {
        let _ = self.recv.stop(quinn::VarInt::from_u32(code));
    }
}

impl VideoReceiver {
    /// A connection shutdown terminates every reader and cannot be repaired by an IDR.
    pub fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }

    /// Accepts the next incoming unidirectional video stream without reading its body.
    pub async fn accept_video_stream(&self) -> Result<IncomingVideoStream> {
        let recv = self
            .conn
            .accept_uni()
            .await
            .context("accept unidirectional video stream")?;
        Ok(IncomingVideoStream { recv })
    }

    /// Reads the framed header and payload from an accepted unidirectional video stream,
    /// stamping `recv_us = unix_now_us()` upon completion.
    pub(crate) async fn read_video_stream(recv: &mut quinn::RecvStream) -> Result<EncodedPacket> {
        let mut len_buf = [0u8; 4];
        recv.read_exact(&mut len_buf)
            .await
            .context("read video header length")?;
        let header_len = u32::from_le_bytes(len_buf) as usize;
        if header_len > MAX_CONTROL_MSG_LEN {
            bail!(
                "video header length {header_len} exceeds maximum {MAX_CONTROL_MSG_LEN}"
            );
        }

        let mut header = if header_len == VIDEO_FRAME_HEADER_FRAMED_LEN - 4 {
            let mut body = [0u8; VIDEO_FRAME_HEADER_FRAMED_LEN - 4];
            recv.read_exact(&mut body)
                .await
                .context("read video frame header")?;
            decode_video_header_body(&body).context("decode video frame header")?
        } else {
            let mut header_buf = vec![0u8; 4 + header_len];
            header_buf[..4].copy_from_slice(&len_buf);
            recv.read_exact(&mut header_buf[4..])
                .await
                .context("read video frame header")?;
            decode_framed(&header_buf, MAX_CONTROL_MSG_LEN).context("decode video frame header")?
        };
        let payload_len = header.payload_len as usize;
        if payload_len > MAX_VIDEO_PAYLOAD_LEN {
            bail!(
                "video payload length {payload_len} exceeds maximum {MAX_VIDEO_PAYLOAD_LEN}"
            );
        }

        let payload = read_exact_bounded(recv, payload_len)
            .await
            .context("read video frame payload")?;

        header.timestamps.recv_us = unix_now_us();

        Ok(EncodedPacket {
            header,
            payload: Bytes::from(payload),
        })
    }

    /// Accepts the next unidirectional video stream, reads the framed header
    /// and payload, and stamps `recv_us = unix_now_us()`.
    pub async fn recv_video_frame(&self) -> Result<EncodedPacket> {
        let mut incoming = self.accept_video_stream().await?;
        incoming.read_frame().await
    }
}

/// Reliable control message writer backed by the session's control stream.
pub struct ControlSender {
    protocol: NegotiatedProtocol,
    send: quinn::SendStream,
}

impl ControlSender {
    pub async fn send_control(&mut self, msg: &ControlMsg) -> Result<()> {
        self.protocol.check(msg)?;
        let framed = encode_framed(msg, MAX_CONTROL_MSG_LEN).context("encode control message")?;
        self.send
            .write_all(&framed)
            .await
            .context("write control message")?;
        Ok(())
    }
}

/// Reliable control message reader backed by the session's control stream.
pub struct ControlReceiver {
    recv: quinn::RecvStream,
}

impl ControlReceiver {
    pub async fn recv_control(&mut self) -> Result<ControlMsg> {
        let mut len_buf = [0u8; 4];
        self.recv
            .read_exact(&mut len_buf)
            .await
            .context("read control message length")?;
        let msg_len = u32::from_le_bytes(len_buf) as usize;
        if msg_len > MAX_CONTROL_MSG_LEN {
            return Err(localdesk_proto::ProtoError::FrameTooLarge {
                len: msg_len,
                max_len: MAX_CONTROL_MSG_LEN,
            })
            .context("read control message length");
        }

        let mut buf = vec![0u8; 4 + msg_len];
        buf[..4].copy_from_slice(&len_buf);
        self.recv
            .read_exact(&mut buf[4..])
            .await
            .context("read control message payload")?;
        decode_framed(&buf, MAX_CONTROL_MSG_LEN).context("decode control message")
    }
}

/// Out-of-band bulk payload exchanged over dedicated low-priority bidirectional QUIC streams.
#[derive(Clone, PartialEq, Eq)]
pub enum BulkMessage {
    ClipboardImagePng(Vec<u8>),
}

impl std::fmt::Debug for BulkMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClipboardImagePng(png) => f
                .debug_struct("ClipboardImagePng")
                .field("bytes", &png.len())
                .finish(),
        }
    }
}

/// Sends out-of-band bulk payloads on dedicated low-priority bidirectional QUIC streams.
#[derive(Clone)]
pub struct BulkSender {
    conn: quinn::Connection,
}

impl BulkSender {
    pub async fn send_bulk(&self, msg: &BulkMessage) -> Result<()> {
        let (kind, payload) = match msg {
            BulkMessage::ClipboardImagePng(png) => {
                if !is_valid_png_header(png) {
                    bail!(
                        "invalid or oversized PNG clipboard payload ({} bytes)",
                        png.len()
                    );
                }
                (BULK_KIND_CLIPBOARD_IMAGE_PNG, png.as_slice())
            }
        };
        let payload_len =
            u32::try_from(payload.len()).context("bulk payload length exceeds u32")?;
        let mut header = [0u8; 9];
        header[..4].copy_from_slice(&BULK_MAGIC);
        header[4] = kind;
        header[5..9].copy_from_slice(&payload_len.to_le_bytes());

        tokio::time::timeout(BULK_STREAM_TIMEOUT, async {
            let (mut send, _recv) = self
                .conn
                .open_bi()
                .await
                .context("open bulk bidirectional stream")?;
            let _ = send.set_priority(-10);
            send.write_all(&header)
                .await
                .context("write bulk stream header")?;
            send.write_all(payload)
                .await
                .context("write bulk stream payload")?;
            send.finish().context("finish bulk stream")?;
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("bulk send timed out")??;
        Ok(())
    }
}

/// Only a stream-local error leaves the connection usable for another transfer.
#[derive(Debug, thiserror::Error)]
pub enum BulkReceiveError {
    #[error("bulk session ended")]
    Closed,
    #[error("bulk connection failed: {0}")]
    Connection(#[source] quinn::ConnectionError),
    #[error("bulk stream failed: {0:#}")]
    Stream(#[source] anyhow::Error),
}

impl From<quinn::ConnectionError> for BulkReceiveError {
    fn from(err: quinn::ConnectionError) -> Self {
        use quinn::ConnectionError::*;
        match err {
            LocallyClosed => Self::Closed,
            ApplicationClosed(ref close)
                if close.error_code == CLOSE_CODE_NORMAL.into()
                    || close.error_code == CLOSE_CODE_EVICTED_TAKEOVER.into() =>
            {
                Self::Closed
            }
            ConnectionClosed(ref close)
                if close.error_code == quinn::TransportErrorCode::NO_ERROR =>
            {
                Self::Closed
            }
            _ => Self::Connection(err),
        }
    }
}

impl From<quinn::ReadExactError> for BulkReceiveError {
    fn from(err: quinn::ReadExactError) -> Self {
        match err {
            quinn::ReadExactError::ReadError(quinn::ReadError::ConnectionLost(cause)) => {
                cause.into()
            }
            other => Self::Stream(other.into()),
        }
    }
}

fn bulk_payload_len(header: [u8; 9]) -> Result<usize> {
    if header[..4] != BULK_MAGIC {
        bail!("invalid bulk stream magic");
    }
    let kind = header[4];
    if kind != BULK_KIND_CLIPBOARD_IMAGE_PNG {
        bail!("unsupported bulk stream message kind {kind}");
    }
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if !(1..=MAX_CLIPBOARD_IMAGE_BYTES).contains(&len) {
        bail!("bulk payload length {len} out of bounds (1..={MAX_CLIPBOARD_IMAGE_BYTES})");
    }
    Ok(len)
}

async fn read_bulk(recv: &mut quinn::RecvStream) -> Result<BulkMessage, BulkReceiveError> {
    let mut header = [0u8; 9];
    recv.read_exact(&mut header).await?;
    let len = bulk_payload_len(header).map_err(BulkReceiveError::Stream)?;
    let payload = read_exact_bounded(recv, len).await?;
    if !is_valid_png_header(&payload) {
        return Err(BulkReceiveError::Stream(anyhow!(
            "bulk clipboard image missing PNG signature"
        )));
    }
    Ok(BulkMessage::ClipboardImagePng(payload))
}

/// Receives out-of-band bulk payloads on dedicated bidirectional QUIC streams.
#[derive(Clone)]
pub struct BulkReceiver {
    conn: quinn::Connection,
}

impl BulkReceiver {
    pub async fn recv_bulk(&self) -> Result<BulkMessage, BulkReceiveError> {
        let (mut send, mut recv) = self.conn.accept_bi().await?;
        let result = tokio::time::timeout(BULK_STREAM_TIMEOUT, read_bulk(&mut recv))
            .await
            .unwrap_or_else(|_| Err(BulkReceiveError::Stream(anyhow!("bulk receive timed out"))));
        if result.is_err() {
            let _ = recv.stop(0u32.into());
        }
        let _ = send.finish();
        result
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerProtocol {
    V1,
    V3 { datagrams: bool },
}

impl EndpointSettings {
    fn pointer_protocol(self, conn: &quinn::Connection) -> PointerProtocol {
        if NegotiatedProtocol::from_connection(conn) == NegotiatedProtocol::V1 {
            return PointerProtocol::V1;
        }
        // Quinn can report the peer's maximum even when the local endpoint disabled datagrams.
        let datagrams = self.datagrams
            && conn
                .max_datagram_size()
                .is_some_and(|sz| sz >= DATAGRAM_MAX_WIRE_LEN);
        PointerProtocol::V3 { datagrams }
    }
}

fn send_datagram(conn: &quinn::Connection, msg: DatagramMsg) -> Result<()> {
    let (buf, len) = encode_datagram(msg);
    conn.send_datagram(Bytes::copy_from_slice(&buf[..len]))
        .context("send unreliable QUIC datagram")
}

struct SentMotion {
    movement: PointerMove,
    echoed: bool,
}

struct PointerStream {
    epoch: u32,
    datagrams: Option<quinn::Connection>,
    last_motion: Option<SentMotion>,
}

impl PointerStream {
    fn next_motion(&self, x: f32, y: f32) -> PointerMove {
        PointerMove {
            epoch: self.epoch,
            seq: self
                .last_motion
                .as_ref()
                .map_or(0, |last| last.movement.seq.wrapping_add(1)),
            x,
            y,
        }
    }

    fn try_send_motion(&mut self, x: f32, y: f32) -> Option<PointerMove> {
        let conn = self.datagrams.as_ref()?;
        let movement = self.next_motion(x, y);
        send_datagram(conn, DatagramMsg::MouseMoveAbs(movement)).ok()?;
        self.last_motion = Some(SentMotion {
            movement,
            echoed: false,
        });
        Some(movement)
    }
}

/// One owner sequences reliable commands, movements and fallback writes in
/// submission order. A retry retains both numbers of the original datagram.
pub struct ClientControlSender {
    reliable: ControlSender,
    pointer: Option<PointerStream>,
}

impl ClientControlSender {
    fn new(reliable: ControlSender, conn: &quinn::Connection, settings: EndpointSettings) -> Self {
        let pointer = match settings.pointer_protocol(conn) {
            PointerProtocol::V1 => None,
            PointerProtocol::V3 { datagrams } => Some(PointerStream {
                epoch: 0,
                datagrams: datagrams.then(|| conn.clone()),
                last_motion: None,
            }),
        };
        Self { reliable, pointer }
    }

    pub async fn send_control(&mut self, msg: &ControlMsg) -> Result<()> {
        self.reliable.protocol.check(msg)?;
        match msg {
            ControlMsg::Pointer { .. } => bail!("use send_pointer to assign the session epoch"),
            ControlMsg::Input(event) => {
                if let Some(command) = PointerCommand::from_input(event) {
                    return self.send_pointer(command).await;
                }
            }
            _ => {}
        }
        self.reliable.send_control(msg).await
    }

    pub async fn send_pointer(&mut self, command: PointerCommand) -> Result<()> {
        self.write_pointer(command, None).await
    }

    /// A drag sample still in the Viewer coalescer belongs to the outgoing
    /// epoch. Carry it on the action itself without racing another datagram.
    pub async fn send_pointer_action(
        &mut self,
        action: PointerAction,
        position: Option<(f32, f32)>,
        pending_drag: Option<(f32, f32)>,
    ) -> Result<()> {
        self.write_pointer(PointerCommand::Action { position, action }, pending_drag)
            .await
    }

    async fn write_pointer(
        &mut self,
        command: PointerCommand,
        pending_drag: Option<(f32, f32)>,
    ) -> Result<()> {
        if let Some(stream) = &mut self.pointer {
            let epoch = stream.epoch.wrapping_add(1);
            let previous = match command {
                PointerCommand::Action { .. } => pending_drag
                    .map(|(x, y)| stream.next_motion(x, y))
                    .or_else(|| stream.last_motion.as_ref().map(|last| last.movement)),
                PointerCommand::Move { .. } | PointerCommand::ReleaseAll => None,
            };
            self.reliable
                .send_control(&ControlMsg::Pointer {
                    epoch,
                    command,
                    previous,
                })
                .await?;
            stream.epoch = epoch;
            stream.last_motion = None;
            return Ok(());
        }

        let (position, event) = command.into_events();
        for (x, y) in pending_drag.into_iter().chain(position) {
            self.reliable
                .send_control(&ControlMsg::Input(
                    localdesk_proto::InputEvent::MouseMoveAbs { x, y },
                ))
                .await?;
        }
        self.reliable.send_control(&ControlMsg::Input(event)).await
    }

    /// A reliable fallback is itself a barrier for older in-flight movements.
    pub async fn send_mouse_move(&mut self, x: f32, y: f32) -> Result<Option<PointerMove>> {
        let sent = self.pointer.as_mut().and_then(|p| p.try_send_motion(x, y));
        if sent.is_none() {
            self.send_pointer(PointerCommand::Move { x, y }).await?;
        }
        Ok(sent)
    }

    /// Only the last successfully sent datagram can be echoed, at most once.
    pub fn resend_mouse_move(&mut self) -> Result<bool> {
        let Some(stream) = &mut self.pointer else {
            return Ok(false);
        };
        let (Some(conn), Some(last)) = (&stream.datagrams, &mut stream.last_motion) else {
            return Ok(false);
        };
        if last.echoed {
            return Ok(false);
        }
        last.echoed = true;
        send_datagram(conn, DatagramMsg::MouseMoveAbs(last.movement))?;
        Ok(true)
    }
}

#[derive(Clone)]
pub struct DatagramSender {
    conn: quinn::Connection,
    next_seq: Arc<AtomicU32>,
}

impl DatagramSender {
    pub fn send_cursor_pos(&self, x: f32, y: f32, visible: bool) -> Result<u32> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        send_datagram(&self.conn, DatagramMsg::CursorPos { seq, x, y, visible })?;
        Ok(seq)
    }

    pub fn resend_cursor_pos(&self, seq: u32, x: f32, y: f32, visible: bool) -> Result<()> {
        send_datagram(&self.conn, DatagramMsg::CursorPos { seq, x, y, visible })
    }
}

/// Unreliable QUIC datagram receiver for ephemeral cursor position and motion updates.
#[derive(Clone)]
pub struct DatagramReceiver {
    conn: quinn::Connection,
}

impl DatagramReceiver {
    pub async fn recv_datagram(&self) -> Result<DatagramMsg> {
        loop {
            let raw = self
                .conn
                .read_datagram()
                .await
                .context("receive unreliable QUIC datagram")?;
            if let Some(msg) = decode_datagram(&raw) {
                return Ok(msg);
            }
        }
    }
}

/// Point-in-time or interval-delta QUIC transport path and UDP byte counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct QuicStatsSnapshot {
    pub rtt_us: u64,
    pub min_rtt_us: u64,
    pub lost_packets: u64,
    pub lost_bytes: u64,
    pub sent_packets: u64,
    pub congestion_events: u64,
    pub udp_tx_bytes: u64,
    pub udp_rx_bytes: u64,
}

impl QuicStatsSnapshot {
    pub fn from_conn(conn: &quinn::Connection) -> Self {
        let s = conn.stats();
        Self {
            rtt_us: s.path.rtt.as_micros().min(u128::from(u64::MAX)) as u64,
            min_rtt_us: s.path.min_rtt.as_micros().min(u128::from(u64::MAX)) as u64,
            lost_packets: s.path.lost_packets,
            lost_bytes: s.path.lost_bytes,
            sent_packets: s.path.sent_packets,
            congestion_events: s.path.congestion_events,
            udp_tx_bytes: s.udp_tx.bytes,
            udp_rx_bytes: s.udp_rx.bytes,
        }
    }

    pub fn delta_since(&self, prev: &Self) -> Self {
        Self {
            rtt_us: self.rtt_us,
            min_rtt_us: self.min_rtt_us,
            lost_packets: self.lost_packets.saturating_sub(prev.lost_packets),
            lost_bytes: self.lost_bytes.saturating_sub(prev.lost_bytes),
            sent_packets: self.sent_packets.saturating_sub(prev.sent_packets),
            congestion_events: self.congestion_events.saturating_sub(prev.congestion_events),
            udp_tx_bytes: self.udp_tx_bytes.saturating_sub(prev.udp_tx_bytes),
            udp_rx_bytes: self.udp_rx_bytes.saturating_sub(prev.udp_rx_bytes),
        }
    }
}

/// Application close codes exchanged over QUIC `CONNECTION_CLOSE` frames.
pub const CLOSE_CODE_NORMAL: u32 = 0;
pub const CLOSE_CODE_AUTH_REJECTED: u32 = 1;
pub const CLOSE_CODE_PROTOCOL_ERROR: u32 = 2;
pub const CLOSE_CODE_EVICTED_TAKEOVER: u32 = 3;

/// Semantic classification of how an established QUIC session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectKind {
    LocalClose,
    EvictedByTakeover,
    AuthRejected,
    ProtocolError,
    KnownHostStore,
    Recoverable(String),
}

impl DisconnectKind {
    /// Returns `true` only when the disconnect is transient/recoverable (e.g. network drop or
    /// host restart) and safe for the Viewer to auto-reconnect without fighting another client or
    /// retrying rejected credentials.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Recoverable(_))
    }
}

/// Maps Quinn's `ConnectionError` close reason into [`DisconnectKind`].
pub fn classify_close_reason(reason: Option<quinn::ConnectionError>) -> DisconnectKind {
    match reason {
        Some(quinn::ConnectionError::LocallyClosed) => DisconnectKind::LocalClose,
        Some(quinn::ConnectionError::ApplicationClosed(ac)) => {
            match ac.error_code.into_inner() as u32 {
                CLOSE_CODE_AUTH_REJECTED => DisconnectKind::AuthRejected,
                CLOSE_CODE_PROTOCOL_ERROR => DisconnectKind::ProtocolError,
                CLOSE_CODE_EVICTED_TAKEOVER => DisconnectKind::EvictedByTakeover,
                CLOSE_CODE_NORMAL => {
                    let msg = String::from_utf8_lossy(&ac.reason).trim().to_string();
                    DisconnectKind::Recoverable(if msg.is_empty() {
                        "host closed".to_string()
                    } else {
                        msg
                    })
                }
                code => DisconnectKind::Recoverable(format!("application closed ({code})")),
            }
        }
        Some(other) => DisconnectKind::Recoverable(other.to_string()),
        None => DisconnectKind::Recoverable("connection closed".to_string()),
    }
}

/// Lightweight handle for terminating or inspecting a QUIC session from outside its I/O task.
#[derive(Clone)]
pub struct SessionHandle {
    conn: quinn::Connection,
}

impl SessionHandle {
    pub fn close(&self, code: u32, reason: &[u8]) {
        self.conn.close(code.into(), reason);
    }

    pub fn disconnect_kind(&self) -> DisconnectKind {
        classify_close_reason(self.conn.close_reason())
    }

    pub fn stats(&self) -> QuicStatsSnapshot {
        QuicStatsSnapshot::from_conn(&self.conn)
    }

    pub fn remote_address(&self) -> SocketAddr {
        self.conn.remote_address()
    }
}

/// Authenticated QUIC session on the Host (screen-sharing) side.
pub struct HostSession {
    pub require_inline_headers: bool,
    pub negotiated_video: NegotiatedVideo,
    pub client_name: String,
    pointer_protocol: PointerProtocol,
    next_cursor_seq: Arc<AtomicU32>,
    pub video: VideoSender,
    pub control_tx: ControlSender,
    pub control_rx: ControlReceiver,
    pub conn: quinn::Connection,
}

impl HostSession {
    pub fn resolution_match_enabled(&self) -> bool {
        matches!(self.control_tx.protocol, NegotiatedProtocol::V4 | NegotiatedProtocol::V5)
    }

    pub fn handle(&self) -> SessionHandle {
        SessionHandle {
            conn: self.conn.clone(),
        }
    }

    pub fn bulk_sender(&self) -> BulkSender {
        BulkSender {
            conn: self.conn.clone(),
        }
    }

    pub fn bulk_receiver(&self) -> BulkReceiver {
        BulkReceiver {
            conn: self.conn.clone(),
        }
    }

    pub fn ordered_pointer_enabled(&self) -> bool {
        matches!(self.pointer_protocol, PointerProtocol::V3 { .. })
    }

    pub fn datagrams_enabled(&self) -> bool {
        matches!(
            self.pointer_protocol,
            PointerProtocol::V3 { datagrams: true }
        )
    }

    pub fn datagram_sender(&self) -> Option<DatagramSender> {
        self.datagrams_enabled().then(|| DatagramSender {
            conn: self.conn.clone(),
            next_seq: Arc::clone(&self.next_cursor_seq),
        })
    }

    pub fn datagram_receiver(&self) -> Option<DatagramReceiver> {
        self.datagrams_enabled().then(|| DatagramReceiver {
            conn: self.conn.clone(),
        })
    }

    pub fn stats(&self) -> QuicStatsSnapshot {
        QuicStatsSnapshot::from_conn(&self.conn)
    }

    pub fn close(&self, reason: &str) {
        self.conn.close(CLOSE_CODE_NORMAL.into(), reason.as_bytes());
    }
}

/// Authenticated QUIC session on the Viewer (controlling) side.
pub struct ClientSession {
    pub video: VideoReceiver,
    pub control_tx: ClientControlSender,
    pub control_rx: ControlReceiver,
    pub conn: quinn::Connection,
}

impl ClientSession {
    pub fn ordered_pointer_enabled(&self) -> bool {
        self.control_tx.pointer.is_some()
    }

    pub fn resolution_match_enabled(&self) -> bool {
        matches!(self.control_tx.reliable.protocol, NegotiatedProtocol::V4 | NegotiatedProtocol::V5)
    }

    pub fn handle(&self) -> SessionHandle {
        SessionHandle {
            conn: self.conn.clone(),
        }
    }

    pub fn bulk_sender(&self) -> BulkSender {
        BulkSender {
            conn: self.conn.clone(),
        }
    }

    pub fn bulk_receiver(&self) -> BulkReceiver {
        BulkReceiver {
            conn: self.conn.clone(),
        }
    }

    pub fn datagrams_enabled(&self) -> bool {
        self.control_tx
            .pointer
            .as_ref()
            .is_some_and(|p| p.datagrams.is_some())
    }

    pub fn datagram_receiver(&self) -> Option<DatagramReceiver> {
        self.datagrams_enabled().then(|| DatagramReceiver {
            conn: self.conn.clone(),
        })
    }

    pub fn stats(&self) -> QuicStatsSnapshot {
        QuicStatsSnapshot::from_conn(&self.conn)
    }

    pub fn close(&self, reason: &str) {
        self.conn.close(CLOSE_CODE_NORMAL.into(), reason.as_bytes());
    }
}

const QUIC_UDP_SOCKET_BUFFER_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
struct UdpSocketBufferInfo {
    requested: usize,
    recv_actual: Option<usize>,
    send_actual: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
enum EndpointRole {
    Host,
    Client,
}

fn bind_quic_udp(
    addr: SocketAddr,
    role: EndpointRole,
) -> std::io::Result<(std::net::UdpSocket, UdpSocketBufferInfo)> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = match role {
        EndpointRole::Host => Socket::from(std::net::UdpSocket::bind(addr)?),
        EndpointRole::Client => {
            let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
            if addr.is_ipv6() {
                if let Err(error) = socket.set_only_v6(false) {
                    tracing::debug!(%error, "unable to make QUIC client socket dual-stack");
                }
            }
            socket.bind(&addr.into())?;
            socket
        }
    };
    let requested = QUIC_UDP_SOCKET_BUFFER_BYTES;
    let tune = |direction: &str, set: std::io::Result<()>, get: std::io::Result<usize>| {
        if let Err(error) = set {
            tracing::warn!(?role, direction, requested, %error, "cannot set QUIC UDP buffer");
        }
        match get {
            Ok(actual) => {
                if actual < requested {
                    tracing::warn!(?role, direction, requested, actual, "QUIC UDP buffer capped");
                }
                Some(actual)
            }
            Err(error) => {
                tracing::warn!(?role, direction, %error, "cannot read QUIC UDP buffer");
                None
            }
        }
    };
    let info = UdpSocketBufferInfo {
        requested,
        recv_actual: tune("recv", socket.set_recv_buffer_size(requested), socket.recv_buffer_size()),
        send_actual: tune("send", socket.set_send_buffer_size(requested), socket.send_buffer_size()),
    };
    socket.set_nonblocking(true)?;
    Ok((socket.into(), info))
}

fn quic_endpoint(addr: SocketAddr, server: Option<quinn::ServerConfig>) -> Result<quinn::Endpoint> {
    let role = if server.is_some() { EndpointRole::Host } else { EndpointRole::Client };
    let (socket, UdpSocketBufferInfo { requested, recv_actual, send_actual }) =
        bind_quic_udp(addr, role)?;
    match role {
        EndpointRole::Host => tracing::info!(%addr, requested, ?recv_actual, ?send_actual, "QUIC host UDP buffers"),
        EndpointRole::Client => tracing::debug!(%addr, requested, ?recv_actual, ?send_actual, "QUIC client UDP buffers"),
    }
    let runtime = quinn::default_runtime().context("no async runtime found")?;
    Ok(quinn::Endpoint::new(quinn::EndpointConfig::default(), server, socket, runtime)?)
}


/// Single-use admission bound to the endpoint which issued it.
pub struct AdmittedIncoming {
    incoming: quinn::Incoming,
    _permit: OwnedSemaphorePermit,
    reject_only: Option<Duration>,
}

struct PairingAuthState {
    token: String,
    limiter: PairingAuthLimiter,
}
impl Drop for PairingAuthState {
    fn drop(&mut self) {
        localdesk_proto::zeroize_volatile_str(&mut self.token);
    }
}

/// QUIC server listening for incoming viewer sessions.
pub struct QuicHost {
    handshake_slots: Arc<Semaphore>,
    auth: Mutex<PairingAuthState>,
    capabilities: HostCapabilities,
    endpoint: quinn::Endpoint,
    settings: EndpointSettings,
    identity: HostIdentity,
    host_info: RwLock<HostInfo>,
}

impl QuicHost {
    pub fn bind(addr: SocketAddr, identity: HostIdentity, host_info: HostInfo) -> Result<Self> {
        Self::bind_with_settings(addr, identity, host_info, EndpointSettings::default())
    }

    pub fn bind_with_capabilities(addr: SocketAddr, identity: HostIdentity, info: HostInfo, capabilities: HostCapabilities) -> Result<Self> {
        let mut host = Self::bind(addr, identity, info)?;
        host.capabilities = capabilities;
        Ok(host)
    }

    fn bind_with_settings(
        addr: SocketAddr,
        identity: HostIdentity,
        host_info: HostInfo,
        settings: EndpointSettings,
    ) -> Result<Self> {
        Self::bind_configured(addr, identity, host_info, settings, AuthLimitConfig::default())
    }

    pub fn bind_with_auth_limit(
        addr: SocketAddr, identity: HostIdentity, host_info: HostInfo, limits: AuthLimitConfig,
    ) -> Result<Self> {
        Self::bind_configured(addr, identity, host_info, EndpointSettings::default(), limits)
    }

    fn bind_configured(
        addr: SocketAddr, identity: HostIdentity, host_info: HostInfo,
        settings: EndpointSettings, limits: AuthLimitConfig,
    ) -> Result<Self> {
        validate_pairing_token(&identity.pairing_token)?;
        if !(1..=Semaphore::MAX_PERMITS).contains(&limits.max_concurrent_handshakes)
            || limits.max_tracked_sources == 0 || limits.source_admission_limit == 0
            || limits.source_failure_limit == 0 || limits.target_failure_limit == 0
            || limits.admission_window.is_zero() || limits.failure_window.is_zero()
            || limits.base_cooldown.is_zero() || limits.base_cooldown > limits.max_cooldown
        {
            bail!("invalid pairing auth limits");
        }
        ensure_crypto_provider();

        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));
        let mut server_crypto = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![identity.cert_der.clone()], key_der)
            .context("build rustls server config")?;
        server_crypto.alpn_protocols = (settings.protocols)();

        let quic_crypto = QuicServerConfig::try_from(server_crypto)
            .context("build quinn server crypto config")?;
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
        server_config.transport_config(transport_config(settings));

        let endpoint = quic_endpoint(addr, Some(server_config))
            .with_context(|| format!("bind QUIC host endpoint on {addr}"))?;

        Ok(Self {
            endpoint,
            settings,
            handshake_slots: Arc::new(Semaphore::new(limits.max_concurrent_handshakes)),
            auth: Mutex::new(PairingAuthState {
                token: identity.pairing_token.clone(),
                limiter: PairingAuthLimiter::new(limits),
            }),
            identity,
            capabilities: HostCapabilities {
                supported_profiles: vec![StreamProfile { codec: host_info.codec, chroma: host_info.chroma }],
                supports_intra_refresh: true, allow_observe_only: false,
            },
            host_info: RwLock::new(host_info),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn current_pairing_token(&self) -> String {
        self.auth.lock().unwrap_or_else(|e| e.into_inner()).token.clone()
    }

    pub fn set_pairing_token(&self, token: String) -> Result<()> {
        validate_pairing_token(&token)?;
        let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        if !constant_time_eq(auth.token.as_bytes(), token.as_bytes()) {
            localdesk_proto::zeroize_volatile_str(&mut auth.token);
            auth.token = token;
            auth.limiter.on_token_rotated();
        }
        Ok(())
    }

    /// Initial identity. Use current_pairing_token for live pairing.
    pub fn identity(&self) -> &HostIdentity {
        &self.identity
    }

    pub fn host_info(&self) -> HostInfo {
        match self.host_info.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Updates advertised stream resolution/codec metadata so newly connecting Viewers
    /// receive current dimensions in `ControlMsg::Welcome`.
    pub fn update_stream_info(
        &self,
        width: u32,
        height: u32,
        codec: VideoCodec,
        chroma: ChromaFormat,
        encoder_name: &str,
    ) {
        let mut guard = match self.host_info.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.width = width;
        guard.height = height;
        guard.codec = codec;
        guard.chroma = chroma;
        guard.encoder_name = encoder_name.to_string();
    }

    pub fn close(&self) {
        self.endpoint.close(CLOSE_CODE_NORMAL.into(), b"host closed");
    }

    pub async fn accept_admitted(&self) -> Option<AdmittedIncoming> {
        loop {
            let incoming = self.endpoint.accept().await?;
            let Ok(permit) = self.handshake_slots.clone().try_acquire_owned() else {
                incoming.refuse();
                tracing::warn!("QUIC handshake slots exhausted");
                continue;
            };
            let ip = incoming.remote_address().ip();
            let now = Instant::now();
            let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            let reject_only = match auth.limiter.admit_connection(ip, now) {
                Ok(()) => None,
                Err(retry_after) => match auth.limiter.reserve_rejection(ip, now) {
                    Some(delay) => Some(delay),
                    None => {
                        incoming.refuse();
                        tracing::warn!(%ip, ?retry_after, "QUIC admission budget exhausted");
                        continue;
                    }
                },
            };
            return Some(AdmittedIncoming { incoming, _permit: permit, reject_only });
        }
    }

    /// Completes QUIC + Hello/Welcome while holding the slot, including on timeout.
    pub async fn complete_handshake(&self, admitted: AdmittedIncoming) -> Result<HostSession> {
        let AdmittedIncoming { incoming, _permit, reject_only } = admitted;
        if !Arc::ptr_eq(_permit.semaphore(), &self.handshake_slots) {
            bail!("incoming connection admitted by a different host");
        }
        tokio::time::timeout(self.settings.handshake_timeout, async move {
            let conn = incoming.await.context("complete QUIC handshake")?;

            let (send, recv) = conn
                .accept_bi()
                .await
                .context("accept control bidirectional stream")?;
            let _ = send.set_priority(10);
            let mut control_tx = ControlSender {
                send,
                protocol: NegotiatedProtocol::from_connection(&conn),
            };
            let mut control_rx = ControlReceiver { recv };

            let v5 = control_tx.protocol == NegotiatedProtocol::V5;
            let (token, client_name, capabilities) = match control_rx.recv_control().await? {
                ControlMsg::HelloV5 { pairing_token, client_name, capabilities } if v5 =>
                    (pairing_token, client_name, Some(capabilities)),
                ControlMsg::Hello { pairing_token, client_name } if !v5 =>
                    (pairing_token, client_name, None),
                _ => {
                    conn.close(CLOSE_CODE_PROTOCOL_ERROR.into(), b"unexpected Hello version");
                    bail!("unexpected Hello version");
                }
            };
            let info = self.host_info();
            let require_inline_headers = capabilities.as_ref().is_some_and(|caps| caps.require_inline_headers);
            let decision = if let Some(retry_after) = reject_only {
                AuthDecision::RateLimited { retry_after }
            } else {
                let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
                auth.limiter.verify_token(conn.remote_address().ip(), Instant::now(), || {
                    constant_time_eq(token.as_bytes(), auth.token.as_bytes())
                })
            };
            let result = match decision {
                AuthDecision::RateLimited { retry_after } => Err(format!(
                    "pairing auth rate limited; retry after {}s", retry_after.as_secs().max(1)
                )),
                AuthDecision::Rejected => Err("invalid pairing token".to_owned()),
                AuthDecision::Accepted => match capabilities {
                    Some(_) if client_name == UNLOCK_CLIENT_NAME => Ok(NegotiatedVideo::Disabled),
                    Some(caps) => negotiate_stream_profile(&self.capabilities, &caps),
                    None => Ok(NegotiatedVideo::Stream {
                        codec: info.codec, chroma: info.chroma,
                        intra_refresh: self.capabilities.supports_intra_refresh,
                    }),
                },
            };
            let negotiated_video = match result {
                Ok(video) => video,
                Err(reason) => {
                    control_tx.send_control(&ControlMsg::Reject { reason: reason.clone() }).await?;
                    control_tx.send.finish()?;
                    // Closing before the ACK can discard the rejection.
                    let _ = control_tx.send.stopped().await;
                    conn.close(CLOSE_CODE_AUTH_REJECTED.into(), reason.as_bytes());
                    bail!("rejected client: {reason}");
                }
            };
            let welcome = if v5 {
                ControlMsg::WelcomeV5 {
                    host_name: info.host_name, width: info.width, height: info.height,
                    video: negotiated_video, encoder_name: info.encoder_name,
                    supported_profiles: self.capabilities.supported_profiles.clone(),
                }
            } else {
                ControlMsg::Welcome {
                    host_name: info.host_name, width: info.width, height: info.height,
                    codec: info.codec, encoder_name: info.encoder_name, chroma: info.chroma,
                }
            };
            control_tx.send_control(&welcome).await.context("send Welcome control message")?;
            Ok(HostSession {
                require_inline_headers, negotiated_video, client_name,
                pointer_protocol: self.settings.pointer_protocol(&conn),
                next_cursor_seq: Arc::new(AtomicU32::new(0)),
                video: VideoSender { conn: conn.clone() },
                control_tx, control_rx, conn,
            })
        })
        .await
        .context("pairing handshake timed out")?
    }

    /// Accepts the next incoming QUIC connection and enforces the pairing-token
    /// handshake (`Hello` -> `Welcome` or `Reject`).
    pub async fn accept(&self) -> Result<HostSession> {
        let incoming = self
            .accept_admitted()
            .await
            .ok_or_else(|| anyhow!("QUIC host endpoint closed"))?;
        self.complete_handshake(incoming).await
    }
}

/// An explicit Reject reply, distinct from TLS, transport and protocol failures.
#[derive(Debug, thiserror::Error)]
#[error("host rejected pairing: {reason}")]
pub struct PairingRejectedError {
    pub reason: String,
}

/// Failure during connection establishment. An explicit Reject retains
/// its own PairingRejectedError so callers can inspect the peer's reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConnectFailure {
    #[error("invalid host fingerprint")]
    Fingerprint,
    #[error("host certificate verification failed")]
    Certificate,
    #[error("invalid pairing handshake response")]
    Protocol,
    #[error("QUIC pairing handshake timed out")]
    Timeout,
    #[error("QUIC transport failure")]
    Transport,
}

impl ConnectFailure {
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Timeout | Self::Transport)
    }
}

/// QUIC client connector for the Viewer.
pub struct QuicClient;

// Preserve the original desktop API while capability-aware consumers see the wire reply.
fn desktop_welcome(reply: ControlMsg) -> ControlMsg {
    match reply {
        ControlMsg::WelcomeV5 { host_name, width, height, video: NegotiatedVideo::Stream {codec,chroma,..}, encoder_name,.. } =>
            ControlMsg::Welcome { host_name, width, height, codec, chroma, encoder_name },
        other => other,
    }
}

impl QuicClient {
    /// Connects to `addr`, pins the host's SHA-256 certificate fingerprint, and
    /// completes the `Hello`/`Welcome` pairing handshake.
    pub async fn connect(
        addr: SocketAddr,
        expected_fingerprint: &str,
        pairing_token: &str,
        client_name: &str,
    ) -> Result<(ClientSession, ControlMsg)> {
        let (session, welcome) = Self::connect_with_capabilities(addr, expected_fingerprint, pairing_token, client_name, ClientCapabilities::desktop()).await?;
        Ok((session, desktop_welcome(welcome)))
    }

    pub async fn connect_with_capabilities(
        addr: SocketAddr,
        expected_fingerprint: &str,
        pairing_token: &str,
        client_name: &str,
        capabilities: ClientCapabilities,
    ) -> Result<(ClientSession, ControlMsg)> {
        ensure_crypto_provider();
        let verifier = Arc::new(
            LocalDeskCertVerifier::pinned(expected_fingerprint)
                .context(ConnectFailure::Fingerprint)?,
        );
        Self::handshake(
            addr,
            verifier,
            pairing_token,
            client_name,
            capabilities,
            EndpointSettings::default(),
        )
        .await
    }

    /// Connects to `addr` without a pre-shared fingerprint (Trust-On-First-Use),
    /// completes pairing-token authentication, and returns the observed SHA-256
    /// certificate fingerprint so the caller can pin it for future connections.
    pub async fn connect_tofu(
        addr: SocketAddr,
        pairing_token: &str,
        client_name: &str,
    ) -> Result<(ClientSession, ControlMsg, String)> {
        let (session, welcome, fp) = Self::connect_tofu_with_capabilities(addr, pairing_token, client_name, ClientCapabilities::desktop()).await?;
        Ok((session, desktop_welcome(welcome), fp))
    }

    pub async fn connect_tofu_with_capabilities(
        addr: SocketAddr,
        pairing_token: &str,
        client_name: &str,
        capabilities: ClientCapabilities,
    ) -> Result<(ClientSession, ControlMsg, String)> {
        ensure_crypto_provider();
        let verifier = Arc::new(LocalDeskCertVerifier::tofu());
        let (session, welcome) = Self::handshake(
            addr,
            Arc::clone(&verifier),
            pairing_token,
            client_name,
            capabilities,
            EndpointSettings::default(),
        )
        .await?;
        let fp = verifier
            .observed_fingerprint()
            .context("TOFU verifier did not observe a host certificate")
            .context(ConnectFailure::Certificate)?;
        Ok((session, welcome, fp))
    }

    #[cfg(test)]
    async fn connect_with_verifier(
        addr: SocketAddr,
        verifier: Arc<LocalDeskCertVerifier>,
        pairing_token: &str,
        client_name: &str,
        settings: EndpointSettings,
    ) -> Result<(ClientSession, ControlMsg)> {
        Self::handshake(addr, verifier, pairing_token, client_name, ClientCapabilities::desktop(), settings).await
    }

    async fn handshake(
        addr: SocketAddr,
        verifier: Arc<LocalDeskCertVerifier>,
        pairing_token: &str,
        client_name: &str,
        capabilities: ClientCapabilities,
        settings: EndpointSettings,
    ) -> Result<(ClientSession, ControlMsg)> {
        let cert_status = Arc::clone(&verifier);
        let outcome = tokio::time::timeout(settings.handshake_timeout, async move {
            let mut client_crypto = rustls::ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth();
            client_crypto.alpn_protocols = (settings.protocols)();

            let quic_crypto = QuicClientConfig::try_from(client_crypto)
                .context("build quinn client crypto config")?;
            let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
            client_config.transport_config(transport_config(settings));

            let bind_addr = match addr {
                SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
            };
            let mut endpoint =
                quic_endpoint(bind_addr, None).context("create QUIC client endpoint")?;
            endpoint.set_default_client_config(client_config);

            let conn = endpoint
                .connect(addr, "localdesk.local")
                .context("start QUIC connect")?
                .await
                .context("QUIC handshake failed")?;

            let (send, recv) = match conn.open_bi().await {
                Ok(streams) => streams,
                Err(err) => {
                    conn.close(CLOSE_CODE_PROTOCOL_ERROR.into(), b"open_bi failed");
                    return Err(err).context("open control bidirectional stream");
                }
            };
            let _ = send.set_priority(10);
            let mut control_tx = ControlSender {
                send,
                protocol: NegotiatedProtocol::from_connection(&conn),
            };
            let mut control_rx = ControlReceiver { recv };

            let v5 = control_tx.protocol == NegotiatedProtocol::V5;
            let hello = if v5 {
                ControlMsg::HelloV5 { pairing_token: pairing_token.into(), client_name: client_name.into(), capabilities: capabilities.clone() }
            } else {
                if capabilities.role == SessionRole::ObserveOnly {
                    conn.close(CLOSE_CODE_PROTOCOL_ERROR.into(), b"observe-only requires v5");
                    return Err(ConnectFailure::Protocol.into());
                }
                ControlMsg::Hello { pairing_token: pairing_token.into(), client_name: client_name.into() }
            };
            if let Err(err) = control_tx.send_control(&hello)
                .await
            {
                conn.close(CLOSE_CODE_PROTOCOL_ERROR.into(), b"send Hello failed");
                return Err(err).context("send Hello control message");
            }

            let reply = match control_rx.recv_control().await {
                Ok(msg) => msg,
                Err(err) => {
                    conn.close(CLOSE_CODE_PROTOCOL_ERROR.into(), b"recv handshake failed");
                    return Err(err).context("receive handshake response");
                }
            };

            match &reply {
                ControlMsg::Welcome {codec,chroma,..} if !v5 && !capabilities.video_disabled &&
                    !capabilities.preferred_profiles.contains(&StreamProfile {codec:*codec,chroma:*chroma}) =>
                    {
                        conn.close(CLOSE_CODE_PROTOCOL_ERROR.into(), b"unsupported legacy video profile");
                        Err(anyhow!("unsupported legacy video profile").context(ConnectFailure::Protocol))
                    },
                ControlMsg::WelcomeV5 {video,..} if v5 && client_name != UNLOCK_CLIENT_NAME && match video {
                    NegotiatedVideo::Disabled => !capabilities.video_disabled,
                    NegotiatedVideo::Stream {codec,chroma,intra_refresh} => capabilities.video_disabled ||
                        (*intra_refresh && !capabilities.allow_intra_refresh) ||
                        !capabilities.preferred_profiles.contains(&StreamProfile {codec:*codec,chroma:*chroma}),
                } => {
                    conn.close(CLOSE_CODE_PROTOCOL_ERROR.into(), b"invalid negotiated video");
                    Err(ConnectFailure::Protocol.into())
                },
                ControlMsg::Welcome { .. } | ControlMsg::WelcomeV5 { .. } if reply.is_v5_only() == v5 => Ok((
                    ClientSession {
                        video: VideoReceiver { conn: conn.clone() },
                        control_tx: ClientControlSender::new(control_tx, &conn, settings),
                        control_rx,
                        conn,
                    },
                    reply,
                )),
                ControlMsg::Reject { reason } => {
                    conn.close(CLOSE_CODE_AUTH_REJECTED.into(), reason.as_bytes());
                    Err(PairingRejectedError { reason: reason.clone() }.into())
                }
                other => {
                    conn.close(CLOSE_CODE_PROTOCOL_ERROR.into(), b"unexpected handshake reply");
                    Err(anyhow!("unexpected handshake response: {other:?}").context(ConnectFailure::Protocol))
                }
            }
        })
        .await
        .context(ConnectFailure::Timeout)?;
        outcome.map_err(|err| {
            if err.is::<PairingRejectedError>() || err.is::<ConnectFailure>() {
                err
            } else if cert_status.certificate_failed.load(Ordering::Acquire) {
                err.context(ConnectFailure::Certificate)
            } else if err.is::<localdesk_proto::ProtoError>() {
                err.context(ConnectFailure::Protocol)
            } else {
                err.context(ConnectFailure::Transport)
            }
        })
    }
}

// Sized to fit 25-30 KiB 1440p frames and startup IDRs without IW10 slow-start stalls,
// while staying well below the 1 MiB connection send_window.
const CUBIC_INITIAL_WINDOW_BYTES: u64 = 64 * 1024;

fn quic_use_bbr_from_env(val: Option<&str>) -> bool {
    matches!(val.map(str::trim), Some(s) if s.eq_ignore_ascii_case("bbr"))
}

fn transport_config(settings: EndpointSettings) -> Arc<quinn::TransportConfig> {
    let mut cfg = quinn::TransportConfig::default();
    // Bound in-flight per-frame unidirectional streams and flow-control windows so
    // sudden congestion cannot build multi-second QUIC stream backlogs.
    cfg.max_concurrent_uni_streams(6u32.into());
    cfg.max_concurrent_bidi_streams(4u32.into());
    cfg.send_window(1_048_576);
    cfg.receive_window((2u32 * 1024 * 1024).into());
    cfg.stream_receive_window((1024u32 * 1024).into());
    cfg.datagram_receive_buffer_size(settings.datagrams.then_some(64 * 1024));
    cfg.datagram_send_buffer_size(64 * 1024);
    cfg.initial_rtt(Duration::from_millis(15));
    // Finish equal-priority frames in order. IDRs still preempt at priority 2.
    cfg.send_fairness(false);
    // ACK every other packet, immediately on reordering, and promptly at frame tails.
    let mut ack_freq = quinn::AckFrequencyConfig::default();
    ack_freq
        .ack_eliciting_threshold(1u32.into())
        .max_ack_delay(Some(Duration::from_millis(2)))
        .reordering_threshold(1u32.into());
    cfg.ack_frequency_config(Some(ack_freq));
    // Default to CUBIC: quinn-proto's experimental BBR triggers Mode::ProbeRtt (200 ms cwnd clamp)
    // at startup and every 10 s, causing severe latency spikes over Wi-Fi; allow opt-in via BBR env.
    if quic_use_bbr_from_env(std::env::var("LOCALDESK_QUIC_CC").ok().as_deref()) {
        cfg.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    } else {
        let mut cubic = quinn::congestion::CubicConfig::default();
        cubic.initial_window(CUBIC_INITIAL_WINDOW_BYTES);
        cfg.congestion_controller_factory(Arc::new(cubic));
    }
    // Both peers negotiate the shorter timeout, including on a mixed-version link.
    let idle_ms = settings
        .max_idle_timeout
        .as_millis()
        .clamp(1, u32::MAX as u128) as u32;
    let idle_timeout = quinn::IdleTimeout::from(quinn::VarInt::from_u32(idle_ms));
    cfg.max_idle_timeout(Some(idle_timeout));
    cfg.keep_alive_interval(Some(settings.keep_alive_interval));
    Arc::new(cfg)
}

fn push_hex(out: &mut String, b: u8, alphabet: &[u8; 16]) {
    out.push(alphabet[(b >> 4) as usize] as char);
    out.push(alphabet[(b & 15) as usize] as char);
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        push_hex(&mut out, b, b"0123456789abcdef");
    }
    out
}

fn hex_decode_32(hex: &str) -> Result<[u8; 32]> {
    let clean: String = hex.chars().filter(|c| *c != ':').collect();
    if clean.len() != 64 {
        bail!(
            "expected 64 hex chars for SHA-256 fingerprint, got {}",
            clean.len()
        );
    }
    let mut out = [0u8; 32];
    for (i, chunk) in clean.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let s = std::str::from_utf8(chunk).context("non-UTF-8 fingerprint")?;
        out[i] = u8::from_str_radix(s, 16).context("invalid hex in SHA-256 fingerprint")?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_proto::{InputEvent, MouseButton};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn check_udp_buffers(addr: SocketAddr) -> Result<()> {
        for role in [EndpointRole::Host, EndpointRole::Client] {
            let (socket, info) = bind_quic_udp(addr, role)?;
            assert_eq!(socket.local_addr()?.ip(), addr.ip());
            assert_ne!(socket.local_addr()?.port(), 0);
            assert!(socket.take_error()?.is_none());
            let socket = socket2::SockRef::from(&socket);
            let recv = socket.recv_buffer_size()?;
            let send = socket.send_buffer_size()?;
            println!("{role:?} {addr} recv={recv} send={send}");
            assert_eq!(info.requested, 4 * 1024 * 1024);
            assert_eq!(info.recv_actual, Some(recv));
            assert_eq!(info.send_actual, Some(send));
            assert!(recv >= 1024 * 1024 && send >= 1024 * 1024);
        }
        Ok(())
    }

    #[test]
    fn quic_udp_socket_tunes_recv_and_send_buffers_ipv4() -> Result<()> {
        check_udp_buffers("127.0.0.1:0".parse()?)
    }

    #[test]
    fn quic_udp_socket_binds_ipv6_loopback() -> Result<()> {
        check_udp_buffers("[::1]:0".parse()?)
    }

    #[test]
    fn quic_transport_config_uses_low_latency_stream_and_ack_settings() {
        // Quinn 0.11 exposes no getters. Inspect the assembled config, including
        // whether the ACK policy was actually attached to the transport.
        let cfg = transport_config(EndpointSettings::default());
        let actual = format!("{cfg:?}");
        assert!(actual.contains("max_idle_timeout: Some(12000)"), "{actual}");
        assert!(actual.contains("keep_alive_interval: Some(3s)"), "{actual}");
        assert!(QUIC_MAX_IDLE_TIMEOUT >= QUIC_KEEP_ALIVE_INTERVAL * 3);
        assert!(QUIC_MAX_IDLE_TIMEOUT <= Duration::from_secs(15));
        assert!(actual.contains("send_fairness: false"), "{actual}");
        let mut expected = quinn::AckFrequencyConfig::default();
        expected
            .ack_eliciting_threshold(1u32.into())
            .max_ack_delay(Some(Duration::from_millis(2)))
            .reordering_threshold(1u32.into());
        assert!(actual.contains(&format!("ack_frequency_config: Some({expected:?})")), "{actual}");
    }

    #[tokio::test]
    async fn quic_blackhole_times_out_both_sides_as_recoverable_and_idle_stays_alive() -> Result<()> {
        let short = EndpointSettings {
            keep_alive_interval: Duration::from_millis(150),
            max_idle_timeout: Duration::from_millis(600),
            ..EndpointSettings::default()
        };
        let legacy = EndpointSettings {
            keep_alive_interval: Duration::from_secs(5),
            max_idle_timeout: Duration::from_secs(30),
            ..EndpointSettings::default()
        };
        for (host_settings, check_idle) in [(short, true), (legacy, false)] {
            let (server, identity, addr) = pointer_test_host(host_settings)?;
            let verifier = Arc::new(LocalDeskCertVerifier::pinned(&identity.fingerprint_sha256)?);
            let proxy = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
            let relay = proxy.local_addr()?;
            let exchange = async {
                let ((mut client, _), mut host) = tokio::try_join!(
                    QuicClient::connect_with_verifier(relay, verifier, "246810", "viewer", short),
                    server.accept()
                )?;
                if check_idle {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                }
                assert!(host.conn.close_reason().is_none());
                assert!(client.conn.close_reason().is_none());
                let ping = ControlMsg::Ping { client_us: 1 };
                let pong = ControlMsg::Pong { client_us: 1, host_us: 2 };
                client.control_tx.send_control(&ping).await?;
                assert_eq!(host.control_rx.recv_control().await?, ping);
                host.control_tx.send_control(&pong).await?;
                assert_eq!(client.control_rx.recv_control().await?, pong);
                Ok::<_, anyhow::Error>((client, host))
            };
            tokio::pin!(exchange);
            let mut viewer = None;
            let mut buf = [0; 2048];
            let (client, host) = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    tokio::select! {
                        result = &mut exchange => return result,
                        datagram = proxy.recv_from(&mut buf) => {
                            let (n, src) = datagram?;
                            let dst = if src == addr {
                                viewer.context("missing viewer address")?
                            } else {
                                viewer = Some(src);
                                addr
                            };
                            proxy.send_to(&buf[..n], dst).await?;
                        }
                    }
                }
            }).await??;

            // Keep the socket bound but stop forwarding in both directions.
            let limit = Duration::from_millis(1500);
            let start = std::time::Instant::now();
            tokio::time::timeout(limit, async {
                tokio::join!(host.conn.closed(), client.conn.closed())
            }).await.context("both peers must detect a silent blackhole")?;
            assert!(start.elapsed() < limit);
            for conn in [&host.conn, &client.conn] {
                assert!(matches!(conn.close_reason(), Some(quinn::ConnectionError::TimedOut)));
            }
            let kind = client.handle().disconnect_kind();
            assert!(matches!(kind, DisconnectKind::Recoverable(_)) && kind.is_retryable());
        }
        Ok(())
    }

    #[tokio::test]
    async fn quic_loopback_exchanges_ack_frequency() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut client, mut host) = loopback_sessions().await;
            let ping = ControlMsg::Ping { client_us: 1 };
            let pong = ControlMsg::Pong { client_us: 1, host_us: 2 };
            client.control_tx.send_control(&ping).await?;
            assert_eq!(host.control_rx.recv_control().await?, ping);
            host.control_tx.send_control(&pong).await?;
            assert_eq!(client.control_rx.recv_control().await?, pong);
            for conn in [&host.conn, &client.conn] {
                let stats = conn.stats();
                assert!(stats.frame_tx.ack_frequency >= 1);
                assert!(stats.frame_rx.ack_frequency >= 1);
                assert!(conn.close_reason().is_none());
            }
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn quic_loopback_recovers_lost_video_datagram_without_reconnect() -> Result<()> {
        let (server, identity, addr) = pointer_test_host(EndpointSettings::default())?;
        let proxy = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let relay = proxy.local_addr()?;
        let armed = std::cell::Cell::new(false);
        let exchange = async {
            let ((client, _), host) = tokio::try_join!(
                QuicClient::connect(relay, &identity.fingerprint_sha256, "246810", "viewer"),
                server.accept()
            )?;
            // This frame fits one datagram, distinguishable from small ACKs
            // and full-sized MTU probes. Only the first transmission is lost.
            armed.set(true);
            for seq in 0..2 {
                let packet = EncodedPacket {
                    header: localdesk_proto::VideoFrameHeader {
                        seq,
                        width: 640,
                        height: 360,
                        codec: VideoCodec::Hevc,
                        chroma: ChromaFormat::Yuv444,
                        is_keyframe: seq == 0,
                        timestamps: Default::default(),
                        payload_len: 700,
                    },
                    payload: Bytes::from(vec![seq as u8; 700]),
                };
                host.video.send_video_frame(&packet).await?;
                let got = tokio::time::timeout(
                    Duration::from_millis(500),
                    client.video.recv_video_frame(),
                )
                .await??;
                assert!(!armed.get());
                assert_eq!(got.header.seq, seq);
                assert_eq!(got.payload, packet.payload);
            }
            assert!(host.conn.close_reason().is_none());
            assert!(client.conn.close_reason().is_none());
            Ok::<_, anyhow::Error>(())
        };
        tokio::pin!(exchange);
        let mut viewer = None;
        let mut buf = [0; 2048];
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                tokio::select! {
                    result = &mut exchange => return result,
                    datagram = proxy.recv_from(&mut buf) => {
                        let (n, src) = datagram?;
                        let dst = if src == addr {
                            if (700..1200).contains(&n) && armed.replace(false) {
                                continue;
                            }
                            viewer.context("missing viewer address")?
                        } else {
                            viewer = Some(src);
                            addr
                        };
                        proxy.send_to(&buf[..n], dst).await?;
                    }
                }
            }
        })
        .await?
    }

    #[tokio::test]
    async fn quic_loopback_large_idr_burst_zero_packet_loss() -> Result<()> {
        const COUNT: usize = 20;
        const SIZE: usize = 384 * 1024;
        let (client, host) = loopback_sessions().await;
        let send = async {
            for seq in 0..COUNT {
                host.video.send_video_frame(&EncodedPacket {
                    header: localdesk_proto::VideoFrameHeader {
                        seq: seq as u64,
                        width: 2560,
                        height: 1440,
                        codec: VideoCodec::Hevc,
                        chroma: ChromaFormat::Yuv444,
                        is_keyframe: true,
                        timestamps: Default::default(),
                        payload_len: SIZE as u32,
                    },
                    payload: Bytes::from(vec![seq as u8; SIZE]),
                }).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let receive = async {
            let mut seen = [false; COUNT];
            for _ in 0..COUNT {
                let frame = client.video.recv_video_frame().await?;
                let seq = usize::try_from(frame.header.seq)?;
                assert!(seq < COUNT && !seen[seq] && frame.header.is_keyframe);
                seen[seq] = true;
                assert_eq!(frame.payload.len(), SIZE);
                assert!(frame.payload.iter().all(|&byte| byte == seq as u8));
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(20), async { tokio::try_join!(send, receive) }).await??;
        let lost = (host.stats().lost_packets, client.stats().lost_packets);
        println!("{COUNT} x {SIZE} bytes, lost_packets (host, client) = {lost:?}");
        assert_eq!(lost, (0, 0));
        Ok(())
    }


    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "localdesk_transport_{label}_{}_{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn host_identity_persists_fingerprint_and_token_across_reloads() {
        let dir = unique_temp_dir("identity");
        let first = HostIdentity::load_or_generate(&dir, None).expect("generate identity");
        let second = HostIdentity::load_or_generate(&dir, None).expect("reload identity");
        assert_eq!(first.fingerprint_sha256, second.fingerprint_sha256);
        assert_eq!(first.pairing_token, second.pairing_token);
        assert_eq!(first.cert_der, second.cert_der);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key_mode = fs::metadata(dir.join("host_key.der"))
                .expect("key metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(key_mode, 0o600);
        }

        let overridden = HostIdentity::load_or_generate(&dir, Some("654321"))
            .expect("reload with token override");
        assert_eq!(overridden.fingerprint_sha256, first.fingerprint_sha256);
        assert_eq!(overridden.pairing_token, "654321");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_hosts_roundtrip_and_update() {
        let dir = unique_temp_dir("known_hosts");
        let path = dir.join("known_hosts");
        let addr: SocketAddr = "192.168.10.101:9443".parse().unwrap();

        let mut kh = KnownHosts::load(&path).expect("load empty known_hosts");
        assert!(kh.get(&addr).is_none());

        let fp = "ab".repeat(32);
        kh.upsert(
            addr,
            KnownHostEntry {
                fingerprint: fp.to_uppercase(),
                token: "123456".to_string(),
                alias: None,
            },
        )
        .unwrap();
        kh.save().expect("save known_hosts");

        let reloaded = KnownHosts::load(&path).expect("reload known_hosts");
        let entry = reloaded.get(&addr).expect("saved host entry");
        assert_eq!(entry.fingerprint, fp);
        assert_eq!(entry.token, "123456");
        assert_eq!(entry.alias, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_hosts_aliases_load_legacy_roundtrip_and_uniqueness() {
        let dir = unique_temp_dir("known_hosts_alias");
        let path = dir.join("known_hosts");
        let addr1: SocketAddr = "192.168.10.101:9443".parse().unwrap();
        let addr2: SocketAddr = "192.168.10.102:9443".parse().unwrap();
        let fp1 = "ab".repeat(32);
        let fp2 = "cd".repeat(32);

        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, format!("{addr1} {fp1} 123456\n")).unwrap();
        let mut kh = KnownHosts::load(&path).expect("load legacy 3-field known_hosts");
        assert_eq!(kh.get(&addr1).unwrap().alias, None);

        kh.set_alias(addr1, Some("msi".to_string())).unwrap();
        assert_eq!(kh.find_by_alias("MSI").unwrap().0, addr1);
        kh.upsert(
            addr2,
            KnownHostEntry {
                fingerprint: fp2,
                token: "654321".to_string(),
                alias: Some("win11".to_string()),
            },
        )
        .unwrap();
        kh.set_alias(addr2, Some("MSI".to_string())).unwrap();
        assert_eq!(kh.get(&addr1).unwrap().alias, None);
        assert_eq!(kh.get(&addr2).unwrap().alias.as_deref(), Some("MSI"));
        assert_eq!(kh.find_by_alias("msi").unwrap().0, addr2);
        kh.save().expect("save 4-field known_hosts");

        let reloaded = KnownHosts::load(&path).expect("reload 4-field known_hosts");
        assert_eq!(reloaded.get(&addr2).unwrap().alias.as_deref(), Some("MSI"));
        assert!(validate_host_alias("127.0.0.1:9443").is_err());
        assert!(validate_host_alias("bad alias").is_err());
        assert!(validate_host_alias("bad\nalias").is_err());
        assert_eq!(sanitize_host_alias("  My Desk_01.local "), Some("My-Desk_01.local".to_string()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_redacts_host_identity_and_known_host_token() {
        let id = HostIdentity::generate()
            .expect("generate identity")
            .with_token("741852".to_string())
            .expect("valid token");
        let id_dbg = format!("{id:?}");
        assert!(!id_dbg.contains("741852"), "leaked pairing_token in {id_dbg}");
        assert!(id_dbg.contains("<redacted>"));

        let kh = KnownHostEntry {
            fingerprint: "ab".repeat(32),
            token: "963852".to_string(),
            alias: Some("msi".to_string()),
        };
        let kh_dbg = format!("{kh:?}");
        assert!(!kh_dbg.contains("963852"), "leaked known_hosts token in {kh_dbg}");
        assert!(kh_dbg.contains("<redacted>"));
    }

    #[test]
    fn known_hosts_and_identity_reject_whitespace_and_newline_tokens() {
        let dir = unique_temp_dir("bad_token");
        assert!(HostIdentity::load_or_generate(&dir, Some("bad token")).is_err());
        assert!(HostIdentity::load_or_generate(&dir, Some("bad\ntoken")).is_err());

        let mut kh = KnownHosts::load(dir.join("known_hosts")).unwrap();
        let addr: SocketAddr = "127.0.0.1:9443".parse().unwrap();
        kh.upsert(
            addr,
            KnownHostEntry {
                fingerprint: "ab".repeat(32),
                token: "123 456\n0.0.0.0:1 ab".to_string(),
                alias: None,
            },
        )
        .unwrap_err();
        // Also enforce validation at the persistence boundary.
        kh.upsert(
            addr,
            KnownHostEntry {
                fingerprint: "ab".repeat(32),
                token: "valid".into(),
                alias: None,
            },
        )
        .unwrap();
        kh.records.get_mut(&"ab".repeat(32)).unwrap().entry.token = "bad\nvalue".into();
        assert!(kh.save().is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn invalid_fingerprint_has_a_permanent_error_type() {
        let err = QuicClient::connect("127.0.0.1:0".parse().unwrap(), "bad", "123456", "viewer")
            .await
            .err()
            .expect("invalid fingerprint");
        assert_eq!(
            err.downcast_ref::<ConnectFailure>(),
            Some(&ConnectFailure::Fingerprint)
        );
    }

    #[tokio::test]
    async fn client_connect_times_out_on_stalled_peer() {
        ensure_crypto_provider();
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = udp.local_addr().unwrap();
        let verifier = Arc::new(LocalDeskCertVerifier::tofu());
        let started = std::time::Instant::now();
        let err = QuicClient::connect_with_verifier(
            addr,
            verifier,
            "123456",
            "timeout-test",
            EndpointSettings {
                handshake_timeout: Duration::from_millis(150),
                ..EndpointSettings::default()
            },
        )
        .await
        .err()
        .expect("stalled UDP blackhole must time out");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(err.to_string().contains("timed out"));
        assert_eq!(
            err.downcast_ref::<ConnectFailure>(),
            Some(&ConnectFailure::Timeout)
        );
    }

    #[test]
    fn disconnect_kind_classifies_close_reasons_and_retryability() {
        assert_eq!(
            classify_close_reason(Some(quinn::ConnectionError::LocallyClosed)),
            DisconnectKind::LocalClose
        );
        assert!(!DisconnectKind::LocalClose.is_retryable());
        assert!(!DisconnectKind::EvictedByTakeover.is_retryable());
        assert!(!DisconnectKind::AuthRejected.is_retryable());
        assert!(!DisconnectKind::ProtocolError.is_retryable());

        let app_close = |code: u32, reason: &[u8]| {
            Some(quinn::ConnectionError::ApplicationClosed(
                quinn::ApplicationClose {
                    error_code: code.into(),
                    reason: bytes::Bytes::copy_from_slice(reason),
                },
            ))
        };
        assert_eq!(
            classify_close_reason(app_close(CLOSE_CODE_AUTH_REJECTED, b"bad token")),
            DisconnectKind::AuthRejected
        );
        assert_eq!(
            classify_close_reason(app_close(CLOSE_CODE_PROTOCOL_ERROR, b"bad msg")),
            DisconnectKind::ProtocolError
        );
        assert_eq!(
            classify_close_reason(app_close(CLOSE_CODE_EVICTED_TAKEOVER, b"replaced")),
            DisconnectKind::EvictedByTakeover
        );
        let normal = classify_close_reason(app_close(CLOSE_CODE_NORMAL, b"host shutting down"));
        assert_eq!(
            normal,
            DisconnectKind::Recoverable("host shutting down".to_string())
        );
        assert!(normal.is_retryable());

        let timed_out = classify_close_reason(Some(quinn::ConnectionError::TimedOut));
        assert!(timed_out.is_retryable());
        assert!(classify_close_reason(None).is_retryable());
    }

    async fn loopback_sessions() -> (ClientSession, HostSession) {
        let identity = HostIdentity::generate()
            .unwrap()
            .with_token("654321".to_string())
            .unwrap();
        let host_info = HostInfo {
            host_name: "bulk-host".to_string(),
            width: 1920,
            height: 1080,
            codec: VideoCodec::Hevc,
            encoder_name: "hevc_nvenc".to_string(),
            chroma: ChromaFormat::Yuv444,
        };
        let quic_host = QuicHost::bind("127.0.0.1:0".parse().unwrap(), identity.clone(), host_info)
            .expect("bind QuicHost");
        let addr = quic_host.local_addr().unwrap();

        let host_task = tokio::spawn(async move { quic_host.accept().await.unwrap() });
        let (client_session, _) =
            QuicClient::connect(addr, &identity.fingerprint_sha256, "654321", "viewer")
                .await
                .unwrap();
        (client_session, host_task.await.unwrap())
    }

    #[tokio::test]
    async fn control_reader_preserves_protocol_errors_and_transport_eof() {
        use localdesk_proto::ProtoError;

        let (mut client, mut host) = loopback_sessions().await;
        let too_long = MAX_CONTROL_MSG_LEN + 1;
        host.control_tx.send.write_all(&(too_long as u32).to_le_bytes()).await.unwrap();
        let err = tokio::time::timeout(Duration::from_secs(2), client.control_rx.recv_control())
            .await.unwrap().unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ProtoError>(),
            Some(ProtoError::FrameTooLarge { len, max_len: MAX_CONTROL_MSG_LEN }) if *len == too_long
        ), "{err:#}");

        let (mut client, mut host) = loopback_sessions().await;
        host.control_tx.send.write_all(&[1, 0, 0, 0, 0]).await.unwrap();
        let err = client.control_rx.recv_control().await.unwrap_err();
        assert!(matches!(err.downcast_ref::<ProtoError>(), Some(ProtoError::Bincode(_))));

        host.control_tx.send.finish().unwrap();
        let err = client.control_rx.recv_control().await.unwrap_err();
        assert!(err.is::<quinn::ReadExactError>());
    }

    #[tokio::test]
    async fn bulk_accept_distinguishes_session_end_from_connection_failure() {
        for code in [
            CLOSE_CODE_NORMAL,
            CLOSE_CODE_EVICTED_TAKEOVER,
            CLOSE_CODE_PROTOCOL_ERROR,
        ] {
            let (client, host) = loopback_sessions().await;
            let local = host.bulk_receiver();
            let peer = client.bulk_receiver();
            host.handle().close(code, b"same reason for all three");
            assert!(matches!(
                local.recv_bulk().await,
                Err(BulkReceiveError::Closed)
            ));
            let result = tokio::time::timeout(Duration::from_secs(2), peer.recv_bulk())
                .await
                .unwrap();
            if code == CLOSE_CODE_PROTOCOL_ERROR {
                assert!(matches!(result, Err(BulkReceiveError::Connection(_))));
            } else {
                assert!(matches!(result, Err(BulkReceiveError::Closed)));
            }
        }
    }

    #[tokio::test]
    async fn bulk_close_during_header_or_payload_is_terminal() {
        for prefix in [
            &b"LDB"[..],
            b"LDBK\x01\x08\0\0\0part",
            b"LDBK\x01\0\0\x08\0part",
        ] {
            let (client, host) = loopback_sessions().await;
            let (mut send, _) = client.conn.open_bi().await.unwrap();
            send.write_all(prefix).await.unwrap();
            let (_, mut recv) = host.conn.accept_bi().await.unwrap();
            client.close("normal end");
            let result = tokio::time::timeout(Duration::from_secs(2), read_bulk(&mut recv))
                .await
                .unwrap();
            assert!(
                matches!(result, Err(BulkReceiveError::Closed)),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    async fn bulk_stream_errors_allow_the_next_transfer() {
        let (client, host) = loopback_sessions().await;
        let rx = host.bulk_receiver();
        for bad in [
            &b"LDB"[..],
            b"LDBK\x02\x08\0\0\0",
            b"LDBK\x01\0\0\0\0",
            b"LDBK\x01\xff\xff\xff\xff",
            b"LDBK\x01\x08\0\0\0part",
            b"LDBK\x01\0\0\x08\0part",
            b"LDBK\x01\x08\0\0\0notapng!",
        ] {
            let (mut send, _) = client.conn.open_bi().await.unwrap();
            send.write_all(bad).await.unwrap();
            send.finish().unwrap();
            assert!(matches!(
                rx.recv_bulk().await,
                Err(BulkReceiveError::Stream(_))
            ));
        }
        let png = BulkMessage::ClipboardImagePng(localdesk_proto::PNG_SIGNATURE.to_vec());
        client.bulk_sender().send_bulk(&png).await.unwrap();
        assert_eq!(rx.recv_bulk().await.unwrap(), png);
    }

    #[tokio::test]
    async fn bulk_stream_transfers_png_bidirectionally_and_isolates_control() {
        let (mut client_session, mut host_session) = loopback_sessions().await;

        let mut png_h2c = localdesk_proto::PNG_SIGNATURE.to_vec();
        png_h2c.extend_from_slice(&vec![0x5Au8; 64 * 1024]);
        let mut png_c2h = localdesk_proto::PNG_SIGNATURE.to_vec();
        png_c2h.extend_from_slice(&vec![0xA5u8; 64 * 1024]);

        let host_bulk_tx = host_session.bulk_sender();
        let host_bulk_rx = host_session.bulk_receiver();
        let client_bulk_tx = client_session.bulk_sender();
        let client_bulk_rx = client_session.bulk_receiver();

        let msg_h2c = BulkMessage::ClipboardImagePng(png_h2c.clone());
        let msg_c2h = BulkMessage::ClipboardImagePng(png_c2h.clone());
        let (r_h2c, r_c2h, sent_h2c, sent_c2h) = tokio::join!(
            client_bulk_rx.recv_bulk(),
            host_bulk_rx.recv_bulk(),
            host_bulk_tx.send_bulk(&msg_h2c),
            client_bulk_tx.send_bulk(&msg_c2h),
        );
        sent_h2c.unwrap();
        sent_c2h.unwrap();
        assert_eq!(r_h2c.unwrap(), BulkMessage::ClipboardImagePng(png_h2c));
        assert_eq!(r_c2h.unwrap(), BulkMessage::ClipboardImagePng(png_c2h));

        client_session
            .control_tx
            .send_control(&ControlMsg::Ping { client_us: 42 })
            .await
            .unwrap();
        assert_eq!(
            host_session.control_rx.recv_control().await.unwrap(),
            ControlMsg::Ping { client_us: 42 }
        );

        let bad_conn = client_session.conn.clone();
        let (mut bad_send, _bad_recv) = bad_conn.open_bi().await.unwrap();
        bad_send.write_all(b"BAD!12345").await.unwrap();
        bad_send.finish().unwrap();
        assert!(matches!(
            host_bulk_rx.recv_bulk().await,
            Err(BulkReceiveError::Stream(_))
        ));

        let mut oversized = localdesk_proto::PNG_SIGNATURE.to_vec();
        oversized.resize(MAX_CLIPBOARD_IMAGE_BYTES + 1, 0);
        assert!(client_bulk_tx
            .send_bulk(&BulkMessage::ClipboardImagePng(oversized))
            .await
            .is_err());
    }

    #[test]
    fn quic_use_bbr_from_env_defaults_to_cubic_and_honors_bbr_opt_in() {
        assert!(!quic_use_bbr_from_env(None));
        assert!(!quic_use_bbr_from_env(Some("")));
        assert!(!quic_use_bbr_from_env(Some("cubic")));
        assert!(!quic_use_bbr_from_env(Some(" CUBIC ")));
        assert!(quic_use_bbr_from_env(Some("bbr")));
        assert!(quic_use_bbr_from_env(Some(" BBR ")));
    }

    #[tokio::test]
    async fn live_pairing_rotation() -> Result<()> {
        let (host, identity, addr) = pointer_test_host(EndpointSettings::default())?;
        host.set_pairing_token("135790".into())?;
        for invalid in ["", " ", "a b", "a\x01"] {
            assert!(host.set_pairing_token(invalid.into()).is_err());
        }
        assert!(host.current_pairing_token() == "135790");
        assert!(host.identity().pairing_token == identity.pairing_token);
        let (old, client) = tokio::join!(host.accept(),
            QuicClient::connect(addr, &identity.fingerprint_sha256, &identity.pairing_token, "test"));
        assert!(old.is_err(), "old credential still accepted");
        let err = client.err().context("expected rejection")?;
        assert_eq!(err.downcast_ref::<PairingRejectedError>().context("reject")?.reason, "invalid pairing token");
        let (new, client) = tokio::join!(host.accept(),
            QuicClient::connect(addr, &identity.fingerprint_sha256, "135790", "test"));
        new?;
        client?;
        Ok(())
    }

    fn pointer_test_host(
        settings: EndpointSettings,
    ) -> Result<(QuicHost, HostIdentity, SocketAddr)> {
        let identity = HostIdentity::generate()?.with_token("246810".to_string())?;
        let host_info = HostInfo {
            host_name: "dgram-host".to_string(),
            width: 1920,
            height: 1080,
            codec: VideoCodec::Hevc,
            encoder_name: "hevc_nvenc".to_string(),
            chroma: ChromaFormat::Yuv444,
        };
        let host = QuicHost::bind_with_settings(
            "127.0.0.1:0".parse()?,
            identity.clone(),
            host_info,
            settings,
        )?;
        let addr = host.local_addr()?;
        Ok((host, identity, addr))
    }

    async fn resolution_pair(client: u8, server: u8, expected: NegotiatedProtocol) -> Result<()> {
        let settings = |version| EndpointSettings {
            protocols: match version {
                1 => || vec![ALPN_LOCALDESK_V1.to_vec()],
                3 => || vec![ALPN_LOCALDESK_V3.to_vec()],
                4 => || supported_protocols().into_iter().skip(1).collect(),
                _ => supported_protocols,
            },
            ..EndpointSettings::default()
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (server, identity, addr) = pointer_test_host(settings(server))?;
            let verifier = Arc::new(LocalDeskCertVerifier::pinned(&identity.fingerprint_sha256)?);
            let ((mut c, _), mut h) = tokio::try_join!(
                QuicClient::connect_with_verifier(
                    addr,
                    verifier,
                    "246810",
                    "viewer",
                    settings(client)
                ),
                server.accept()
            )?;
            assert_eq!(c.control_tx.reliable.protocol, expected);
            assert_eq!(h.control_tx.protocol, expected);
            for enabled in [
                c.ordered_pointer_enabled(),
                h.ordered_pointer_enabled(),
                c.datagrams_enabled(),
                h.datagrams_enabled(),
            ] {
                assert_eq!(enabled, expected != NegotiatedProtocol::V1);
            }
            if expected == NegotiatedProtocol::V4 {
                assert!(c.control_tx.send_control(&ControlMsg::HelloV5 {
                    pairing_token: String::new(),client_name:String::new(),capabilities:ClientCapabilities::desktop(),
                }).await.is_err());
                assert!(h.control_tx.send_control(&ControlMsg::WelcomeV5 {
                    host_name:String::new(),width:1,height:1,video:NegotiatedVideo::Disabled,encoder_name:String::new(),supported_profiles:vec![],
                }).await.is_err());
            }
            let packet = EncodedPacket {
                header: localdesk_proto::VideoFrameHeader {
                    seq: 0, width:640,height:360,codec:VideoCodec::Hevc,chroma:ChromaFormat::Yuv444,
                    is_keyframe:true,timestamps:Default::default(),payload_len:3,
                },
                payload:Bytes::from_static(b"abc"),
            };
            h.video.send_video_frame(&packet).await?;
            assert_eq!(c.video.recv_video_frame().await?.payload,packet.payload);
            let v4 = matches!(expected,NegotiatedProtocol::V4 | NegotiatedProtocol::V5);
            assert_eq!(c.resolution_match_enabled(), v4);
            assert_eq!(h.resolution_match_enabled(), v4);
            let request = ControlMsg::MatchResolution {
                width: 1920,
                height: 1080,
            };
            let reply = ControlMsg::ResolutionMatchResult {
                applied: true,
                width: 1920,
                height: 1080,
                reason: "ok".into(),
            };
            assert_eq!(c.control_tx.send_control(&request).await.is_ok(), v4);
            assert_eq!(h.control_tx.send_control(&reply).await.is_ok(), v4);
            if v4 {
                assert_eq!(h.control_rx.recv_control().await?, request);
                assert_eq!(c.control_rx.recv_control().await?, reply);
            }
            let ping = ControlMsg::Ping { client_us: 1 };
            let pong = ControlMsg::Pong {
                client_us: 1,
                host_us: 2,
            };
            c.control_tx.send_control(&ping).await?;
            assert_eq!(h.control_rx.recv_control().await?, ping);
            h.control_tx.send_control(&pong).await?;
            assert_eq!(c.control_rx.recv_control().await?, pong);
            eprintln!(
                "ALPN={expected:?} ordered={} datagrams={} resolution={v4} ping/pong ok",
                c.ordered_pointer_enabled(),
                c.datagrams_enabled()
            );
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn alpn_v5_compatibility() -> Result<()> {
        resolution_pair(4,5,NegotiatedProtocol::V4).await?;
        resolution_pair(5,4,NegotiatedProtocol::V4).await?;
        resolution_pair(5,5,NegotiatedProtocol::V5).await
    }

    #[tokio::test]
    async fn alpn_client_v4_host_v4() -> Result<()> {
        resolution_pair(4, 4, NegotiatedProtocol::V4).await
    }

    #[tokio::test]
    async fn alpn_client_v4_host_v3() -> Result<()> {
        resolution_pair(4, 3, NegotiatedProtocol::V3).await
    }

    #[tokio::test]
    async fn alpn_client_v3_host_v4() -> Result<()> {
        resolution_pair(3, 4, NegotiatedProtocol::V3).await
    }

    #[tokio::test]
    async fn alpn_client_v4_host_v1() -> Result<()> {
        resolution_pair(4, 1, NegotiatedProtocol::V1).await
    }

    #[tokio::test]
    async fn alpn_client_v1_host_v4() -> Result<()> {
        resolution_pair(1, 4, NegotiatedProtocol::V1).await
    }

    #[tokio::test]
    async fn v3_uses_reliable_motion_when_either_endpoint_disables_datagrams() -> Result<()> {
        let enabled = EndpointSettings::default();
        let disabled = EndpointSettings {
            datagrams: false,
            ..enabled
        };
        for (server_settings, client_settings) in [
            (enabled, disabled),
            (disabled, enabled),
            (disabled, disabled),
        ] {
            tokio::time::timeout(Duration::from_secs(5), async {
                let (server, identity, addr) = pointer_test_host(server_settings)?;
                let verifier =
                    Arc::new(LocalDeskCertVerifier::pinned(&identity.fingerprint_sha256)?);
                let ((mut client, _), mut host) = tokio::try_join!(
                    QuicClient::connect_with_verifier(
                        addr,
                        verifier,
                        "246810",
                        "viewer-reliable",
                        client_settings,
                    ),
                    server.accept(),
                )?;
                assert!(host.ordered_pointer_enabled());
                assert!(!client.datagrams_enabled());
                assert!(!host.datagrams_enabled());
                assert!(client.datagram_receiver().is_none());
                assert!(host.datagram_sender().is_none());
                assert!(host.datagram_receiver().is_none());
                assert!(client
                    .control_tx
                    .send_mouse_move(0.5, 0.25)
                    .await?
                    .is_none());
                assert!(!client.control_tx.resend_mouse_move()?);
                assert_eq!(
                    host.control_rx.recv_control().await?,
                    ControlMsg::Pointer {
                        epoch: 1,
                        command: PointerCommand::Move { x: 0.5, y: 0.25 },
                        previous: None,
                    }
                );
                let action = PointerAction::Button {
                    button: MouseButton::Left,
                    pressed: false,
                };
                client
                    .control_tx
                    .send_pointer_action(action, None, Some((0.75, 0.5)))
                    .await?;
                assert_eq!(
                    host.control_rx.recv_control().await?,
                    ControlMsg::Pointer {
                        epoch: 2,
                        command: PointerCommand::Action {
                            position: None,
                            action,
                        },
                        previous: Some(PointerMove {
                            epoch: 1,
                            seq: 0,
                            x: 0.75,
                            y: 0.5,
                        }),
                    }
                );
                Ok::<_, anyhow::Error>(())
            })
            .await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn v3_orders_datagrams_and_reliable_pointer_commands() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), check_v3_pointer_stream()).await?
    }

    async fn check_v3_pointer_stream() -> Result<()> {
        let (server, identity, addr) = pointer_test_host(EndpointSettings::default())?;
        let ((mut client, _), mut host) = tokio::try_join!(
            QuicClient::connect(addr, &identity.fingerprint_sha256, "246810", "viewer-v3"),
            server.accept(),
        )?;
        assert!(client.datagrams_enabled());
        assert!(host.datagrams_enabled());
        assert!(host.ordered_pointer_enabled());
        let c_rx = client
            .datagram_receiver()
            .expect("client datagram_receiver");
        let h_tx = host.datagram_sender().expect("host datagram_sender");
        let h_rx = host.datagram_receiver().expect("host datagram_receiver");

        assert!(!client.control_tx.resend_mouse_move()?);
        let first = client
            .control_tx
            .send_mouse_move(0.35, 0.70)
            .await?
            .unwrap();
        assert_eq!(
            first,
            PointerMove {
                epoch: 0,
                seq: 0,
                x: 0.35,
                y: 0.70
            }
        );
        assert_eq!(
            h_rx.recv_datagram().await?,
            DatagramMsg::MouseMoveAbs(first)
        );
        assert!(client.control_tx.resend_mouse_move()?);
        assert!(!client.control_tx.resend_mouse_move()?);
        assert_eq!(
            h_rx.recv_datagram().await?,
            DatagramMsg::MouseMoveAbs(first)
        );

        let latest = client.control_tx.send_mouse_move(0.6, 0.4).await?.unwrap();
        assert!(client.control_tx.resend_mouse_move()?);
        for _ in 0..2 {
            assert_eq!(
                h_rx.recv_datagram().await?,
                DatagramMsg::MouseMoveAbs(latest)
            );
        }

        let command = PointerCommand::Action {
            position: Some((0.65, 0.40)),
            action: PointerAction::Button {
                button: MouseButton::Left,
                pressed: true,
            },
        };
        client.control_tx.send_pointer(command).await?;
        assert_eq!(
            host.control_rx.recv_control().await?,
            ControlMsg::Pointer {
                epoch: 1,
                command,
                previous: Some(latest)
            }
        );
        assert!(!client.control_tx.resend_mouse_move()?);
        let drag = client
            .control_tx
            .send_mouse_move(0.10, 0.25)
            .await?
            .unwrap();
        assert_eq!(
            drag,
            PointerMove {
                epoch: 1,
                seq: 0,
                x: 0.10,
                y: 0.25
            }
        );
        assert_eq!(h_rx.recv_datagram().await?, DatagramMsg::MouseMoveAbs(drag));

        client
            .control_tx
            .send_pointer(PointerCommand::Move { x: 0.5, y: 0.25 })
            .await?;
        assert!(!client.control_tx.resend_mouse_move()?);
        assert_eq!(
            host.control_rx.recv_control().await?,
            ControlMsg::Pointer {
                epoch: 2,
                command: PointerCommand::Move { x: 0.5, y: 0.25 },
                previous: None,
            }
        );
        client
            .control_tx
            .send_control(&ControlMsg::Input(InputEvent::ReleaseAll))
            .await?;
        assert_eq!(
            host.control_rx.recv_control().await?,
            ControlMsg::Pointer {
                epoch: 3,
                command: PointerCommand::ReleaseAll,
                previous: None,
            }
        );

        let seq_c = h_tx
            .send_cursor_pos(0.65, 0.40, true)
            .expect("send cursor pos");
        assert_eq!(
            c_rx.recv_datagram().await?,
            DatagramMsg::CursorPos {
                seq: seq_c,
                x: 0.65,
                y: 0.40,
                visible: true,
            }
        );

        let second_sender = host.datagram_sender().unwrap();
        assert_eq!(
            second_sender.send_cursor_pos(0.5, 0.4, false).unwrap(),
            seq_c.wrapping_add(1)
        );
        client.close("v3 done");
        Ok(())
    }

    #[tokio::test]
    async fn legacy_offers_use_only_reliable_v1_pointer_messages() -> Result<()> {
        for offer in [
            vec![ALPN_LOCALDESK_V1.to_vec()],
            vec![b"localdesk-v2".to_vec(), ALPN_LOCALDESK_V1.to_vec()],
        ] {
            tokio::time::timeout(Duration::from_secs(5), check_legacy_pointer_stream(offer))
                .await??;
        }
        Ok(())
    }

    async fn check_legacy_pointer_stream(offer: Vec<Vec<u8>>) -> Result<()> {
        let (server, identity, addr) = pointer_test_host(EndpointSettings::default())?;
        let verifier = Arc::new(LocalDeskCertVerifier::pinned(&identity.fingerprint_sha256)?);
        let mut tls = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        tls.alpn_protocols = offer;
        let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        let settings = EndpointSettings::default();
        cfg.transport_config(transport_config(settings));
        let ep = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        let connect = async {
            let conn = ep.connect_with(cfg, addr, "localdesk.local")?.await?;
            let (send, recv) = conn.open_bi().await?;
            let mut tx = ClientControlSender::new(
                ControlSender {
                    send,
                    protocol: NegotiatedProtocol::from_connection(&conn),
                },
                &conn,
                settings,
            );
            tx.send_control(&ControlMsg::Hello {
                pairing_token: "246810".to_string(),
                client_name: "viewer-legacy".to_string(),
            })
            .await?;
            let mut rx = ControlReceiver { recv };
            assert!(matches!(
                rx.recv_control().await?,
                ControlMsg::Welcome { .. }
            ));
            Ok::<_, anyhow::Error>((conn, tx, rx))
        };
        let ((conn, mut tx, _rx), mut host) = tokio::try_join!(connect, server.accept())?;
        let negotiated = conn
            .handshake_data()
            .unwrap()
            .downcast::<HandshakeData>()
            .unwrap();
        assert_eq!(negotiated.protocol.as_deref(), Some(ALPN_LOCALDESK_V1));
        assert!(!host.ordered_pointer_enabled());
        assert_eq!(settings.pointer_protocol(&conn), PointerProtocol::V1);
        assert!(!host.datagrams_enabled());
        assert!(host.datagram_sender().is_none());
        assert!(host.datagram_receiver().is_none());
        assert!(tx
            .send_control(&ControlMsg::Pointer {
                epoch: 1,
                command: PointerCommand::ReleaseAll,
                previous: None,
            })
            .await
            .is_err());
        assert!(tx.send_mouse_move(0.1, 0.2).await?.is_none());
        assert!(!tx.resend_mouse_move()?);
        let button = |pressed| PointerAction::Button {
            button: MouseButton::Left,
            pressed,
        };
        let wheel = PointerAction::Wheel { dx: -1, dy: 2 };
        for (position, action) in [
            (Some((0.75, 0.5)), button(true)),
            (None, button(false)),
            (Some((0.25, 0.5)), wheel),
        ] {
            tx.send_pointer(PointerCommand::Action { position, action })
                .await?;
        }
        for target in [Some((0.75, 0.5)), None] {
            tx.send_pointer_action(button(true), None, None).await?;
            tx.send_pointer_action(button(false), target, Some((0.625, 0.5)))
                .await?;
        }
        tx.send_pointer(PointerCommand::ReleaseAll).await?;
        let end = ControlMsg::Ping { client_us: 42 };
        tx.send_control(&end).await?;
        for event in [
            InputEvent::MouseMoveAbs { x: 0.1, y: 0.2 },
            InputEvent::MouseMoveAbs { x: 0.75, y: 0.5 },
            button(true).into(),
            button(false).into(),
            InputEvent::MouseMoveAbs { x: 0.25, y: 0.5 },
            wheel.into(),
            button(true).into(),
            InputEvent::MouseMoveAbs { x: 0.625, y: 0.5 },
            InputEvent::MouseMoveAbs { x: 0.75, y: 0.5 },
            button(false).into(),
            button(true).into(),
            InputEvent::MouseMoveAbs { x: 0.625, y: 0.5 },
            button(false).into(),
            InputEvent::ReleaseAll,
        ] {
            assert_eq!(
                host.control_rx.recv_control().await?,
                ControlMsg::Input(event)
            );
        }
        assert_eq!(host.control_rx.recv_control().await?, end);
        Ok(())
    }
}

#[cfg(test)]
mod rejection_tests {
    use super::*;

    async fn rejected(version: NegotiatedProtocol, observe: bool) -> Result<()> {
        let identity = HostIdentity::generate()?;
        let settings = EndpointSettings {
            protocols: if version == NegotiatedProtocol::V4 {
                || vec![ALPN_LOCALDESK_V4.to_vec()]
            } else { supported_protocols },
            ..Default::default()
        };
        let host = QuicHost::bind_with_settings("127.0.0.1:0".parse()?, identity.clone(),
            HostInfo { host_name: "test".into(), width: 320, height: 180, codec: VideoCodec::H264,
                encoder_name: "test".into(), chroma: ChromaFormat::Yuv420 }, settings)?;
        let mut caps = ClientCapabilities::desktop();
        caps.preferred_profiles.retain(|p| p.codec == VideoCodec::H264);
        if observe { caps.role = SessionRole::ObserveOnly; }
        let client = QuicClient::handshake(host.local_addr()?,
            Arc::new(LocalDeskCertVerifier::pinned(&identity.fingerprint_sha256)?),
            &identity.pairing_token, "test", caps, settings);
        let peer = async {
            let AdmittedIncoming { incoming, _permit, .. } = host.accept_admitted().await.context("incoming")?;
            let conn = match incoming.await {
                Ok(conn) => conn,
                Err(e) => return Ok::<_,anyhow::Error>(e),
            };
            if !observe {
                let (send, recv) = conn.accept_bi().await?;
                let _hello = ControlReceiver { recv }.recv_control().await?;
                let reply = if version == NegotiatedProtocol::V5 {
                    ControlMsg::WelcomeV5 { host_name:"test".into(), width:320, height:180,
                        video:NegotiatedVideo::Disabled, encoder_name:"test".into(), supported_profiles:vec![] }
                } else {
                    ControlMsg::Welcome { host_name:"test".into(), width:320, height:180,
                        codec:VideoCodec::Hevc, chroma:ChromaFormat::Yuv444, encoder_name:"test".into() }
                };
                ControlSender { send, protocol:version }.send_control(&reply).await?;
            }
            Ok(conn.closed().await)
        };
        let (result, close) = tokio::time::timeout(Duration::from_secs(6),
            async { tokio::join!(client, peer) }).await?;
        assert!(matches!(result.err().and_then(|e| e.downcast::<ConnectFailure>().ok()), Some(ConnectFailure::Protocol)));
        assert_eq!(classify_close_reason(Some(close?)), DisconnectKind::ProtocolError);
        Ok(())
    }

    #[tokio::test]
    async fn n1_observe_v4() -> Result<()> { rejected(NegotiatedProtocol::V4, true).await }
    #[tokio::test]
    async fn n1_legacy_profile() -> Result<()> { rejected(NegotiatedProtocol::V4, false).await }
    #[tokio::test]
    async fn n1_disabled_v5() -> Result<()> { rejected(NegotiatedProtocol::V5, false).await }
}

#[cfg(test)]
mod mobile_tests {
    use super::*;

    #[test]
    fn memory_entries_validate() -> Result<()> {
        let addr = "127.0.0.1:9000";
        let good = "AB".repeat(32);
        let build = |addr: &str, fp: &str, token: &str, alias: &str| KnownHosts::from_entries("",
            BTreeMap::from([(addr.to_owned(), KnownHostEntry {
                fingerprint: fp.into(), token: token.into(), alias: Some(alias.into()),
            })]));
        assert!(build("invalid", &good, "test", "host").is_err());
        assert!(build(addr, "AB", "test", "host").is_err());
        assert!(build(addr, &"G".repeat(64), "test", "host").is_err());
        assert!(build(addr, &good, "bad token", "host").is_err());
        assert!(build(addr, &good, "test", "bad alias").is_err());
        let mut kh = build(addr, &good, "test", "host")?;
        assert_eq!(kh.remove(&addr.parse()?).context("entry")?.fingerprint, good.to_lowercase());
        assert!(kh.entries().is_empty());
        assert!(KnownHosts::empty_in_memory().save().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn mobile_rejection_preserves_hevc_session() -> Result<()> {
        let id = HostIdentity::generate()?;
        let host = QuicHost::bind("127.0.0.1:0".parse()?, id.clone(), HostInfo {
            host_name: "hevc".into(), width: 320, height: 180, codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420, encoder_name: "test".into(),
        })?;
        let addr = host.local_addr()?;
        let connect = |caps| QuicClient::connect_with_capabilities(addr, &id.fingerprint_sha256,
            &id.pairing_token, "test", caps);
        let (accepted, connected) = tokio::join!(host.accept(), connect(ClientCapabilities::desktop()));
        let mut first = accepted?;
        assert!(first.require_inline_headers);
        let (mut client, _) = connected?;
        let (rejected, second) = tokio::join!(host.accept(), connect(ClientCapabilities::mobile()));
        assert!(rejected.is_err());
        let err = second.err().context("mobile must fail")?;
        assert_eq!(err.downcast_ref::<PairingRejectedError>().context("reject")?.reason, "no common video profile");
        client.control_tx.send_control(&ControlMsg::RequestKeyframe { reason: "probe".into() }).await?;
        assert!(matches!(tokio::time::timeout(Duration::from_secs(2), first.control_rx.recv_control()).await??,
            ControlMsg::RequestKeyframe { .. }));
        Ok(())
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    #[test]
    fn v1_dhcp_merge_and_v2_reopen() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("ld-v2-{}", std::process::id()));
        ensure_private_dir(&dir)?;
        let file = dir.join("known_hosts");
        let fp = "ab".repeat(32);
        let a: SocketAddr = "192.0.2.1:8".parse()?;
        let b: SocketAddr = "192.0.2.2:8".parse()?;
        fs::write(
            &file,
            format!("{a} {fp} old desk\n{b} {} new\n", fp.to_uppercase()),
        )?;
        let kh = KnownHosts::load(&file)?;
        assert_eq!(kh.entries().len(), 1);
        assert_eq!(kh.find_by_alias("Desk").map(|p| p.0), Some(b));
        assert_eq!(kh.get(&a).map(|e| e.token.as_str()), Some("new"));
        kh.save()?;
        assert!(fs::read_to_string(&file)?
            .lines()
            .any(|s| s.starts_with("v2 ")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

#[cfg(test)]
mod address_tests {
    use super::*;
    #[test]
    fn candidates_mac_conflicts_and_ambiguous_prefix() -> Result<()> {
        let mut kh = KnownHosts::empty_in_memory();
        let addr = |i| SocketAddr::from(([192, 0, 2, i], 9443));
        let fp = "ab".repeat(32);
        let mut entry = KnownHostEntry {
            fingerprint: fp.clone(),
            alias: Some("home".into()),
            token: "one".into(),
        };
        kh.upsert(addr(1), entry.clone())?;
        kh.set_mac(&fp, Some("aa-bb-cc-dd-ee-ff".into()))?;
        entry.alias = None;
        for i in 2..=12 {
            kh.upsert(addr(i), entry.clone())?;
        }
        assert_eq!(
            kh.candidate_addrs(&fp),
            (5..=12).rev().map(addr).collect::<Vec<_>>()
        );
        assert!(kh.get(&addr(4)).is_none());
        assert_eq!(
            kh.find_by_fingerprint_prefix(&fp[..12])
                .and_then(|r| r.mac.as_deref()),
            Some("AA:BB:CC:DD:EE:FF")
        );
        assert_eq!(kh.find_by_alias("HOME").map(|v| v.0), Some(addr(12)));
        entry.fingerprint.replace_range(62.., "cc");
        assert!(kh.upsert(addr(12), entry.clone()).is_err());
        assert!(kh.upsert(addr(6), entry.clone()).is_err());
        kh.upsert(addr(13), entry)?;
        assert!(kh.find_by_fingerprint_prefix(&fp[..12]).is_none());
        assert_eq!(kh.entries().len(), 2);
        Ok(())
    }

    #[test]
    fn v2_validation_and_metadata_roundtrip() -> Result<()> {
        let mut kh = KnownHosts::empty_in_memory();
        let line = format!("v2 {} 192.0.2.2:9 tok", "ab".repeat(32));
        for bad in [
            " bad",
            "\talias=a",
            " alias=bad alias",
            " mac=00:00:00:00:00:00",
            " alias=one alias=two",
            " alias=x\n",
            " addrs=no",
            " alias=bad\u{0007}",
            " bogus=yes",
        ] {
            assert!(kh.read_line(&format!("{line}{bad}")).is_err());
        }
        let dir = std::env::temp_dir().join(format!("ld-mac-{}", std::process::id()));
        kh.path = dir.join("known_hosts");
        kh.read_line(&format!(
            "{line} alias=desk addrs=192.0.2.1:9,192.0.2.3:9 mac=aa-bb-cc-dd-ee-ff"
        ))?;
        kh.save()?;
        let saved = KnownHosts::load(kh.path())?;
        let host = saved
            .find_by_fingerprint(&"ab".repeat(32))
            .context("missing host")?;
        assert_eq!(host.addrs.len(), 3);
        assert_eq!(host.addrs[1].to_string(), "192.0.2.1:9");
        assert_eq!(host.mac.as_deref(), Some("AA:BB:CC:DD:EE:FF"));
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn ce_relative_hosts() -> Result<()> {
    if std::env::var_os("LOCALDESK_TEST_RELATIVE_HOSTS").is_some() {
        KnownHosts::load("known_hosts")?.save()?;
        assert!(Path::new("known_hosts").is_file());
        return Ok(());
    }
    // Do not change the process-wide working directory of parallel tests.
    let dir = std::env::temp_dir().join(format!("ld-relative-{}-{}", std::process::id(), localdesk_proto::unix_now_us()));
    std::fs::create_dir(&dir)?;
    let result = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "ce_relative_hosts"])
        .current_dir(&dir).env("LOCALDESK_TEST_RELATIVE_HOSTS", "1").output()?;
    assert!(result.status.success(), "{result:?}");
    std::fs::remove_file(dir.join("known_hosts"))?;
    std::fs::remove_dir(dir)?;
    Ok(())
}

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;

#[cfg(test)]
#[test]
fn pbt_hosts_roundtrip() {
    crate::pbt::check(|c| {
        let fp = format!("{:064x}", c.at(0));
        let first: SocketAddr = format!("192.0.2.1:{}", 1 + c.at(1) % 65535)
            .parse()
            .unwrap();
        let second: SocketAddr = "192.0.2.2:9443".parse().unwrap();
        let root = std::env::temp_dir().join(format!(
            "ld-hosts-pbt-{}-{}",
            std::process::id(),
            localdesk_proto::unix_now_us()
        ));
        fs::create_dir(&root).unwrap();
        let p = root.join("hosts");
        fs::write(&p, format!("{first} {fp} abcdef1234\n")).unwrap();
        let mut kh = KnownHosts::load(&p).unwrap();
        let mut entry = kh.get(&first).unwrap().clone();
        entry.alias = Some(format!("desk{}", c.at(2) % 100));
        kh.upsert(second, entry.clone()).unwrap();
        entry.fingerprint = "ff".repeat(32);
        assert!(kh.upsert(first, entry).is_err());
        kh.save().unwrap();
        let reloaded = KnownHosts::load(&p).unwrap();
        assert_eq!(reloaded.candidate_addrs(&fp), [second, first]);
        assert_eq!(reloaded.get(&first).unwrap().fingerprint, fp);
        fs::remove_file(p).unwrap();
        fs::remove_dir(root).unwrap();
    });
}
