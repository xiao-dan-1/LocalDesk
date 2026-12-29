mod abr;
mod capture_loop;
mod control_ipc;
pub use control_ipc::HostControlIpcMode;
mod delivery;
mod input;
mod prepare;
mod session;
mod telemetry;
mod video_link;
#[cfg(test)]
mod tests;
mod unlock;

use anyhow::{Context, Result};
use capture_loop::serve_sessions_inner;
use localdesk_core::{ClipboardBackend, InputInjector, ScreenCapturer, VideoEncoder};
use localdesk_media::{DesktopEncoder, EncoderConfig, EncoderPreference};
use localdesk_proto::{ChromaFormat, ControlMsg, MonitorInfoMsg};
use localdesk_transport::QuicHost;
pub use prepare::{prepare_host, prepare_host_with_capturer};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::info;
pub(crate) use unlock::PasswordScrub;

// Keep the original host target for tracing filters across submodules.
const LOG_TARGET: &str = module_path!();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSource {
    Auto,
    Wayland,
    Dxgi,
    Synthetic,
}

#[derive(Clone)]
pub struct HostOptions {
    pub bind: SocketAddr,
    pub source: CaptureSource,
    pub width: u32,
    pub height: u32,
    pub encoder: EncoderPreference,
    pub chroma: ChromaFormat,
    pub bitrate_kbps: u32,
    pub fps: u32,
    pub enable_input: bool,
    pub token_override: Option<String>,
    pub ephemeral: bool,
    pub control_ipc: HostControlIpcMode,
    pub monitor: Option<String>,
    pub unattended: bool,
}

impl std::fmt::Debug for HostOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostOptions")
            .field("bind", &self.bind)
            .field("source", &self.source)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("encoder", &self.encoder)
            .field("chroma", &self.chroma)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("fps", &self.fps)
            .field("enable_input", &self.enable_input)
            .field(
                "token_override",
                &self.token_override.as_ref().map(|_| "<redacted>"),
            )
            .field("ephemeral", &self.ephemeral)
            .field("monitor", &self.monitor)
            .field("unattended", &self.unattended)
            .finish()
    }
}

type EncoderObserver = Box<dyn FnMut(&DesktopEncoder) + Send>;

pub struct PreparedHost {
    pub quic_host: QuicHost,
    pub capturer: Box<dyn ScreenCapturer>,
    pub encoder: DesktopEncoder,
    pub encoder_cfg: EncoderConfig,
    pub(crate) encoder_observer: Option<EncoderObserver>,
    pub injector: Option<Box<dyn InputInjector>>,
    pub clipboard: Option<Box<dyn ClipboardBackend>>,
    pub fps: u32,
    pub pace_to_fps: bool,
}

impl PreparedHost {
    pub fn with_injector(mut self, injector: Option<Box<dyn InputInjector>>) -> Self {
        self.injector = injector;
        self
    }

    pub fn with_clipboard(mut self, clipboard: Option<Box<dyn ClipboardBackend>>) -> Self {
        self.clipboard = clipboard;
        self
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.quic_host.local_addr()
    }

    pub fn fingerprint(&self) -> &str {
        &self.quic_host.identity().fingerprint_sha256
    }

    pub fn pairing_token(&self) -> &str {
        &self.quic_host.identity().pairing_token
    }

    pub fn encoder_name(&self) -> &'static str {
        self.encoder.name()
    }
}

fn announce(
    prepared: &PreparedHost,
    addr: SocketAddr,
) -> Result<localdesk_transport::lan_mdns::MdnsResponder> {
    use localdesk_transport::lan_mdns::{
        MdnsResponder, MdnsServiceInfo, ShortFingerprint, BIND, MULTICAST,
    };
    let mut ips = localdesk_control::identity::detect_lan_ipv4_addrs();
    ips.retain(|ip| addr.ip().is_unspecified() || addr.ip() == *ip);
    ips.truncate(8);
    let fp = ShortFingerprint::new(
        prepared
            .fingerprint()
            .get(..12)
            .context("missing fingerprint")?,
    )?;
    let info = MdnsServiceInfo::new(
        &prepared.quic_host.host_info().host_name,
        addr.port(),
        fp,
        ips,
    )?;
    MdnsResponder::start(info, BIND, MULTICAST)
}

pub async fn run_host(opts: HostOptions, no_mdns: bool) -> Result<()> {
    let broadcast = !opts.ephemeral
        && !opts.bind.ip().is_loopback()
        && !no_mdns
        && std::env::var_os("LOCALDESK_NO_MDNS").is_none_or(|v| v != "1");
    let config_dir = if opts.ephemeral {
        None
    } else {
        localdesk_transport::default_config_dir()
    };
    let persistent = config_dir.is_some();
    let control = control_ipc::ControlConfig { mode: opts.control_ipc.clone(), config_dir };
    let print_ephemeral = opts.ephemeral && control.mode == HostControlIpcMode::Disabled;
    let prepared = prepare_host(opts).await?;
    let addr = prepared.local_addr()?;
    println!("LocalDesk Host listening on {addr} (persistent_identity={persistent})");
    println!("Encoder: {}", prepared.encoder_name());
    println!("Fingerprint: {}", prepared.fingerprint());
    if print_ephemeral {
        // Existing ephemeral, IPC-free consumers pair via the parent's stdout pipe.
        println!("Pairing Token: {}", prepared.pairing_token());
    } else if persistent {
        println!("Pairing Token: <hidden; run 'localdesk host-ctl pairing' to display>");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop_sig = Arc::clone(&stop);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("received Ctrl+C (SIGINT); shutting down LocalDesk Host");
                }
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    info!("received SIGTERM; shutting down LocalDesk Host");
                }
            }
        }
        #[cfg(not(unix))]
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("received Ctrl+C; shutting down LocalDesk Host");
        }
        stop_sig.store(true, Ordering::Release);
    });
    let responder = broadcast
        .then(|| announce(&prepared, addr))
        .and_then(|result| {
            result
                .map_err(|e| tracing::warn!(%e,"mDNS unavailable"))
                .ok()
        });
    let result = serve_sessions_inner(prepared, stop, false, control).await;
    if let Some(server) = responder {
        server.shutdown().await;
    }
    result
}

pub async fn serve_single_session(prepared: PreparedHost, stop: Arc<AtomicBool>) -> Result<()> {
    serve_sessions_inner(prepared, stop, true, Default::default()).await
}

/// Runs a persistent multi-session Host lifecycle: capture, encoder, and input
/// injector outlive individual Viewer connections, invalid pairing tokens are
/// rejected without stopping the Host, and a newly authenticated Viewer cleanly
/// takes over any active session while guaranteeing anti-stuck-key release.
pub async fn serve_sessions(prepared: PreparedHost, stop: Arc<AtomicBool>) -> Result<()> {
    serve_sessions_inner(prepared, stop, false, Default::default()).await
}

pub(crate) fn is_host_control_proto_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.is::<localdesk_proto::ProtoError>())
}

fn build_monitor_list_msg(capturer: &dyn ScreenCapturer) -> ControlMsg {
    let (monitors, active_index) = capturer.monitors();
    ControlMsg::MonitorList {
        monitors: monitors
            .into_iter()
            .map(|m| MonitorInfoMsg {
                index: m.index as u32,
                name: m.name,
                width: m.width,
                height: m.height,
                is_primary: m.is_primary,
            })
            .collect(),
        active_index: active_index as u32,
    }
}
