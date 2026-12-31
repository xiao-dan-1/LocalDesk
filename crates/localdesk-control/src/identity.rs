use crate::hosts::short_fingerprint;
use anyhow::Result;
use localdesk_transport::{
    certificate_fingerprint, ensure_private_dir, generate_pairing_token,
    validate_pairing_token, write_private_file,
};
use std::{fmt, fs, net::Ipv4Addr, path::{Path, PathBuf}};
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct SecretToken(String);
impl SecretToken {
    pub fn new(value: String) -> Result<Self> {
        let token = Self(value);
        validate_pairing_token(token.as_str())?;
        Ok(token)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SecretToken {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for SecretToken {
    fn drop(&mut self) {
        localdesk_proto::zeroize_volatile_str(&mut self.0);
    }
}

#[derive(Debug)]
pub struct LocalHostIdentitySummary {
    pub config_dir: PathBuf,
    pub fingerprint: Option<String>,
    pub fingerprint_short: Option<String>,
    pub has_persisted_identity: bool,
    pub has_persisted_token: bool,
}

pub fn inspect_local_host_identity(dir: &Path) -> Result<LocalHostIdentitySummary> {
    let cert = dir.join("host_cert.der");
    let fingerprint = if cert.try_exists()? {
        let bytes = fs::read(cert)?;
        (!bytes.is_empty()).then(|| certificate_fingerprint(&bytes))
    } else {
        None
    };
    Ok(LocalHostIdentitySummary {
        config_dir: dir.into(),
        fingerprint_short: fingerprint.as_deref().map(short_fingerprint),
        has_persisted_identity: fingerprint.is_some()
            && dir.join("host_key.der").is_file(),
        has_persisted_token: dir.join("host_token").is_file(),
        fingerprint,
    })
}

pub fn read_persisted_pairing_token(dir: &Path) -> Result<Option<SecretToken>> {
    match fs::read_to_string(dir.join("host_token")) {
        Ok(raw) => {
            let raw = SecretToken(raw);
            Ok(Some(SecretToken::new(raw.as_str().trim().to_owned())?))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn rotate_persisted_pairing_token(dir: &Path) -> Result<SecretToken> {
    rotate_token(dir, None)
}

/// Exclude both the saved credential and any command-line override.
pub fn rotate_token(dir: &Path, active: Option<&str>) -> Result<SecretToken> {
    ensure_private_dir(dir)?;
    let old = read_persisted_pairing_token(dir)?;
    loop {
        let token = SecretToken::new(generate_pairing_token())?;
        if [active, old.as_ref().map(SecretToken::as_str)]
            .contains(&Some(token.as_str()))
        {
            continue;
        }
        // Transport creates a 0600 sibling with create_new, syncs it and renames.
        write_private_file(&dir.join("host_token"), token.as_str().as_bytes(), true)?;
        return Ok(token);
    }
}

pub fn detect_lan_ipv4_addrs() -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    #[cfg(target_os = "linux")]
    {
        let mut head = std::ptr::null_mut();
        // SAFETY: getifaddrs owns this list and its interface strings until freeifaddrs.
        unsafe {
            if libc::getifaddrs(&mut head) == 0 {
                let mut p = head;
                while let Some(i) = p.as_ref() {
                    p = i.ifa_next;
                    if i.ifa_flags & libc::IFF_UP as u32 == 0 || i.ifa_addr.is_null()
                        || (*i.ifa_addr).sa_family != libc::AF_INET as u16
                    {
                        continue;
                    }
                    let name = std::ffi::CStr::from_ptr(i.ifa_name).to_bytes();
                    if ["docker", "br-", "veth", "virbr", "cni", "flannel", "kube"]
                        .iter()
                        .any(|s| name.starts_with(s.as_bytes()))
                    {
                        continue;
                    }
                    let addr = &*i.ifa_addr.cast::<libc::sockaddr_in>();
                    ips.push(Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes()));
                }
                libc::freeifaddrs(head);
            }
        }
    }
    #[cfg(windows)]
    for route in ["192.168.1.1:9", "10.0.0.1:9", "172.16.0.1:9", "192.0.2.1:9"] {
        // UDP connect selects a local route without sending a datagram.
        if let Ok(std::net::SocketAddr::V4(addr)) = std::net::UdpSocket::bind(
                "0.0.0.0:0",
            )
            .and_then(|s| {
                s.connect(route)?;
                s.local_addr()
            })
        {
            ips.push(*addr.ip());
        }
    }
    normalize_lan(ips)
}

fn normalize_lan(mut ips: Vec<Ipv4Addr>) -> Vec<Ipv4Addr> {
    ips.retain(|a| {
        !(a.is_unspecified() || a.is_loopback() || a.is_link_local() || a.is_multicast()
            || a.is_broadcast())
    });
    ips.sort_unstable_by_key(|a| (!a.is_private(), *a));
    ips.dedup();
    ips
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lan_filter_and_priority() {
        let ips = vec![
            [1, 1, 1, 1], [10, 0, 0, 2], [10, 0, 0, 2], [127, 0, 0, 2], [169, 254, 1, 1],
            [0; 4]
        ];
        assert_eq!(
            normalize_lan(ips.into_iter().map(Ipv4Addr::from).collect()),
            [Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(1, 1, 1, 1)]
        );
    }
    #[test]
    fn rotation_preserves_identity() -> Result<()> {
        let dir = std::env::temp_dir()
            .join(format!("d1-identity-{}", std::process::id()));
        assert!(!inspect_local_host_identity(&dir)?.has_persisted_identity);
        let id = localdesk_transport::HostIdentity::load_or_generate(&dir, None)?;
        let file = dir.join("host_token");
        let before = fs::File::open(&file)?;
        let new = rotate_persisted_pairing_token(&dir)?;
        assert!(id.pairing_token != new.as_str() && new.as_str().len() == 6);
        assert!(
            read_persisted_pairing_token(&dir)?.is_some_and(|v| v.as_str() == new
            .as_str())
        );
        assert_eq!(
            inspect_local_host_identity(&dir)?.fingerprint, Some(id.fingerprint_sha256.clone())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_ne!(before.metadata()?.ino(), file.metadata()?.ino());
            assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
        }
        drop(before);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn secret_token_rejects_invalid_json() {
        assert!(serde_json::from_str::<SecretToken>("\"bad token\"").is_err());
        assert!(serde_json::from_str::<SecretToken>("\"\"").is_err());
        assert!(serde_json::from_str::<SecretToken>("\"123456\"").is_ok());
    }
}
