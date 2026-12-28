use anyhow::{bail, ensure, Context, Result};
use localdesk_transport::{default_config_dir, ensure_private_dir, write_private_file};
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose};
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ServerConfig,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};
use tokio_rustls::{server::TlsStream, TlsAcceptor};

pub(crate) struct WebTls {
    pub acceptor: TlsAcceptor,
    pub fingerprint_sha256: String,
}

#[derive(Serialize, Deserialize)]
struct Metadata {
    version: u8,
    sans: Vec<String>,
    not_after_unix: u64,
    fingerprint_sha256: String,
}

const DAY: u64 = 86400;

fn check_path(path: &Path) -> Result<()> {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if ["host_cert.der", "host_key.der", "host_token"]
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            bail!("ERR_HOST_IDENTITY");
        }
    }
    Ok(())
}

fn read_web_file(path: &Path) -> Result<Vec<u8>> {
    check_path(path)?;
    let resolved = path.canonicalize()?;
    check_path(&resolved)?;
    let mut file = fs::File::open(resolved)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(file.metadata()?.nlink() == 1, "ERR_HOST_IDENTITY");
    }
    let mut data = Vec::new();
    io::Read::read_to_end(&mut file, &mut data)?;
    Ok(data)
}

impl WebTls {
    pub fn load(cert: &Path, key: &Path) -> Result<Self> {
        check_path(cert)?;
        check_path(key)?;
        Self::from_pem(&read_web_file(cert)?, &read_web_file(key)?)
    }

    #[allow(deprecated)]
    fn from_pem(cert: &[u8], key: &[u8]) -> Result<Self> {
        let chain = CertificateDer::pem_slice_iter(cert).collect::<Result<Vec<_>, _>>()?;
        let leaf = chain.first().context("empty Web certificate chain")?;
        let fingerprint_sha256 = format!("{:x}", Sha256::digest(leaf.as_ref()));
        let key = PrivateKeyDer::from_pem_slice(key).map_err(|_| anyhow::anyhow!("invalid Web TLS key"))?;
        let mut config =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_no_client_auth()
                .with_single_cert(chain, key)?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            acceptor: TlsAcceptor::from(Arc::new(config)),
            fingerprint_sha256,
        })
    }

    pub fn self_signed(primary: &str, sans: &[String], dir: Option<&Path>, ephemeral: bool) -> Result<Self> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let storage = if ephemeral {
            None
        } else {
            let dir = match dir {
                Some(path) => path.to_owned(),
                None => default_config_dir()
                    .context("missing configuration directory")?
                    .join("web-tls"),
            };
            ensure_private_dir(&dir)?;
            let cert = dir.join("web_cert.pem");
            let key = dir.join("web_key.pem");
            let meta = dir.join("web_meta.json");
            if let Ok(tls) = Self::reuse(&cert, &key, &meta, sans, now) {
                return Ok(tls);
            }
            Some((cert, key, meta))
        };

        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut params = CertificateParams::new(sans.to_vec())?;
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.distinguished_name.push(DnType::CommonName, primary);
        let today = rcgen::date_time_ymd(1970, 1, 1) + Duration::from_secs(now / DAY * DAY);
        params.not_before = today - Duration::from_secs(DAY);
        params.not_after = today + Duration::from_secs(365 * DAY);
        let not_after_unix = params.not_after.unix_timestamp() as u64;
        let pem = params.self_signed(&key)?.pem();
        let secret = key.serialize_pem();
        let tls = Self::from_pem(pem.as_bytes(), secret.as_bytes())?;
        if let Some((cert, key, meta)) = storage {
            let metadata = Metadata {
                version: 1,
                sans: sans.to_vec(),
                not_after_unix,
                fingerprint_sha256: tls.fingerprint_sha256.clone(),
            };
            write_private_file(&key, secret.as_bytes(), true)?;
            write_private_file(&cert, pem.as_bytes(), false)?;
            write_private_file(&meta, &serde_json::to_vec(&metadata)?, false)?;
        }
        Ok(tls)
    }

    fn reuse(cert: &Path, key: &Path, meta: &Path, sans: &[String], now: u64) -> Result<Self> {
        let saved: Metadata = serde_json::from_slice(&read_web_file(meta)?)?;
        ensure!(saved.version == 1 && saved.sans == sans && now + 30 * DAY < saved.not_after_unix);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(fs::metadata(key)?.permissions().mode() & 0o777 == 0o600);
        }
        let tls = Self::load(cert, key)?;
        ensure!(saved.fingerprint_sha256 == tls.fingerprint_sha256);
        Ok(tls)
    }
}

pub(crate) enum TransportStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for TransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names_are_never_web_credentials() {
        for reserved in ["host_key.der", "host_cert.der", "host_token", "HOST_KEY.DER"] {
            assert!(check_path(&Path::new("subdir").join(reserved)).is_err());
        }
    }

    #[test]
    fn ephemeral_identities_rotate() -> Result<()> {
        let make = || WebTls::self_signed("localhost", &["localhost".into()], None, true);
        assert_ne!(make()?.fingerprint_sha256, make()?.fingerprint_sha256);
        Ok(())
    }
}
