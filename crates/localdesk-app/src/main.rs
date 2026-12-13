mod host;
mod observability;
mod telemetry_check;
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
    /// List available capture monitors (DXGI on Windows, Wayland Mutter on Linux).
    Monitors,
    /// Interactively authorize one or more Wayland monitors and update restore_token cleanly.
    AuthorizeMonitors(AuthorizeMonitorsArgs),
    /// Check Linux Wayland unattended readiness (portal, restore_token, GDM unlock, systemd units).
    Doctor,
    /// Check real-session telemetry-*.jsonl against latency, HW codec, jitter, and loss gates.
    CheckTelemetry(CheckTelemetryArgs),
}

#[derive(Args)]
struct AuthorizeMonitorsArgs {
    /// Authorize ScreenCast capture only without RemoteDesktop keyboard/pointer input.
    #[arg(long, default_value_t = false)]
    view_only: bool,
}

#[derive(Args)]
struct CheckTelemetryArgs {
    /// Path to telemetry-*.jsonl (defaults to newest non-empty file in --log-dir or default log dir).
    #[arg(long)]
    file: Option<PathBuf>,
    /// Filter sessions by role (viewer or host).
    #[arg(long)]
    role: Option<String>,
    /// Filter sessions by session_id.
    #[arg(long)]
    session_id: Option<u64>,
    /// Filter sessions whose peer string contains this substring.
    #[arg(long)]
    peer: Option<String>,
    /// Evaluate the last N 5s interval windows instead of session_end summary.
    #[arg(long)]
    last_intervals: Option<usize>,
    /// Allow software encoder/decoder without failing HW acceleration checks.
    #[arg(long, default_value_t = false)]
    allow_sw: bool,
    /// Minimum active frames required for a valid check.
    #[arg(long, default_value_t = 30)]
    min_frames: u64,
    /// Minimum evaluated session/window duration in seconds.
    #[arg(long, default_value_t = 0)]
    min_duration_secs: u64,
    /// Maximum allowed encode latency P95 in ms.
    #[arg(long, default_value_t = 12.0)]
    max_encode_p95_ms: f64,
    /// Maximum allowed total latency P95 in ms (viewer only).
    #[arg(long, default_value_t = 25.0)]
    max_total_p95_ms: f64,
    /// Maximum allowed total latency P99 in ms (viewer only).
    #[arg(long, default_value_t = 40.0)]
    max_total_p99_ms: f64,
    /// Maximum allowed SDL present latency P95 in ms (viewer sdl mode only).
    #[arg(long, default_value_t = 8.0)]
    max_present_p95_ms: f64,
    /// Maximum allowed inter-frame jitter P95 in ms.
    #[arg(long, default_value_t = 15.0)]
    max_jitter_p95_ms: f64,
    /// Maximum allowed dropped frames.
    #[arg(long, default_value_t = 0)]
    max_dropped_frames: u64,
    /// Maximum allowed QUIC packet loss rate percentage.
    #[arg(long, default_value_t = 0.5)]
    max_loss_rate_pct: f64,
}

#[derive(Args)]
struct VerifyArgs {
    #[arg(long, value_enum, default_value = "auto")]
    encoder: EncoderArg,
    #[arg(long, default_value_t = 1920)]
    width: u32,
    #[arg(long, default_value_t = 1080)]
    height: u32,
    /// Fail verification if encoder or decoder falls back to software.
    #[arg(long, default_value_t = false)]
    require_hw: bool,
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
    /// Select capture monitor: Windows index/name/'primary', or Linux Wayland 'reselect'.
    #[arg(long)]
    monitor: Option<String>,
    /// Run in unattended service mode: never block on interactive portal consent or auto-delete restore_token.
    #[arg(long, default_value_t = false)]
    unattended: bool,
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
    /// Disable automatic reconnection on recoverable network drops or host restarts.
    #[arg(long, default_value_t = false)]
    no_reconnect: bool,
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
    if let Commands::CheckTelemetry(args) = cli.command {
        return telemetry_check::run_check_telemetry(telemetry_check::CheckTelemetryOptions {
            file: args.file,
            log_dir: cli.log_dir,
            role: args.role,
            session_id: args.session_id,
            peer: args.peer,
            last_intervals: args.last_intervals,
            allow_sw: args.allow_sw,
            min_frames: args.min_frames,
            min_duration_secs: args.min_duration_secs,
            max_encode_p95_ms: args.max_encode_p95_ms,
            max_total_p95_ms: args.max_total_p95_ms,
            max_total_p99_ms: args.max_total_p99_ms,
            max_present_p95_ms: args.max_present_p95_ms,
            max_jitter_p95_ms: args.max_jitter_p95_ms,
            max_dropped_frames: args.max_dropped_frames,
            max_loss_rate_pct: args.max_loss_rate_pct,
        });
    }
    if matches!(cli.command, Commands::GdmUnlockHelper) {
        #[cfg(target_os = "linux")]
        {
            use std::io::BufRead;
            let mut buf = String::new();
            if let Err(err) = std::io::stdin().lock().read_line(&mut buf) {
                eprintln!("failed to read password from stdin: {err}");
                std::process::exit(1);
            }
            while buf.ends_with(['\n', '\r']) {
                buf.pop();
            }
            let secret = host::PasswordScrub(buf);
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
    if matches!(cli.command, Commands::Monitors) {
        return run_monitors().await;
    }
    if let Commands::AuthorizeMonitors(args) = cli.command {
        return run_authorize_monitors(args.view_only).await;
    }
    if matches!(cli.command, Commands::Doctor) {
        return run_doctor().await;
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
                monitor: args.monitor,
                unattended: args.unattended,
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
                auto_reconnect: !args.no_reconnect && args.headless_frames.is_none(),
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
            let chroma_label = observability::chroma_tag(chroma);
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
                monitor: None,
                unattended: false,
            })
            .await?;

            let addr = prepared.local_addr()?;
            let fingerprint = prepared.fingerprint().to_string();
            let token = prepared.pairing_token().to_string();
            let encoder_label = format!("{} {}", prepared.encoder_name(), chroma_label);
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
                auto_reconnect: false,
            })
            .await
            .context("loopback viewer failed");

            stop.store(true, Ordering::Release);
            let _ = host_task.await;
            viewer_res
        }
        Commands::Verify(args) => {
            verify::run_verify(args.encoder.into(), args.width, args.height, args.require_hw).await
        }
        Commands::Monitors => {
            unreachable!("Monitors is handled before observability initialization")
        }
        Commands::AuthorizeMonitors(_) => {
            unreachable!("AuthorizeMonitors is handled before observability initialization")
        }
        Commands::Doctor => {
            unreachable!("Doctor is handled before observability initialization")
        }
        Commands::CheckTelemetry(_) => {
            unreachable!("CheckTelemetry is handled before observability initialization")
        }
        Commands::GdmUnlockHelper => {
            unreachable!("GdmUnlockHelper is handled before observability initialization")
        }
    }
}

async fn run_monitors() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let monitors = localdesk_capture_linux::list_wayland_monitors().await?;
        if monitors.is_empty() {
            println!("No active Wayland monitors reported by Mutter DisplayConfig.");
            return Ok(());
        }
        println!(
            "{:<5} {:<12} {:<24} {:<18} {:<12} {:<6} {}",
            "INDEX", "CONNECTOR", "MODEL", "MODE", "POSITION", "SCALE", "PRIMARY"
        );
        for m in &monitors {
            let model = format!("{} {}", m.vendor, m.product);
            let mode = format!("{}x{}@{:.3}Hz", m.width, m.height, m.refresh_hz);
            let pos = format!("{},{}", m.left, m.top);
            println!(
                "{:<5} {:<12} {:<24} {:<18} {:<12} {:<6.2} {}",
                m.index,
                m.connector,
                model.trim(),
                mode,
                pos,
                m.scale,
                if m.is_primary { "yes" } else { "no" }
            );
        }
        println!(
            "Note: GNOME Wayland ScreenCast selects monitors via the portal dialog; run `localdesk authorize-monitors` to update saved monitors cleanly, or `localdesk host --monitor reselect`."
        );
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        let monitors = localdesk_capture_windows::list_dxgi_monitors()?;
        if monitors.is_empty() {
            println!("No attached DXGI desktop monitors found.");
            return Ok(());
        }
        println!(
            "{:<5} {:<16} {:<32} {:<12} {:<12} {}",
            "INDEX", "NAME", "ADAPTER", "RESOLUTION", "POSITION", "PRIMARY"
        );
        for m in &monitors {
            let res = format!("{}x{}", m.bounds.width, m.bounds.height);
            let pos = format!("{},{}", m.bounds.left, m.bounds.top);
            println!(
                "{:<5} {:<16} {:<32} {:<12} {:<12} {}",
                m.index,
                m.name,
                m.adapter_name,
                res,
                pos,
                if m.is_primary { "yes" } else { "no" }
            );
        }
        println!(
            "Hint: pass `localdesk host --monitor <INDEX|NAME|primary>` (default selects primary)."
        );
        return Ok(());
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        println!("Monitor enumeration is only implemented on Linux (Wayland) and Windows (DXGI).");
        Ok(())
    }
}

async fn run_authorize_monitors(view_only: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let monitors = localdesk_capture_linux::authorize_wayland_monitors(!view_only).await?;
        println!("Authorized {} Wayland monitor(s):", monitors.len());
        for m in &monitors {
            println!(
                "  [{}] {} ({}x{}{})",
                m.index,
                m.name,
                m.width,
                m.height,
                if m.is_primary { ", primary" } else { "" }
            );
        }
        println!("Restart the background host service to apply the updated monitor token:");
        println!("  systemctl --user restart localdesk-host.service");
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = view_only;
        println!(
            "authorize-monitors is only needed on Linux Wayland; Windows DXGI enumerates all monitors automatically."
        );
        Ok(())
    }
}

async fn run_doctor() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let r = localdesk_capture_linux::inspect_wayland_unattended_readiness().await;
        let mut fail_count = 0usize;
        let mut warn_count = 0usize;

        println!("LocalDesk Linux Wayland Unattended Doctor");
        println!("-----------------------------------------");

        let is_wayland = r.session_type.as_deref() == Some("wayland") && r.wayland_display.is_some();
        if is_wayland {
            println!(
                "[PASS] Graphical session: XDG_SESSION_TYPE=wayland, WAYLAND_DISPLAY={}",
                r.wayland_display.as_deref().unwrap_or("")
            );
        } else {
            fail_count += 1;
            println!(
                "[FAIL] Graphical session: XDG_SESSION_TYPE={}, WAYLAND_DISPLAY={} (run inside a GNOME Wayland user session)",
                r.session_type.as_deref().unwrap_or("<unset>"),
                r.wayland_display.as_deref().unwrap_or("<unset>")
            );
        }

        if r.portal_reachable {
            println!("[PASS] Desktop portal: org.freedesktop.portal.Desktop reachable on session D-Bus");
        } else {
            fail_count += 1;
            println!("[FAIL] Desktop portal: org.freedesktop.portal.Desktop not reachable on session D-Bus");
        }

        let rd_path = r
            .rd_token
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unknown>".to_string());
        if r.rd_token.non_empty && r.rd_token.mode_0600_ok {
            println!("[PASS] RemoteDesktop restore_token: present and 0600 ({rd_path})");
        } else if r.rd_token.non_empty {
            warn_count += 1;
            println!("[WARN] RemoteDesktop restore_token: present at {rd_path}, expected mode 0600");
        } else {
            fail_count += 1;
            println!(
                "[FAIL] RemoteDesktop restore_token missing ({rd_path}); run `localdesk host` interactively once in the desktop session and grant share consent"
            );
        }

        if r.sc_token.non_empty {
            let sc_path = r
                .sc_token
                .path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<unknown>".to_string());
            println!("[PASS] ScreenCast restore_token (screen-only fallback): present ({sc_path})");
        }

        match &r.monitors {
            Ok(ms) if !ms.is_empty() => {
                let summary: Vec<String> = ms
                    .iter()
                    .map(|m| format!("{} ({}x{})", m.connector, m.width, m.height))
                    .collect();
                println!("[PASS] Display outputs: {}", summary.join(", "));
            }
            Ok(_) => {
                fail_count += 1;
                println!("[FAIL] Display outputs: Mutter DisplayConfig reported 0 active monitors");
            }
            Err(err) => {
                warn_count += 1;
                println!("[WARN] Display outputs: failed to query Mutter DisplayConfig ({err})");
            }
        }

        if r.can_unlock_gdm {
            let lock_hint = match r.screen_locked {
                Some(true) => "currently locked",
                Some(false) => "currently unlocked",
                None => "lock state unknown",
            };
            println!("[PASS] GDM remote unlock: org.gnome.DisplayManager reachable ({lock_hint})");
        } else {
            warn_count += 1;
            println!("[WARN] GDM remote unlock: org.gnome.DisplayManager unavailable on system bus");
        }

        let host_enabled = r.host_service_enabled.as_deref().unwrap_or("unknown");
        let host_active = r.host_service_active.as_deref().unwrap_or("unknown");
        if host_enabled == "enabled" && host_active == "active" {
            println!("[PASS] systemd --user unit: localdesk-host.service is enabled & active");
        } else {
            warn_count += 1;
            println!(
                "[WARN] systemd --user unit: localdesk-host.service (enabled={host_enabled}, active={host_active}); install via ./scripts/install-linux-user-service.sh --install"
            );
        }

        let autologin_ok = match (&r.gdm_autologin, &r.current_user) {
            (Some(cfg), Some(user)) => cfg.enabled && cfg.user.as_deref() == Some(user.as_str()),
            (Some(cfg), None) => cfg.enabled && cfg.user.is_some(),
            _ => false,
        };
        let autolock_enabled = r.autolock_service_enabled.as_deref().unwrap_or("unknown");
        if autologin_ok && autolock_enabled == "enabled" {
            println!(
                "[PASS] Cold-reboot auto-login + lock: GDM AutomaticLogin={} and localdesk-autolock.service enabled",
                r.gdm_autologin
                    .as_ref()
                    .and_then(|c| c.user.as_deref())
                    .unwrap_or("<user>")
            );
        } else {
            warn_count += 1;
            let conf_str = r
                .gdm_conf_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "/etc/gdm3/custom.conf".to_string());
            println!(
                "[WARN] Cold-reboot auto-login + lock incomplete (GDM autologin={}, localdesk-autolock.service={autolock_enabled}); for headless reboot recovery, enable AutomaticLogin in {conf_str} and install --with-autolock",
                if autologin_ok { "ok" } else { "not configured" }
            );
        }

        println!("-----------------------------------------");
        println!("Summary: {fail_count} blocking failure(s), {warn_count} warning(s)");
        if fail_count > 0 {
            anyhow::bail!("doctor found {fail_count} blocking issue(s)");
        }
        return Ok(());
    }

    #[cfg(not(target_os = "linux"))]
    {
        println!("`localdesk doctor` Wayland unattended checks apply only to Linux.");
        Ok(())
    }
}
