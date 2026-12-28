use anyhow::{bail, Context, Result};
use clap::Parser;
use localdesk_proto::{ChromaFormat, ClientCapabilities, SessionRole, StreamProfile, VideoCodec};
use localdesk_session::{FileKnownHostStore, KnownHostStore, UnlockOptions};
use localdesk_transport::validate_pairing_token;
use std::io::{self, BufRead};
use std::net::SocketAddr;

#[derive(Debug, Parser, Clone)]
#[command(name = "localdesk-web", about = "LocalDesk loopback WebCodecs gateway")]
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
}

fn read_credential(mut reader: impl BufRead) -> Result<String> {
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|_| anyhow::anyhow!("ERR_TOKEN"))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

impl GatewayArgs {
    pub fn token(&self) -> Result<Option<String>> {
        #[cfg(unix)]
        if let Some(fd) = self.token_fd {
            let file = std::fs::File::open(format!("/dev/fd/{fd}")).map_err(|_| anyhow::anyhow!("ERR_TOKEN"))?;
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
        if !self.listen.ip().is_loopback() {
            bail!("--listen must use a loopback address")
        }
        if let Some(fp) = &self.fingerprint {
            let hex = fp.replace(':', "");
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) { bail!("ERR_FINGERPRINT") }
        }
        let known = FileKnownHostStore.load().context("ERR_KNOWN_HOSTS")?;
        let addr = self.target.parse().ok().or_else(|| {
            known.as_ref()?.find_by_alias(&self.target).map(|(addr, _)| addr)
        }).ok_or_else(|| anyhow::anyhow!("ERR_TARGET"))?;
        let saved = known.as_ref().and_then(|hosts| hosts.get(&addr));
        if saved.is_none() && !self.tofu && self.fingerprint.is_none() {
            bail!("ERR_UNTRUSTED_HOST")
        }
        let token = self.token()?.or_else(|| saved.map(|entry| entry.token.clone()))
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
            preferred_profiles: vec![StreamProfile { codec: VideoCodec::H264, chroma: ChromaFormat::Yuv420 }],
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
        let args = GatewayArgs { target: "127.0.0.1:1".into(), listen: "0.0.0.0:0".parse().unwrap(), tofu: true, fingerprint: None, token_stdin: false, #[cfg(unix)] token_fd: None, name: "x".into(), no_intra_refresh: false, avcc_fallback: false, no_reconnect: false };
        assert!(args.resolve_options().is_err());
    }

    #[test]
    fn n7_web_capabilities_are_h264_420_control_only() {
        let args = GatewayArgs { target: "127.0.0.1:1".into(), listen: "127.0.0.1:0".parse().unwrap(), tofu: false, fingerprint: None, token_stdin: false, #[cfg(unix)] token_fd: None, name: "x".into(), no_intra_refresh: true, avcc_fallback: false, no_reconnect: false };
        let caps = args.capabilities(true);
        assert!(caps.audio_codecs.is_empty());
        assert_eq!(caps.preferred_profiles[0].codec, VideoCodec::H264);
        assert!(!caps.allow_intra_refresh);
        assert_eq!(caps.role, SessionRole::Control);
    }
}
