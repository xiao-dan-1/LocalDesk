//! Bounded DNS-SD subset. Discovery hints never establish trust.
use anyhow::{ensure, Context, Result};
use socket2::{Domain, Socket, Type};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{net::UdpSocket, sync::oneshot, time::Instant};

const SERVICE: &str = "_localdesk._udp.local.";
const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MULTICAST: SocketAddr = SocketAddr::V4(SocketAddrV4::new(GROUP, 5353));
pub const BIND: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 5353));
const MAX: usize = 1500;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortFingerprint(String);
impl ShortFingerprint {
    pub fn new(s: &str) -> Result<Self> {
        ensure!(
            s.len() == 12
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid short fingerprint"
        );
        Ok(Self(s.into()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdnsServiceInfo {
    pub instance_name: String,
    pub host_name: String,
    pub port: u16,
    pub short_fingerprint: ShortFingerprint,
    pub ipv4_addrs: Vec<Ipv4Addr>,
}
fn label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}
impl MdnsServiceInfo {
    pub fn new(
        host: &str,
        port: u16,
        short_fingerprint: ShortFingerprint,
        ipv4_addrs: Vec<Ipv4Addr>,
    ) -> Result<Self> {
        let host_name: String = host
            .chars()
            .take(63)
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let instance_name = format!(
            "{}-{}",
            host_name.chars().take(50).collect::<String>(),
            short_fingerprint.as_str()
        );
        let info = Self {
            instance_name,
            host_name,
            port,
            short_fingerprint,
            ipv4_addrs,
        };
        info.validate()?;
        Ok(info)
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            label(&self.instance_name) && label(&self.host_name) && self.port > 0,
            "invalid service"
        );
        ensure!(
            (1..=8).contains(&self.ipv4_addrs.len())
                && self.ipv4_addrs.iter().all(|ip| !ip.is_unspecified()
                    && !ip.is_loopback()
                    && !ip.is_link_local()
                    && !ip.is_multicast()
                    && !ip.is_broadcast()),
            "invalid LAN address"
        );
        Ok(())
    }
    fn packet(&self, ttl: u32) -> Result<Vec<u8>> {
        self.validate()?;
        let mut out = vec![
            0,
            0,
            0x84,
            0,
            0,
            0,
            0,
            3 + self.ipv4_addrs.len() as u8,
            0,
            0,
            0,
            0,
        ];
        let instance = format!("{}.{SERVICE}", self.instance_name);
        let host = format!("{}.local.", self.host_name);
        let mut record = |owner: &str, kind: u16, data: Vec<u8>| {
            out.extend(name_bytes(owner));
            out.extend(kind.to_be_bytes());
            out.extend(if kind == 12 { [0, 1] } else { [128, 1] });
            out.extend(ttl.to_be_bytes());
            out.extend((data.len() as u16).to_be_bytes());
            out.extend(data);
        };
        record(SERVICE, 12, name_bytes(&instance));
        let mut srv = vec![0; 4];
        srv.extend(self.port.to_be_bytes());
        srv.extend(name_bytes(&host));
        record(&instance, 33, srv);
        let mut txt = Vec::new();
        for item in [
            "v=1".into(),
            format!("fp={}", self.short_fingerprint.as_str()),
            format!("name={}", self.host_name),
        ] {
            txt.push(item.len() as u8);
            txt.extend(item.bytes());
        }
        record(&instance, 16, txt);
        for ip in &self.ipv4_addrs {
            record(&host, 1, ip.octets().to_vec());
        }
        ensure!(out.len() <= MAX, "oversize response");
        Ok(out)
    }
}

fn name_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for part in s.trim_end_matches('.').split('.') {
        out.push(part.len() as u8);
        out.extend(part.bytes());
    }
    out.push(0);
    out
}
fn query() -> Vec<u8> {
    let mut out = vec![0; 12];
    out[5] = 1;
    out.extend(name_bytes(SERVICE));
    out.extend([0, 12, 0, 1]);
    out
}

struct Reader<'a> {
    packet: &'a [u8],
    pos: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).context("offset overflow")?;
        let bytes = self
            .packet
            .get(self.pos..end)
            .context("truncated DNS packet")?;
        self.pos = end;
        Ok(bytes)
    }
    fn word(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into()?))
    }
    fn name(&mut self) -> Result<String> {
        let mut r = Reader {
            packet: self.packet,
            pos: self.pos,
        };
        let mut out = String::new();
        let mut jumps = 0;
        loop {
            let start = r.pos;
            let size = r.take(1)?[0];
            if size & 0xc0 == 0xc0 {
                let ptr = (usize::from(size & 63) << 8) | usize::from(r.take(1)?[0]);
                ensure!(ptr < start && jumps < 16, "invalid DNS compression pointer");
                if jumps == 0 {
                    self.pos = r.pos;
                }
                jumps += 1;
                r.pos = ptr;
                continue;
            }
            if size == 0 {
                if jumps == 0 {
                    self.pos = r.pos;
                }
                return Ok(out);
            }
            ensure!(size <= 63, "invalid label length");
            let part = std::str::from_utf8(r.take(size.into())?)?;
            ensure!(
                label(part) && out.len() + part.len() + 2 <= 255,
                "invalid DNS name"
            );
            out.push_str(part);
            out.push('.');
        }
    }
}

enum Message {
    Query,
    Response(MdnsServiceInfo, bool),
}
fn decode(packet: &[u8]) -> Result<Message> {
    ensure!(packet.len() <= MAX, "oversize DNS packet");
    let mut r = Reader { packet, pos: 0 };
    r.word()?;
    let flags = r.word()?;
    ensure!(flags & 0x7a0f == 0, "invalid DNS flags");
    let questions = r.word()?;
    let count = usize::from(r.word()?) + usize::from(r.word()?) + usize::from(r.word()?);
    let mut query = false;
    for _ in 0..questions {
        let name = r.name()?;
        let kind = r.word()?;
        let class = r.word()?;
        query |= name.eq_ignore_ascii_case(SERVICE) && kind == 12 && class & 0x7fff == 1;
    }
    if flags & 0x8000 == 0 {
        ensure!(
            query && count == 0 && r.pos == packet.len(),
            "unsupported query"
        );
        return Ok(Message::Query);
    }
    let (mut ptr, mut srv, mut txt) = (None, None, None);
    let mut addresses = Vec::new();
    let mut goodbye = false;
    for _ in 0..count {
        let owner = r.name()?;
        let kind = r.word()?;
        ensure!(r.word()? & 0x7fff == 1, "invalid class");
        goodbye |= r.take(4)? == [0; 4];
        let len = usize::from(r.word()?);
        let end = r.pos + len;
        ensure!(end <= packet.len(), "RDATA overflow");
        match kind {
            12 if ptr.is_none() && owner.eq_ignore_ascii_case(SERVICE) => ptr = Some(r.name()?),
            33 if srv.is_none() => {
                r.take(4)?;
                srv = Some((owner, r.word()?, r.name()?));
            }
            16 if txt.is_none() => {
                let (mut version, mut fp, mut host) = (false, None, None);
                while r.pos < end {
                    let size = r.take(1)?[0];
                    ensure!(r.pos + usize::from(size) <= end, "invalid TXT length");
                    let value = std::str::from_utf8(r.take(size.into())?)?;
                    match value.split_once('=') {
                        Some(("v", "1")) if !version => version = true,
                        Some(("fp", v)) if fp.is_none() => fp = Some(ShortFingerprint::new(v)?),
                        Some(("name", v)) if host.is_none() && label(v) => {
                            host = Some(v.to_owned())
                        }
                        _ => anyhow::bail!("invalid TXT"),
                    }
                }
                ensure!(version, "missing version");
                txt = Some((
                    owner,
                    fp.context("missing fp")?,
                    host.context("missing name")?,
                ));
            }
            1 if addresses.len() < 8 => addresses.push((
                owner,
                Ipv4Addr::new(r.take(1)?[0], r.take(1)?[0], r.take(1)?[0], r.take(1)?[0]),
            )),
            _ => anyhow::bail!("unsupported record"),
        }
        ensure!(r.pos == end, "RDATA length mismatch");
    }
    ensure!(r.pos == packet.len(), "trailing data");
    let ptr = ptr.context("missing PTR")?;
    let instance_name = ptr
        .strip_suffix(&format!(".{SERVICE}"))
        .context("wrong service")?
        .to_owned();
    let (service, port, host) = srv.context("missing SRV")?;
    let (owner, short_fingerprint, host_name) = txt.context("missing TXT")?;
    ensure!(
        service == ptr && owner == ptr && host == format!("{host_name}.local."),
        "inconsistent DNS records"
    );
    let mut ipv4_addrs = Vec::new();
    for (name, addr) in addresses {
        ensure!(name == host, "wrong A record");
        if !ipv4_addrs.contains(&addr) {
            ipv4_addrs.push(addr);
        }
    }
    let info = MdnsServiceInfo {
        instance_name,
        host_name,
        port,
        short_fingerprint,
        ipv4_addrs,
    };
    info.validate()?;
    Ok(Message::Response(info, goodbye))
}

fn socket(bind: SocketAddr, target: SocketAddr) -> Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.bind(&bind.into())?;
    if let std::net::IpAddr::V4(group) = target.ip() {
        if group.is_multicast() {
            s.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)?;
            s.set_multicast_ttl_v4(255)?;
        }
    }
    s.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(s.into())?)
}
pub struct MdnsResponder {
    pub local_addr: SocketAddr,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}
impl MdnsResponder {
    pub fn start(info: MdnsServiceInfo, bind: SocketAddr, target: SocketAddr) -> Result<Self> {
        let packet = info.packet(120)?;
        let goodbye = info.packet(0)?;
        let udp = socket(bind, target)?;
        let local_addr = udp.local_addr()?;
        let (stop, mut rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut buf = [0; MAX + 1];
            if let Err(e) = udp.send_to(&packet, target).await {
                tracing::warn!(%e,"mDNS announce failed");
            }
            let mut last = None;
            loop {
                tokio::select! {
                    biased;
                    _=&mut rx=>break,
                    result=udp.recv_from(&mut buf)=>{
                        let Ok((n,peer))=result else {break};
                        if matches!(decode(&buf[..n]),Ok(Message::Query)) && last.is_none_or(|t:Instant|t.elapsed()>=Duration::from_millis(100)){
                            last=Some(Instant::now());
                            let dest=if target.ip().is_multicast(){target}else{peer};
                            let _=udp.send_to(&packet,dest).await;
                        }
                    }
                }
            }
            let _ = udp.send_to(&goodbye, target).await;
        });
        Ok(Self {
            local_addr,
            stop,
            task,
        })
    }
    pub async fn shutdown(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

pub struct MdnsBrowser {
    udp: UdpSocket,
}
fn update_services(found: &mut Vec<MdnsServiceInfo>, info: MdnsServiceInfo, bye: bool) {
    found.retain(|v| v.short_fingerprint != info.short_fingerprint);
    if !bye && found.len() < 128 {
        found.push(info);
    }
}

impl MdnsBrowser {
    pub fn bind(bind: SocketAddr, target: SocketAddr) -> Result<Self> {
        Ok(Self {
            udp: socket(bind, target)?,
        })
    }
    pub async fn browse(
        &self,
        target: SocketAddr,
        window: Duration,
    ) -> Result<Vec<MdnsServiceInfo>> {
        let end = Instant::now() + window;
        self.udp.send_to(&query(), target).await?;
        let mut found = Vec::new();
        let mut buf = [0; MAX + 1];
        while Instant::now() < end {
            let Ok(result) = tokio::time::timeout_at(end, self.udp.recv_from(&mut buf)).await
            else {
                break;
            };
            let (n, _) = result?;
            if let Ok(Message::Response(info, bye)) = decode(&buf[..n]) {
                update_services(&mut found, info, bye);
            }
        }
        Ok(found)
    }
    pub async fn discover(window: Duration) -> Result<Vec<MdnsServiceInfo>> {
        Self::bind(BIND, MULTICAST)?.browse(MULTICAST, window).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Result<MdnsServiceInfo> {
        MdnsServiceInfo::new(
            "test desk",
            9443,
            ShortFingerprint::new("012345abcdef")?,
            vec![Ipv4Addr::new(192, 0, 2, 1)],
        )
    }
    #[cfg(test)]
    #[test]
    fn pbt_mdns_identity() {
        crate::pbt::check(|c| {
            let _ = decode(&c.bytes());
            let mut old = sample().unwrap();
            old.ipv4_addrs[0] = Ipv4Addr::new(192, 0, 2, c.at(0) as u8);
            let mut new = old.clone();
            new.ipv4_addrs.push(Ipv4Addr::new(10, 1, 1, c.at(1) as u8));
            let mut found = Vec::new();
            update_services(&mut found, old.clone(), false);
            update_services(&mut found, new.clone(), false);
            assert_eq!(found, [new]);
            update_services(&mut found, old, true);
            assert!(found.is_empty());
        });
    }

    #[test]
    fn ce_goodbye() -> Result<()> {
        let mut list = vec![sample()?];
        let mut changed = sample()?;
        changed.ipv4_addrs.push(Ipv4Addr::new(192,0,2,2));
        update_services(&mut list, changed.clone(), false);
        assert_eq!(list, [changed]);
        update_services(&mut list, sample()?, true);
        assert!(list.is_empty());
        Ok(())
    }
    #[test]
    fn mdns_packet_has_only_public_fields() -> Result<()> {
        let id = crate::HostIdentity::generate()?.with_token("TOKEN_CANARY_7834".into())?;
        let mut service = sample()?;
        service.short_fingerprint = ShortFingerprint::new(&id.fingerprint_sha256[..12])?;
        let bytes = service.packet(120)?;
        for secret in [&id.pairing_token, &id.fingerprint_sha256] {
            assert!(!bytes.windows(secret.len()).any(|b| b == secret.as_bytes()));
        }
        assert!(matches!(decode(&bytes)?,Message::Response(info,false) if info==service));
        for bad in ["abcd", "123456ABCDEF", "123456abcdef0", "012345abcde\n"] {
            assert!(ShortFingerprint::new(bad).is_err());
        }
        Ok(())
    }
    #[test]
    fn mdns_rejects_malformed() -> Result<()> {
        let data = sample()?.packet(120)?;
        for n in 0..data.len() {
            assert!(decode(&data[..n]).is_err());
        }
        assert!(decode(&[0; 1501]).is_err());
        for prefix in [[192, 12], [192, 14], [64, 0], [255, 255], [1, 0], [1, 255]] {
            let mut bad = query();
            bad[12..14].copy_from_slice(&prefix);
            assert!(decode(&bad).is_err());
        }
        let mut chain = vec![0];
        for _ in 0..17 {
            let prev = chain.len().saturating_sub(2);
            chain.extend([192, prev as u8]);
        }
        assert!(Reader {
            packet: &chain,
            pos: chain.len() - 2
        }
        .name()
        .is_err());
        assert!(Reader {
            packet: &chain,
            pos: chain.len() - 4
        }
        .name()
        .is_ok());
        let mut huge = Vec::new();
        for _ in 0..4 {
            huge.push(63);
            huge.extend([b'a'; 63]);
        }
        huge.push(0);
        assert!(Reader {
            packet: &huge,
            pos: 0
        }
        .name()
        .is_err());
        let at = data.windows(3).position(|s| s == b"v=1").context("TXT")?;
        for (i, b) in [(at - 1, 255), (at, 0xff), (at + 2, b'2'), (at + 2, b'\n')] {
            let mut bad = data.clone();
            bad[i] = b;
            assert!(decode(&bad).is_err());
        }
        Ok(())
    }
    #[tokio::test]
    async fn mdns_loopback_query_and_goodbye() -> Result<()> {
        let bind = "127.0.0.1:0".parse()?;
        let browser = MdnsBrowser::bind(bind, bind)?;
        let info = sample()?;
        let server = MdnsResponder::start(info.clone(), bind, browser.udp.local_addr()?)?;
        let mut buf = [0; MAX];
        let read = async |buf: &mut [u8]| {
            tokio::time::timeout(Duration::from_secs(1), browser.udp.recv(buf)).await
        };
        let n = read(&mut buf).await??;
        assert!(matches!(decode(&buf[..n])?, Message::Response(_, false)));
        assert_eq!(
            browser
                .browse(server.local_addr, Duration::from_millis(200))
                .await?,
            [info]
        );
        server.shutdown().await;
        let n = read(&mut buf).await??;
        assert!(matches!(decode(&buf[..n])?, Message::Response(_, true)));
        Ok(())
    }
}
