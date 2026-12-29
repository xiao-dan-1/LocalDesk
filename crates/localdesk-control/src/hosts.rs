use anyhow::{ensure, Result};
use localdesk_transport::{default_config_dir, KnownHosts};
use std::net::SocketAddr;
#[derive(Debug, PartialEq, Eq)]
pub struct HostSummary {
    pub addr: SocketAddr,
    pub addrs: Vec<SocketAddr>,
    pub mac: Option<String>,
    pub alias: Option<String>,
    pub fingerprint: String,
    pub fingerprint_short: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TargetResolveError {
    MissingTarget,
    ConflictingTarget { target: String, addr: String },
    UnknownHost(String),
}

pub async fn discover(
    window: std::time::Duration,
) -> Result<Vec<localdesk_transport::lan_mdns::MdnsServiceInfo>> {
    localdesk_transport::lan_mdns::MdnsBrowser::discover(window).await
}

pub fn load_default_known_hosts() -> Result<Option<KnownHosts>> {
    default_config_dir().map(|dir| KnownHosts::load(dir.join("known_hosts"))).transpose()
}

pub fn resolve_host_target(
    target: Option<&str>,
    addr: Option<&str>,
    kh: Option<&KnownHosts>,
) -> Result<SocketAddr, TargetResolveError> {
    let t = target.map(str::trim).filter(|s| !s.is_empty());
    let a = addr.map(str::trim).filter(|s| !s.is_empty());
    let raw = match (t, a) {
        (Some(t), Some(a)) if !t.eq_ignore_ascii_case(a) => {
            return Err(TargetResolveError::ConflictingTarget {
                target: t.into(),
                addr: a.into(),
            });
        }
        (Some(s), _) | (_, Some(s)) => s,
        _ => return Err(TargetResolveError::MissingTarget),
    };
    raw.parse()
        .ok()
        .or_else(|| Some(kh?.find_by_fingerprint(raw)?.primary_addr))
        .or_else(|| kh?.find_by_alias(raw).map(|p| p.0))
        .ok_or_else(|| TargetResolveError::UnknownHost(raw.into()))
}

pub fn normalize_fingerprint(raw: &str) -> Result<String> {
    let hex: String = raw.chars().filter(|c| *c != ':' && !c.is_whitespace()).collect();
    ensure!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected 64 hex digits for SHA-256 fingerprint"
    );
    Ok(hex.to_ascii_lowercase())
}

pub fn short_fingerprint(fp: &str) -> String {
    if fp.len() > 24 && fp.is_ascii() {
        format!("{}...{}", &fp[..12], &fp[fp.len() - 8..])
    } else {
        fp.to_owned()
    }
}

pub fn list_hosts(kh: &KnownHosts) -> Vec<HostSummary> {
    kh.identities()
        .map(|h| HostSummary {
            addr: h.primary_addr,
            addrs: h.addrs.clone(),
            mac: h.mac.clone(),
            alias: h.entry.alias.clone(),
            fingerprint: h.entry.fingerprint.clone(),
            fingerprint_short: short_fingerprint(&h.entry.fingerprint),
        })
        .collect()
}

pub fn set_host_mac(kh: &mut KnownHosts, addr: SocketAddr, mac: String) -> Result<()> {
    edit(kh, |k| k.set_mac(addr, Some(mac)))
}
pub fn remove_host_mac(kh: &mut KnownHosts, addr: SocketAddr) -> Result<()> {
    edit(kh, |k| k.set_mac(addr, None))
}
pub fn edit_host(
    kh: &mut KnownHosts,
    addr: SocketAddr,
    alias: Option<String>,
    mac: Option<String>,
) -> Result<()> {
    edit(kh, |k| {
        k.set_mac(addr, mac)?;
        k.set_alias(addr, alias)
    })
}
pub fn wake_host(kh: &KnownHosts, addr: SocketAddr) -> Result<()> {
    use localdesk_transport::wol;
    let mac = kh
        .get(&addr)
        .and_then(|e| kh.find_by_fingerprint(&e.fingerprint))
        .and_then(|h| h.mac.as_deref())
        .ok_or_else(|| anyhow::anyhow!("MAC not configured"))?;
    wol::send_magic_packet(wol::parse_mac(mac)?, wol::BROADCAST)
}

pub fn format_hosts_table(kh: &KnownHosts) -> String {
    if kh.entries().is_empty() {
        return format!("No saved hosts in {}.\n", kh.path().display());
    }
    let mut out = format!("{:<18} {:<24} {}\n", "ALIAS", "ADDRESS", "FINGERPRINT");
    for host in list_hosts(kh) {
        out.push_str(
            &format!(
                "{:<18} {:<24} {}\n", host.alias.as_deref().unwrap_or("-"), host.addr,
                host.fingerprint_short
            ),
        );
    }
    out
}

fn edit(
    kh: &mut KnownHosts,
    change: impl FnOnce(&mut KnownHosts) -> Result<()>,
) -> Result<()> {
    let mut next = kh.clone();
    change(&mut next)?;
    next.save()?;
    *kh = next;
    Ok(())
}

pub fn set_host_alias(
    kh: &mut KnownHosts,
    addr: SocketAddr,
    alias: String,
) -> Result<()> {
    edit(kh, |k| k.set_alias(addr, Some(alias)))
}

pub fn remove_host_alias(kh: &mut KnownHosts, addr: SocketAddr) -> Result<()> {
    edit(kh, |k| k.set_alias(addr, None))
}

pub fn forget_host(kh: &mut KnownHosts, addr: SocketAddr) -> Result<()> {
    edit(
        kh,
        |k| {
            ensure!(k.remove(&addr).is_some(), "unknown host");
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fingerprint_and_host_edits() -> Result<()> {
        let fp = "ab".repeat(32);
        assert_eq!(normalize_fingerprint(&" Ab: ".repeat(32))?, fp);
        for bad in ["a".repeat(63), "z".repeat(64), "a".repeat(65)] {
            assert!(normalize_fingerprint(&bad).is_err());
        }
        let path = std::env::temp_dir().join(format!("d1-hosts-{}", std::process::id()));
        let mut kh = KnownHosts::load(path.join("known_hosts"))?;
        let addr = "127.0.0.1:1".parse()?;
        kh.upsert(
            addr,
            localdesk_transport::KnownHostEntry {
                fingerprint: fp,
                token: "test-only".into(),
                alias: None,
            },
        )?;
        set_host_alias(&mut kh, addr, "desk".into())?;
        assert!(kh.find_by_alias("desk").is_some());
        remove_host_alias(&mut kh, addr)?;
        assert!(kh.find_by_alias("desk").is_none());
        forget_host(&mut kh, addr)?;
        assert!(KnownHosts::load(kh.path())?.entries().is_empty());
        std::fs::remove_dir_all(path)?;
        Ok(())
    }
}
