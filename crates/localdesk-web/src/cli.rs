use crate::tls::WebTls;
use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use localdesk_proto::{ChromaFormat, ClientCapabilities, SessionRole, StreamProfile, VideoCodec};
use localdesk_session::{FileKnownHostStore, KnownHostStore, UnlockOptions};
use localdesk_transport::validate_pairing_token;
use rand::RngCore;
use std::io::{self, BufRead};
use std::net::SocketAddr;
use std::{net::IpAddr, path::PathBuf};

#[derive(Debug, Parser, Clone)]
#[command(name = "localdesk-web", about = "LocalDesk WebCodecs gateway")]
pub struct GatewayArgs {
    pub target: String,
    #[arg(long, default_value = "127.0.0.1:0")]
    pub listen: SocketAddr,
    #[arg(long)]
    pub tofu: bool,
    #[arg(long)]
    pub fingerprint: Option<String>,
    #[arg(long)]
    pub token_stdin: bool,
    #[cfg(unix)]
    #[arg(long)]
    pub token_fd: Option<u32>,
    #[arg(long, default_value = "localdesk-web")]
    pub name: String,
    #[arg(long)]
    pub no_intra_refresh: bool,
    #[arg(long)]
    pub avcc_fallback: bool,
    #[arg(long)]
    pub no_reconnect: bool,
    #[arg(long)]
    pub tls_cert: Option<PathBuf>,
    #[arg(long)]
    pub tls_key: Option<PathBuf>,
    #[arg(long)]
    pub tls_self_signed: bool,
    #[arg(long)]
    pub tls_dir: Option<PathBuf>,
    #[arg(long)]
    pub tls_ephemeral: bool,
    #[arg(long, value_parser = parse_host)]
    pub allowed_host: Vec<String>,
    #[arg(long)]
    pub require_web_auth: bool,
    #[cfg(unix)]
    #[arg(long)]
    pub web_token_fd: Option<u32>,
}

pub(crate) enum WebAuthPolicy {
    LoopbackMetaToken(String),
    LanAccessCookie {
        access_token: String,
        auto_generated: bool,
    },
}

pub(crate) struct Policy {
    pub auth: WebAuthPolicy,
    pub tls: Option<WebTls>,
    pub primary: String,
    pub hosts: Vec<String>,
}

pub(crate) fn random_hex<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .context("session entropy")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn parse_host(input: &str) -> Result<String, &'static str> {
    const BAD: &str = "expected a specific IP or DNS name";
    let ip = if let Some(inner) = input.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        Some(IpAddr::V6(inner.parse().map_err(|_| BAD)?))
    } else {
        input.parse::<IpAddr>().ok()
    };
    if let Some(ip) = ip {
        return if ip.is_unspecified() {
            Err(BAD)
        } else {
            Ok(ip.to_string())
        };
    }
    if input.len() > 253
        || input.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || input.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(BAD);
    }
    Ok(input.to_ascii_lowercase())
}

fn cookie_policy(token: Option<String>) -> Result<WebAuthPolicy> {
    let auto_generated = token.is_none();
    let access_token = match token {
        Some(t) if t.chars().count() >= 8 && !t.chars().any(|c| c.is_control() || c.is_whitespace()) => t,
        Some(_) => bail!("ERR_WEB_ACCESS_TOKEN"),
        None => random_hex::<16>()?,
    };
    Ok(WebAuthPolicy::LanAccessCookie {
        access_token,
        auto_generated,
    })
}

impl GatewayArgs {
    fn web_token(&self) -> Result<Option<String>> {
        #[cfg(unix)]
        if let Some(fd) = self.web_token_fd {
            let file = std::fs::File::open(format!("/dev/fd/{fd}")).context("ERR_WEB_ACCESS_TOKEN")?;
            return read_credential(io::BufReader::new(file))
                .map(Some)
                .context("ERR_WEB_ACCESS_TOKEN");
        }
        std::env::var_os("LOCALDESK_WEB_ACCESS_TOKEN")
            .map(|s| s.into_string().ok().context("ERR_WEB_ACCESS_TOKEN"))
            .transpose()
    }

    fn validate_listener(&self) -> Result<()> {
        let tls = self.tls_self_signed || self.tls_cert.is_some();
        ensure!(
            self.listen.ip().is_loopback() || tls,
            "non-loopback --listen requires TLS"
        );
        ensure!(
            self.tls_cert.is_some() == self.tls_key.is_some()
                && !(self.tls_self_signed && self.tls_cert.is_some()),
            "use --tls-cert with --tls-key or --tls-self-signed"
        );
        ensure!(
            (self.tls_dir.is_none() && !self.tls_ephemeral)
                || (self.tls_self_signed && !(self.tls_dir.is_some() && self.tls_ephemeral)),
            "use either --tls-dir or --tls-ephemeral with --tls-self-signed"
        );
        ensure!(
            tls || (!self.require_web_auth && self.allowed_host.is_empty()),
            "--allowed-host and --require-web-auth require TLS"
        );
        ensure!(
            !self.listen.ip().is_unspecified() || !self.allowed_host.is_empty(),
            "wildcard bind requires --allowed-host"
        );
        #[cfg(unix)]
        ensure!(
            self.web_token_fd.is_none() || !self.listen.ip().is_loopback() || self.require_web_auth,
            "--web-token-fd requires Web authentication"
        );
        Ok(())
    }

    pub(crate) fn resolve_policy(&self, bound_addr: SocketAddr) -> Result<Policy> {
        self.validate_listener()?;
        let ip = bound_addr.ip();
        ensure!(ip == self.listen.ip(), "listener address changed");
        let mut hosts = self
            .allowed_host
            .iter()
            .map(|s| parse_host(s).map_err(anyhow::Error::msg))
            .collect::<Result<Vec<_>>>()?;
        let primary = hosts.first().cloned().unwrap_or_else(|| ip.to_string());
        if !ip.is_unspecified() {
            hosts.push(ip.to_string());
        }
        if ip.is_loopback() {
            hosts.extend(["127.0.0.1".into(), "::1".into(), "localhost".into()]);
        }
        hosts.sort();
        hosts.dedup();
        let auth = if ip.is_loopback() && !self.require_web_auth {
            WebAuthPolicy::LoopbackMetaToken(random_hex::<16>()?)
        } else {
            cookie_policy(self.web_token()?)?
        };
        let tls = if self.tls_self_signed {
            Some(WebTls::self_signed(
                &primary,
                &hosts,
                self.tls_dir.as_deref(),
                self.tls_ephemeral,
            )?)
        } else if let (Some(cert), Some(key)) = (&self.tls_cert, &self.tls_key) {
            Some(WebTls::load(cert, key)?)
        } else {
            None
        };
        Ok(Policy {
            auth,
            tls,
            primary,
            hosts,
        })
    }
}

fn read_credential(mut reader: impl BufRead) -> Result<String> {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|_| anyhow::anyhow!("ERR_TOKEN"))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

impl GatewayArgs {
    pub fn token(&self) -> Result<Option<String>> {
        #[cfg(unix)]
        if let Some(fd) = self.token_fd {
            let file =
                std::fs::File::open(format!("/dev/fd/{fd}")).map_err(|_| anyhow::anyhow!("ERR_TOKEN"))?;
            return read_credential(io::BufReader::new(file)).map(Some);
        }
        if self.token_stdin {
            return read_credential(io::stdin().lock()).map(Some);
        }
        match std::env::var("LOCALDESK_TOKEN") {
            Ok(token) => Ok(Some(token)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(anyhow::anyhow!("ERR_TOKEN")),
        }
    }

    pub fn resolve_options(&self) -> Result<UnlockOptions> {
        self.validate_listener()?;
        if let Some(fp) = &self.fingerprint {
            let hex = fp.replace(':', "");
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("ERR_FINGERPRINT")
            }
        }
        let known = FileKnownHostStore.load().context("ERR_KNOWN_HOSTS")?;
        let addr = self
            .target
            .parse()
            .ok()
            .or_else(|| known.as_ref()?.find_by_alias(&self.target).map(|(addr, _)| addr))
            .ok_or_else(|| anyhow::anyhow!("ERR_TARGET"))?;
        let saved = known.as_ref().and_then(|hosts| hosts.get(&addr));
        if saved.is_none() && !self.tofu && self.fingerprint.is_none() {
            bail!("ERR_UNTRUSTED_HOST")
        }
        let token = self
            .token()?
            .or_else(|| saved.map(|entry| entry.token.clone()))
            .ok_or_else(|| anyhow::anyhow!("ERR_TOKEN"))?;
        validate_pairing_token(&token).map_err(|_| anyhow::anyhow!("ERR_TOKEN"))?;
        Ok(UnlockOptions {
            addr,
            fingerprint: self.fingerprint.clone(),
            token: Some(token),
            alias: None,
            tofu: self.tofu,
            persist_known_host: true,
        })
    }

    pub fn capabilities(&self, allow_intra_refresh: bool) -> ClientCapabilities {
        ClientCapabilities {
            preferred_profiles: vec![StreamProfile {
                codec: VideoCodec::H264,
                chroma: ChromaFormat::Yuv420,
            }],
            video_disabled: false,
            allow_intra_refresh: allow_intra_refresh && !self.no_intra_refresh,
            require_inline_headers: true,
            max_width: None,
            max_height: None,
            max_fps: None,
            role: SessionRole::Control,
            audio_codecs: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_is_required() {
        for listen in ["0.0.0.0:18443", "10.110.216.46:18443", "[::]:18443"] {
            let args = GatewayArgs::parse_from(["web", "127.0.0.1:1", "--listen", listen]);
            assert!(args
                .validate_listener()
                .is_err_and(|e| e.to_string().contains("loopback")));
            assert!(args.resolve_options().is_err());
        }
    }

    #[test]
    fn validate_host_and_token() {
        assert_eq!(parse_host("[2001:DB8::1]"), Ok("2001:db8::1".into()));
        assert_eq!(parse_host("W1.LAN"), Ok("w1.lan".into()));
        for bad in [
            "",
            "*.lan",
            "evil.com; x",
            "https://a",
            "0.0.0.0",
            "::",
            "[::]",
            "a:1",
            "a@b",
            "a/b",
            "a..b",
            "x-",
            "-x",
            "127.1",
            "💥",
        ] {
            assert!(parse_host(bad).is_err());
        }
        for bad in ["", "abc", "12345678 ", "1234\t5678", "abcde\0xyz"] {
            assert!(cookie_policy(Some(bad.into())).is_err());
        }
    }

    #[test]
    fn n7_web_capabilities_are_h264_420_control_only() {
        let args = GatewayArgs::parse_from(["web", "127.0.0.1:1", "--no-intra-refresh"]);
        let caps = args.capabilities(true);
        assert!(caps.audio_codecs.is_empty());
        assert_eq!(caps.preferred_profiles[0].codec, VideoCodec::H264);
        assert!(!caps.allow_intra_refresh);
        assert_eq!(caps.role, SessionRole::Control);
    }
}
