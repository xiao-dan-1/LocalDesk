//! Capture backend selection, platform adapters and host initialization.

use super::{CaptureSource, HostOptions, PreparedHost};
use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use localdesk_capture_linux::{WaylandConnectOptions, WaylandPipeWireCapturer};
#[cfg(target_os = "windows")]
use localdesk_capture_windows::{
    bgra_to_cf_dib, DxgiCapturer, WinClipboardChange, WindowsClipboard, WindowsInputInjector,
};
use localdesk_core::{
    ClipboardBackend, InputInjector, ScreenCapturer, SyntheticCapturer, VideoEncoder,
};
use localdesk_media::{DesktopEncoder, EncoderConfig, EncoderPreference};
use localdesk_proto::ChromaFormat;
use localdesk_transport::{HostIdentity, HostInfo, QuicHost};
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use tracing::info;
use tracing::warn;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResolvedCaptureSource {
    Wayland,
    Dxgi,
    Synthetic,
}

impl CaptureSource {
    pub(super) fn resolve(self) -> ResolvedCaptureSource {
        match self {
            #[cfg(target_os = "linux")]
            Self::Auto => ResolvedCaptureSource::Wayland,
            #[cfg(windows)]
            Self::Auto => ResolvedCaptureSource::Dxgi,
            #[cfg(not(any(target_os = "linux", windows)))]
            Self::Auto => ResolvedCaptureSource::Synthetic,
            Self::Wayland => ResolvedCaptureSource::Wayland,
            Self::Dxgi => ResolvedCaptureSource::Dxgi,
            Self::Synthetic => ResolvedCaptureSource::Synthetic,
        }
    }
}

pub async fn prepare_host(opts: HostOptions) -> Result<PreparedHost> {
    let resolved = opts.source.resolve();
    type CaptureBackends = (
        Box<dyn ScreenCapturer>,
        Option<Box<dyn InputInjector>>,
        Option<Box<dyn ClipboardBackend>>,
    );
    let (capturer, injector, clipboard): CaptureBackends = match resolved {
        ResolvedCaptureSource::Wayland => {
            #[cfg(target_os = "linux")]
            {
                if let Some(sel) = opts
                    .monitor
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if sel.eq_ignore_ascii_case("reselect") {
                        let removed = localdesk_capture_linux::clear_wayland_restore_tokens()?;
                        info!(target: super::LOG_TARGET,
                            removed,
                            "cleared saved Wayland restore tokens for --monitor reselect"
                        );
                    } else {
                        let available = localdesk_capture_linux::list_wayland_monitors()
                            .await
                            .ok()
                            .map(|ms| {
                                ms.into_iter()
                                    .map(|m| format!("[{}] {}", m.index, m.connector))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .unwrap_or_else(|| "unknown".to_string());
                        warn!(target: super::LOG_TARGET,
                            requested_monitor = sel,
                            available = %available,
                            "Wayland portal selects monitors interactively; pass --monitor reselect to reopen the GNOME portal picker"
                        );
                    }
                }
                let wl_opts = WaylandConnectOptions {
                    max_fps: opts.fps.max(1),
                    unattended: opts.unattended,
                };
                if opts.enable_input {
                    let (cap, inj, clip) =
                        WaylandPipeWireCapturer::connect_remote_desktop_with_clipboard_with_options_async(
                            wl_opts,
                        )
                        .await?;
                    let clip_box = clip.map(|c| Box::new(c) as Box<dyn ClipboardBackend>);
                    (Box::new(cap), Some(Box::new(inj)), clip_box)
                } else {
                    (
                        Box::new(WaylandPipeWireCapturer::connect_with_options_async(wl_opts).await?),
                        None,
                        None,
                    )
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                bail!("--source wayland is only supported on Linux");
            }
        }
        ResolvedCaptureSource::Dxgi => {
            #[cfg(target_os = "windows")]
            {
                let cap = DxgiCapturer::new_with_monitor(opts.monitor.as_deref())?;
                let (inj, clip) = if opts.enable_input {
                    (
                        Some(Box::new(WindowsInputInjector::new_shared(
                            cap.shared_monitor_bounds(),
                        )) as Box<dyn InputInjector>),
                        Some(Box::new(WindowsImageClipboardAdapter::new())
                            as Box<dyn ClipboardBackend>),
                    )
                } else {
                    (None, None)
                };
                (Box::new(cap), inj, clip)
            }
            #[cfg(not(target_os = "windows"))]
            {
                bail!("--source dxgi is only supported on Windows");
            }
        }
        ResolvedCaptureSource::Synthetic => (
            Box::new(SyntheticCapturer::new(opts.width, opts.height)),
            None,
            None,
        ),
    };

    let identity = if opts.ephemeral {
        let base = HostIdentity::generate().context("generate ephemeral host TLS identity")?;
        match opts.token_override {
            Some(tok) => {
                let trimmed = tok.trim().to_string();
                if trimmed.is_empty() {
                    bail!("--token must not be empty");
                }
                base.with_token(trimmed)
            }
            None => base,
        }
    } else if let Some(cfg_dir) = localdesk_transport::default_config_dir() {
        HostIdentity::load_or_generate(&cfg_dir, opts.token_override.as_deref())
            .context("load or generate persistent host TLS identity")?
    } else {
        HostIdentity::generate().context("generate host TLS identity")?
    };

    Ok(prepare_host_with_capturer_identity(PrepareHostParams {
        bind: opts.bind,
        capturer,
        encoder_pref: opts.encoder,
        chroma: opts.chroma,
        bitrate_kbps: opts.bitrate_kbps,
        fps: opts.fps,
        pace_to_fps: resolved == ResolvedCaptureSource::Synthetic,
        identity,
    })?
    .with_injector(injector)
    .with_clipboard(clipboard))
}

pub fn prepare_host_with_capturer(
    bind: SocketAddr,
    capturer: Box<dyn ScreenCapturer>,
    encoder_pref: EncoderPreference,
    chroma: ChromaFormat,
    bitrate_kbps: u32,
    fps: u32,
    pace_to_fps: bool,
) -> Result<PreparedHost> {
    let identity = HostIdentity::generate().context("generate host TLS identity")?;
    prepare_host_with_capturer_identity(PrepareHostParams {
        bind,
        capturer,
        encoder_pref,
        chroma,
        bitrate_kbps,
        fps,
        pace_to_fps,
        identity,
    })
}

struct PrepareHostParams {
    bind: SocketAddr,
    capturer: Box<dyn ScreenCapturer>,
    encoder_pref: EncoderPreference,
    chroma: ChromaFormat,
    bitrate_kbps: u32,
    fps: u32,
    pace_to_fps: bool,
    identity: HostIdentity,
}

fn prepare_host_with_capturer_identity(params: PrepareHostParams) -> Result<PreparedHost> {
    let PrepareHostParams {
        bind,
        mut capturer,
        encoder_pref,
        chroma,
        bitrate_kbps,
        fps,
        pace_to_fps,
        identity,
    } = params;
    let (cap_w, cap_h) = capturer.resolution();
    let mut encoder_cfg = EncoderConfig {
        allow_intra_refresh: true,
        width: cap_w,
        height: cap_h,
        fps,
        bitrate_kbps,
        preference: encoder_pref,
        chroma,
    };
    let supported_profiles = localdesk_media::probe_supported_profiles(encoder_pref, chroma);
    let encoder = DesktopEncoder::new(encoder_cfg).context("initialize video encoder")?;
    let supports_intra_refresh = encoder.backend().is_hardware();
    encoder_cfg.allow_intra_refresh = supports_intra_refresh;
    let capabilities = localdesk_transport::HostCapabilities {
        supported_profiles,
        supports_intra_refresh,
        allow_observe_only: false,
    };

    capturer.set_pinned_frame_pool(encoder.pinned_frame_pool());
    let (enc_w, enc_h) = encoder.output_resolution();
    let host_info = HostInfo {
        host_name: hostname_string(),
        width: enc_w,
        height: enc_h,
        codec: encoder.codec(),
        encoder_name: encoder.name().to_string(),
        chroma,
    };

    let quic_host = QuicHost::bind_with_capabilities(bind, identity, host_info, capabilities)?;
    Ok(PreparedHost {
        quic_host,
        capturer,
        encoder,
        encoder_cfg,
        encoder_observer: None,
        injector: None,
        clipboard: None,
        fps: fps.max(1),
        pace_to_fps,
    })
}

#[cfg(target_os = "windows")]
struct WindowsImageClipboardAdapter {
    inner: WindowsClipboard,
    pending_text: Option<String>,
    pending_png: Option<Vec<u8>>,
}

#[cfg(target_os = "windows")]
impl WindowsImageClipboardAdapter {
    fn new() -> Self {
        Self {
            inner: WindowsClipboard::new(),
            pending_text: None,
            pending_png: None,
        }
    }

    fn poll_once(&mut self) {
        if let Some(change) = self.inner.poll_local_change_item() {
            match change {
                WinClipboardChange::Text(text) => {
                    self.pending_text = Some(text);
                }
                WinClipboardChange::ImagePng(png) => {
                    self.pending_png = Some(png);
                }
                WinClipboardChange::ImageBgra {
                    width,
                    height,
                    bgra,
                } => match localdesk_media::encode_bgra_to_png(width, height, &bgra) {
                    Ok(png) => self.pending_png = Some(png),
                    Err(err) => {
                        warn!(target: super::LOG_TARGET, error = %err, "failed to encode CF_DIB clipboard image to PNG");
                    }
                },
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl ClipboardBackend for WindowsImageClipboardAdapter {
    fn set_text(&mut self, text: &str) -> Result<()> {
        self.inner.set_text(text)
    }

    fn poll_local_change(&mut self) -> Option<String> {
        self.poll_once();
        self.pending_text.take()
    }

    fn set_image_png(&mut self, png: &[u8]) -> Result<()> {
        let dib = localdesk_media::decode_png_to_bgra(png)
            .and_then(|(w, h, bgra)| bgra_to_cf_dib(w, h, &bgra))
            .ok();
        self.inner.set_image_png_and_dib(png, dib.as_deref())
    }

    fn poll_local_image_png(&mut self) -> Option<Vec<u8>> {
        self.poll_once();
        self.pending_png.take()
    }
}

fn hostname_string() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localdesk-host".to_string())
}
