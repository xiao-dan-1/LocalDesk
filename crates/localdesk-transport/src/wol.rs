use anyhow::{ensure, Result};
use std::net::{SocketAddr, UdpSocket};

pub const BROADCAST: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(
    std::net::Ipv4Addr::BROADCAST,
    9,
));

pub fn parse_mac(raw: &str) -> Result<[u8; 6]> {
    ensure!(raw.len() == 17 && raw.is_ascii(), "invalid MAC length");
    let sep = raw.as_bytes()[2];
    ensure!(matches!(sep, b':' | b'-'), "invalid MAC separator");
    let mut mac = [0; 6];
    for (i, byte) in mac.iter_mut().enumerate() {
        let part = &raw[i * 3..i * 3 + 2];
        ensure!(
            part.bytes().all(|b| b.is_ascii_hexdigit())
                && (i == 5 || raw.as_bytes()[i * 3 + 2] == sep),
            "invalid MAC"
        );
        *byte = u8::from_str_radix(part, 16)?;
    }
    ensure!(mac != [0; 6], "invalid zero MAC");
    Ok(mac)
}

pub fn normalize_mac(raw: &str) -> Result<String> {
    Ok(parse_mac(raw)?.map(|b| format!("{b:02X}")).join(":"))
}

pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for chunk in packet[6..].as_chunks_mut::<6>().0 {
        chunk.copy_from_slice(&mac);
    }
    packet
}
pub fn send_magic_packet(mac: [u8; 6], broadcast: SocketAddr) -> Result<()> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_broadcast(true)?;
    ensure!(
        socket.send_to(&build_magic_packet(mac), broadcast)? == 102,
        "short WOL send"
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wol_invalid_and_udp_loopback() -> Result<()> {
        for raw in [
            "00:00:00:00:00:00",
            "01:23:45",
            "01:23:45:67:89:gg",
            "01:23-45:67:89:ab",
            "01:23:45:67:89:+1",
        ] {
            assert!(parse_mac(raw).is_err());
        }
        assert_eq!(normalize_mac("01-23-45-67-89-ab")?, "01:23:45:67:89:AB");
        let rx = UdpSocket::bind("127.0.0.1:0")?;
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let mac = [1, 2, 3, 4, 5, 6];
        send_magic_packet(mac, rx.local_addr()?)?;
        let mut buf = [0; 128];
        assert_eq!(rx.recv(&mut buf)?, 102);
        assert_eq!(buf[..6], [255; 6]);
        assert_eq!(buf[6..102], mac.repeat(16));
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn pbt_magic_packet() {
    crate::pbt::check(|c| {
        let mut mac: [u8; 6] = std::array::from_fn(|i| c.at(i) as u8);
        mac[0] |= 2;
        let raw = mac.map(|x| format!("{x:02x}")).join("-");
        assert_eq!(parse_mac(&raw).unwrap(), mac);
        assert!(parse_mac(&raw[..16]).is_err());
        let p = build_magic_packet(mac);
        assert_eq!(&p[..6], &[255; 6]);
        assert_eq!(p[6..], mac.repeat(16));
    });
}
