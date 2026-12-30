//! LocalDesk pairing links. Never include user-controlled input in diagnostics.
use std::{
    fmt,
    net::SocketAddr,
    sync::atomic::{compiler_fence, Ordering},
};
use PairingUriError::*;

#[derive(PartialEq, Eq)]
pub struct PairingSecret(pub String);
impl Drop for PairingSecret {
    fn drop(&mut self) {
        // SAFETY: exclusive access, and replacing every byte by zero leaves valid UTF-8.
        for b in unsafe { self.0.as_bytes_mut() } {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        compiler_fence(Ordering::SeqCst);
    }
}
impl fmt::Debug for PairingSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(PartialEq, Eq)]
pub struct PairingUri {
    pub addr: SocketAddr,
    pub fingerprint: String,
    pub token: Option<PairingSecret>,
    pub alias: Option<String>,
}
impl fmt::Debug for PairingUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingUri")
            .field("addr", &self.addr)
            .field("token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PairingUriError {
    #[error("invalid pairing link")]
    Syntax,
    #[error("invalid pairing parameters")]
    Parameters,
    #[error("unsupported pairing version")]
    Version,
    #[error("invalid pairing address")]
    Address,
    #[error("invalid pairing fingerprint")]
    Fingerprint,
    #[error("invalid pairing credential")]
    Credential,
    #[error("invalid host alias")]
    Alias,
    #[error("pairing link too long")]
    Length,
}
type Result<T> = std::result::Result<T, PairingUriError>;
const LIMIT: usize = 1024;

fn validate(u: &PairingUri) -> Result<()> {
    if u.addr.port() == 0
        || u.addr.ip().is_unspecified()
        || matches!(u.addr, SocketAddr::V6(a) if a.flowinfo()!=0)
    {
        return Err(Address);
    }
    if u.fingerprint.len() != 64
        || !u
            .fingerprint
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(Fingerprint);
    }
    if u.token
        .as_ref()
        .is_some_and(|t| t.0.len() > 512 || crate::validate_pairing_token(&t.0).is_err())
    {
        return Err(Credential);
    }
    if u.alias
        .as_ref()
        .is_some_and(|a| crate::validate_host_alias(a).is_err())
    {
        return Err(Alias);
    }
    Ok(())
}

fn encode(value: &str, out: &mut String) {
    const HEX: &[u8] = b"0123456789ABCDEF";
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char)
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char)
        }
    }
}
pub fn format_pairing_uri(u: &PairingUri) -> Result<String> {
    validate(u)?;
    let mut out = PairingSecret(String::with_capacity(
        256 + u.token.as_ref().map_or(0, |s| s.0.len() * 3) + 64,
    ));
    out.0.push_str("localdesk://pair?v=1&addr=");
    encode(&u.addr.to_string(), &mut out.0);
    out.0.push_str("&fp=");
    out.0.push_str(&u.fingerprint);
    if let Some(t) = &u.token {
        out.0.push_str("&token=");
        encode(&t.0, &mut out.0)
    }
    if let Some(a) = &u.alias {
        out.0.push_str("&name=");
        encode(a, &mut out.0)
    }
    if out.0.len() > LIMIT {
        return Err(Length);
    }
    Ok(std::mem::take(&mut out.0))
}
fn decode(raw: &str) -> Result<String> {
    let mut bytes = raw.bytes();
    let mut out = Vec::with_capacity(raw.len());
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            let mut hex = || {
                (bytes.next().ok_or(Syntax)? as char)
                    .to_digit(16)
                    .ok_or(Syntax)
            };
            (hex()? * 16 + hex()?) as u8
        } else {
            b
        });
    }
    String::from_utf8(out).map_err(|_| Syntax)
}

pub fn parse_pairing_uri(raw: &str) -> Result<PairingUri> {
    if raw.len() > LIMIT {
        return Err(Length);
    }
    if raw.bytes().any(|b| b.is_ascii_control()) {
        return Err(Syntax);
    }
    let raw = raw.trim_matches(' ');
    if raw.contains('#') || raw.contains(char::is_whitespace) {
        return Err(Syntax);
    }
    let (scheme, rest) = raw.split_once("://").ok_or(Syntax)?;
    if !scheme.eq_ignore_ascii_case("localdesk") {
        return Err(Syntax);
    }
    let query = rest.strip_prefix("pair?").ok_or(Syntax)?;
    let mut fields = [None; 5];
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').ok_or(Parameters)?;
        let index = ["v", "addr", "fp", "token", "name"]
            .iter()
            .position(|k| *k == key)
            .ok_or(Parameters)?;
        if fields[index].replace(value).is_some() {
            return Err(Parameters);
        }
    }
    let [version, addr, fp, token, alias] = fields;
    if version != Some("1") {
        return Err(Version);
    }
    let u = PairingUri {
        addr: decode(addr.ok_or(Address)?)?.parse().map_err(|_| Address)?,
        fingerprint: decode(fp.ok_or(Fingerprint)?)?
            .replace(':', "")
            .to_ascii_lowercase(),
        token: token.map(decode).transpose()?.map(PairingSecret),
        alias: alias.map(decode).transpose()?,
    };
    validate(&u)?;
    Ok(u)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn base() -> String {
        format!(
            "localdesk://pair?v=1&addr=192.0.2.1:9443&fp={}",
            "af".repeat(32)
        )
    }
    fn reject(raw: &str) {
        let Err(e) = parse_pairing_uri(raw) else {
            panic!("invalid link accepted")
        };
        let msg = format!("{e} {e:?}");
        assert!(!msg.contains("private") && !msg.contains("://"));
    }
    #[test]
    fn authority() {
        for prefix in [
            "x://pair",
            "localdesk://other",
            "localdesk://user@pair",
            "localdesk://pair:80",
            "localdesk://pair/foo",
            "localdesk://pair/",
            "localdesk://pair#foo",
        ] {
            reject(&base().replace("localdesk://pair", prefix))
        }
        for suffix in ["#", "\n", "&name=a b", "&name=\t"] {
            reject(&(base() + suffix))
        }
    }
    #[test]
    fn parameters() {
        for version in ["", "v=2&", "v=1&v=1&", "v=1&x=y&"] {
            reject(&base().replace("v=1&", version))
        }
        for field in ["addr", "fp"] {
            reject(&base().replace(field, "name"))
        }
        for key in ["addr", "fp", "token", "name"] {
            reject(&format!("{}&{key}=x&{key}=y", base()))
        }
    }
    #[test]
    fn invalid_values() {
        for addr in ["0.0.0.0:1", "[::]:2", "1.1.1.1:0", "host:80", "garbage"] {
            reject(&base().replace("192.0.2.1:9443", addr))
        }
        for fp in ["f".repeat(63), "X".repeat(64), "f".repeat(65)] {
            reject(&base().replace(&"af".repeat(32), &fp))
        }
        for suffix in [
            "token=",
            "name=",
            "name=192.0.2.1",
            "token=%FF",
            "token=%",
            "token=%G1",
            "token=%1",
            "token=private%00",
            "token=private%20",
            "name=private!",
        ] {
            reject(&format!("{}&{suffix}", base()))
        }
        reject(&(base() + "&token=" + &"x".repeat(513)));
        reject(&(" ".repeat(1024) + &base()));
    }
    #[test]
    fn format_rejects_invalid_fields() -> Result<()> {
        let mut u = parse_pairing_uri(&base())?;
        u.addr.set_port(0);
        assert_eq!(format_pairing_uri(&u), Err(Address));
        u.addr.set_port(9443);
        u.token = Some(PairingSecret("a".repeat(512)));
        assert_eq!(parse_pairing_uri(&format_pairing_uri(&u)?)?, u);
        u.token = Some(PairingSecret("a".repeat(513)));
        assert_eq!(format_pairing_uri(&u), Err(Credential));
        u.token = None;
        u.alias = Some("bad alias".into());
        assert_eq!(format_pairing_uri(&u), Err(Alias));
        Ok(())
    }
    #[test]
    fn roundtrip_and_redaction() -> Result<()> {
        let mut u = parse_pairing_uri(&format!(
            "  LOCALDESK://pair?v=1&addr=[::1]:9443&fp={}&name=pc&token=private%3D%2B%25%26%23  ",
            "AF:".repeat(32)
        ))?;
        assert_eq!(u.fingerprint, "af".repeat(32));
        let raw = format_pairing_uri(&u)?;
        assert!(raw.contains("%5B%3A%3A1%5D%3A9443") && raw.contains("private%3D%2B%25%26%23"));
        assert_eq!(parse_pairing_uri(&raw)?, u);
        assert!(!format!("{u:?} {:?}", u.token).contains("private"));
        u.token = Some(PairingSecret("%".repeat(512)));
        assert_eq!(format_pairing_uri(&u), Err(Length));
        u.token = None;
        assert_eq!(parse_pairing_uri(&format_pairing_uri(&u)?)?, u);
        u.fingerprint.make_ascii_uppercase();
        assert_eq!(format_pairing_uri(&u), Err(Fingerprint));
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn pbt_uri_redaction() {
    crate::pbt::check(|c| {
        let u = PairingUri {
            addr: format!("192.0.2.1:{}", 1 + c.at(0) % 65535)
                .parse()
                .unwrap(),
            fingerprint: format!("{:064x}", c.at(1)),
            token: Some(PairingSecret(format!("secret_{}+%=", c.at(2)))),
            alias: Some(format!("desk{}", c.at(3) % 100)),
        };
        let s = format_pairing_uri(&u).unwrap();
        assert_eq!(parse_pairing_uri(&s).unwrap(), u);
        assert!(!format!("{u:?}").contains("secret_"));
        assert!(parse_pairing_uri(&(s + "&v=1")).is_err());
    });
}
