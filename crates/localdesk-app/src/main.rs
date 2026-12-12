mod host;
mod observability;
mod verify;
mod viewer;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use host::{prepare_host, run_host, serve_single_session, CaptureSource, HostOptions};
use localdesk_media::EncoderPreference;
use localdesk_proto::ChromaFormat;
use viewer::{run_unlock, run_viewer, UnlockOptions, ViewerOptions};

#[derive(Parser)]
#[command(
    name = "localdesk",
    version,
    about = "Low-latency LAN remote desktop for Linux and Windows"
)]
struct Cli {
    /// Minimum log level or filter directive (e.g. error, warn, info, debug, trace).
    #[arg(long, global = true)]
    log_level: Option<String>,
    /// Directory for rotating log files and telemetry JSONL output.
    #[arg(long, global = true)]
    log_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SourceArg {
    Auto,
    Wayland,
    Dxgi,
    Synthetic,
}

impl From<SourceArg> for CaptureSource {
    fn from(value: SourceArg) -> Self {
        match value {
            SourceArg::Auto => CaptureSource::Auto,
            SourceArg::Wayland => CaptureSource::Wayland,
            SourceArg::Dxgi => CaptureSource::Dxgi,
            SourceArg::Synthetic => CaptureSource::Synthetic,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EncoderArg {
    Auto,
    #[value(name = "hevc-nvenc")]
    HevcNvenc,
    Nvenc,
    X264,
}

impl From<EncoderArg> for EncoderPreference {
    fn from(value: EncoderArg) -> Self {
        match value {
            EncoderArg::Auto => EncoderPreference::Auto,
            EncoderArg::HevcNvenc => EncoderPreference::HevcNvenc,
            EncoderArg::Nvenc => EncoderPreference::Nvenc,
            EncoderArg::X264 => EncoderPreference::X264,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ChromaArg {
    #[value(name = "420")]
    Yuv420,
    #[value(name = "444")]
    Yuv444,
}

impl From<ChromaArg> for ChromaFormat {
    fn from(value: ChromaArg) -> Self {
        match value {
            ChromaArg::Yuv420 => ChromaFormat::Yuv420,
            ChromaArg::Yuv444 => ChromaFormat::Yuv444,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    Host(HostArgs),
    Viewer(ViewerArgs),
    /// Unlock a locked Linux GNOME Wayland host via GDM out-of-band reauthentication.
    Unlock(UnlockArgs),
    /// Internal helper invoked via `systemd-run --user` for GDM reauthentication.
    #[command(name = "__gdm-unlock-helper", hide = true)]
    GdmUnlockHelper,
    Loopback(LoopbackArgs),
    Verify(VerifyArgs),
}

#[derive(Args)]
struct VerifyArgs {
    #[arg(long, value_enum, default_value = "auto")]
    encoder: EncoderArg,
    #[arg(long, default_value_t = 1920)]
    width: u32,
    #[arg(long, default_value_t = 1080)]
    height: u32,
}

#[derive(Args)]
struct HostArgs {
    #[arg(long, default_value = "0.0.0.0:9443")]
    bind: SocketAddr,
    #[arg(long, value_enum, default_value = "auto")]
    source: SourceArg,
    #[arg(long, default_value_t = 1280)]
    width: u32,
    #[arg(long, default_value_t = 720)]
    height: u32,
    #[arg(long, value_enum, default_value = "auto")]
    encoder: EncoderArg,
    #[arg(long, value_enum, default_value = "444")]
    chroma: ChromaArg,
    #[arg(long, default_value_t = 12000)]
    bitrate: u32,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Disable remote input injection (screen-only host).
    #[arg(long, default_value_t = false)]
    no_input: bool,
    /// Override the pairing token instead of using/generating the saved token.
    #[arg(long)]
    token: Option<String>,
    /// Use an ephemeral one-time TLS identity and token instead of persisting to config.
    #[arg(long, default_value_t = false)]
    ephemeral: bool,
}

#[derive(Args)]
struct ViewerArgs {
    #[arg(long)]
    addr: SocketAddr,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long)]
    token: Option<String>,
    /// Trust On First Use: pin and save the host certificate on first connection.
    #[arg(long, default_value_t = false)]
    tofu: bool,
    #[arg(long)]
    headless_frames: Option<usize>,
    /// Disable local mouse/keyboard capture and forwarding.
    #[arg(long, default_value_t = false)]
    no_input: bool,
}

#[derive(Args)]
struct UnlockArgs {
    #[arg(long)]
    addr: SocketAddr,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long)]
    token: Option<String>,
    /// Trust On First Use: pin and save the host certificate on first connection.
    #[arg(long, default_value_t = false)]
    tofu: bool,
}

#[derive(Args)]
struct LoopbackArgs {
    #[arg(long, value_enum, default_value = "auto")]
    source: SourceArg,
    #[arg(long, default_value_t = 1280)]
    width: u32,
    #[arg(long, default_value_t = 720)]
    height: u32,
    #[arg(long, value_enum, default_value = "auto")]
    encoder: EncoderArg,
    #[arg(long, value_enum, default_value = "444")]
    chroma: ChromaArg,
    #[arg(long, default_value_t = 12000)]
    bitrate: u32,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    #[arg(long)]
    headless_frames: Option<usize>,
    /// Opt-in to input forwarding in single-machine loopback mode.
    #[arg(long, default_value_t = false)]
    enable_input: bool,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    localdesk_capture_windows::enable_dpi_awareness();

    let cli = Cli::parse();
    if matches!(cli.command, Commands::GdmUnlockHelper) {
        #[cfg(target_os = "linux")]
        {
            use std::io::BufRead;
            struct HelperSecret(String);
            impl Drop for HelperSecret {
                fn drop(&mut self) {
                    // Safety: filling UTF-8 string storage with 0x00 keeps valid ASCII bytes before dropping.
                    unsafe {
                        self.0.as_bytes_mut().fill(0);
                    }
                    std::sync::atomic::compiler_fence(Ordering::SeqCst);
                }
            }
            let mut buf = String::new();
            if let Err(err) = std::io::stdin().lock().read_line(&mut buf) {
                eprintln!("failed to read password from stdin: {err}");
                std::process::exit(1);
            }
            while buf.ends_with(['\n', '\r']) {
                buf.pop();
            }
            let secret = HelperSecret(buf);
            match localdesk_capture_linux::unlock_via_gdm_direct(&secret.0).await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            eprintln!("GDM unlock helper is only supported on Linux");
            std::process::exit(1);
        }
    }

    let _obs_guard =
        observability::init_observability(cli.log_level.as_deref(), cli.log_dir.clone())?;

    match cli.command {
        Commands::Host(args) => {
            run_host(HostOptions {
                bind: args.bind,
                source: args.source.into(),
                width: args.width,
                height: args.height,
                encoder: args.encoder.into(),
                chroma: args.chroma.into(),
                bitrate_kbps: args.bitrate,
                fps: args.fps,
                enable_input: !args.no_input,
                token_override: args.token,
                ephemeral: args.ephemeral,
            })
            .await
        }
        Commands::Viewer(args) => {
            run_viewer(ViewerOptions {
                addr: args.addr,
                fingerprint: args.fingerprint,
                token: args.token,
                tofu: args.tofu,
                persist_known_host: true,
                headless_frames: args.headless_frames,
                encoder_label: "h264".to_string(),
                enable_input: !args.no_input,
            })
            .await
        }
        Commands::Unlock(args) => {
            run_unlock(UnlockOptions {
                addr: args.addr,
                fingerprint: args.fingerprint,
                token: args.token,
                tofu: args.tofu,
                persist_known_host: true,
            })
            .await
        }
        Commands::Loopback(args) => {
            let chroma: ChromaFormat = args.chroma.into();
            let chroma_tag = match chroma {
                ChromaFormat::Yuv420 => "4:2:0",
                ChromaFormat::Yuv444 => "4:4:4",
            };
            let prepared = prepare_host(HostOptions {
                bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                source: args.source.into(),
                width: args.width,
                height: args.height,
                encoder: args.encoder.into(),
                chroma,
                bitrate_kbps: args.bitrate,
                fps: args.fps,
                enable_input: args.enable_input,
                token_override: None,
                ephemeral: true,
            })
            .await?;

            let addr = prepared.local_addr()?;
            let fingerprint = prepared.fingerprint().to_string();
            let token = prepared.pairing_token().to_string();
            let encoder_label = format!("{} {}", prepared.encoder_name(), chroma_tag);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_host = Arc::clone(&stop);

            let host_task = tokio::spawn(async move {
                if let Err(err) = serve_single_session(prepared, stop_host).await {
                    tracing::warn!(error = %err, "loopback host ended with error");
                }
            });

            let viewer_res = run_viewer(ViewerOptions {
                addr,
                fingerprint: Some(fingerprint),
                token: Some(token),
                tofu: false,
                persist_known_host: false,
                headless_frames: args.headless_frames,
                encoder_label,
                enable_input: args.enable_input,
            })
            .await
            .context("loopback viewer failed");

            stop.store(true, Ordering::Release);
            let _ = host_task.await;
            viewer_res
        }
        Commands::Verify(args) => {
            verify::run_verify(args.encoder.into(), args.width, args.height).await
        }
        Commands::GdmUnlockHelper => {
            unreachable!("GdmUnlockHelper is handled before observability initialization")
        }
    }
}
