mod bench_suite;
use localdesk_transport::bulk;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod cuda_gl;
use localdesk_transport::deadline;
mod decode_profile;
mod host;
#[cfg(target_os = "linux")]
mod linux_clipboard;
mod observability;
mod osd;
mod osd_font;
use localdesk_transport::pli;
mod sys_metrics;
mod statistics;
mod telemetry_analyze;
mod telemetry_check;
mod verify;
mod viewer;
mod viewport;
#[cfg(target_os = "windows")]
mod win_console;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use host::{prepare_host, run_host, serve_single_session, CaptureSource, HostOptions};
use localdesk_media::EncoderPreference;
use localdesk_proto::ChromaFormat;
use localdesk_transport::KnownHosts;
use localdesk_control::hosts::{self, format_hosts_table, load_default_known_hosts};
use localdesk_control::{doctor, monitors};
use localdesk_control::ipc::{ControlEndpoint, HostControlClient};
use localdesk_control::protocol::{ControlRequest, ControlResponse, ControlPayload};
use observability::ConsoleLog;
use viewer::{run_bench_remote, run_unlock, run_viewer, BenchRemoteOptions, UnlockOptions, ViewerOptions};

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
    /// Control the authenticated local Host.
    HostCtl(HostCtlArgs),
    Host(HostArgs),
    Viewer(ViewerArgs),
    /// Unlock a locked Linux GNOME Wayland host via GDM out-of-band reauthentication.
    Unlock(UnlockArgs),
    #[command(name = "__display-restore-watchdog", hide = true)]
    DisplayRestoreWatchdog {
        #[arg(long)]
        mock_state_file: Option<PathBuf>,
    },
    /// Internal helper invoked via `systemd-run --user` for GDM reauthentication.
    #[command(name = "__gdm-unlock-helper", hide = true)]
    GdmUnlockHelper,
    Loopback(LoopbackArgs),
    Verify(VerifyArgs),
    /// Run unified reproducible benchmark suites (`local`, `remote`, `compare`).
    Bench(BenchArgs),
    /// Run deterministic quantitative remote benchmark (Cursor-RTT, Motion-to-Photon, 60Hz smoothness).
    BenchRemote(BenchRemoteArgs),
    /// List available capture monitors (DXGI on Windows, Wayland Mutter on Linux).
    Monitors,
    /// Interactively authorize one or more Wayland monitors and update restore_token cleanly.
    AuthorizeMonitors(AuthorizeMonitorsArgs),
    /// Check Linux Wayland unattended readiness (portal, restore_token, GDM unlock, systemd units).
    Doctor,
    /// Check real-session telemetry-*.jsonl against latency, HW codec, jitter, and loss gates.
    CheckTelemetry(CheckTelemetryArgs),
    /// Analyze telemetry-*.jsonl to attribute bottlenecks and compare two runs with a noise floor.
    AnalyzeTelemetry(AnalyzeTelemetryArgs),
    /// Manage saved host profiles and aliases in known_hosts.
    Hosts(HostsArgs),
}

#[derive(Args)]
struct HostsArgs {
    #[command(subcommand)]
    action: Option<HostsAction>,
}

#[derive(Subcommand)]
enum HostsAction {
    /// List LAN address hints. Always verify the full certificate before pairing.
    Discover {
        #[arg(long,default_value_t=1500,value_parser=clap::value_parser!(u64).range(1..=30000))]
        timeout_ms: u64,
    },
    SetMac {
        target: String,
        mac: String,
    },
    Wake {
        target: String,
    },
    /// List saved hosts, aliases, and SHA-256 certificate fingerprints (default).
    List,
    /// Assign a friendly alias to a saved host (e.g. `localdesk hosts alias 10.1.2.3:9443 msi`).
    Alias {
        /// Saved host IP:port or existing alias.
        target: String,
        /// Friendly alias (`1..=64` ASCII `[A-Za-z0-9._-]`).
        alias: String,
    },
    /// Remove the alias from a saved host.
    Unalias {
        /// Saved host IP:port or alias.
        target: String,
    },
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
    /// Permit malformed JSONL rows, still showing their count.
    #[arg(long)]
    allow_malformed: bool,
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
pub(crate) struct AnalyzeTelemetryArgs {
    /// Path to telemetry-*.jsonl (defaults to newest non-empty file in --log-dir or default log dir).
    #[arg(long)]
    pub(crate) file: Option<PathBuf>,
    /// Filter sessions by role (viewer or host).
    #[arg(long)]
    pub(crate) role: Option<String>,
    /// Filter sessions by session_id.
    #[arg(long)]
    pub(crate) session_id: Option<u64>,
    /// Baseline telemetry file to compare against the analyzed file.
    #[arg(long)]
    pub(crate) compare: Option<PathBuf>,
    /// Print a single JSON document to stdout.
    #[arg(long, default_value_t = false)]
    pub(crate) json: bool,
    /// Exit non-zero when compare mode reports a regression outside the noise floor.
    #[arg(long, default_value_t = false)]
    pub(crate) fail_on_regression: bool,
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
struct HostCtlArgs {
    /// Override the local socket or pipe name.
    #[arg(long)]
    socket: Option<String>,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: HostCtlAction,
}

#[derive(Subcommand)]
enum HostCtlAction {
    Status,
    /// Explicitly display the current pairing token.
    Pairing,
    SwitchMonitor { index: u32 },
    RotateToken {
        #[arg(long)]
        kick: bool,
    },
    DisconnectViewer,
    Shutdown,
}

#[derive(Args)]
struct HostArgs {
    /// Do not announce this host on the local network.
    #[arg(long)]
    no_mdns: bool,
    /// Local control socket or pipe. Use off to disable.
    #[arg(long, value_name = "PATH|off")]
    control_ipc: Option<String>,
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
    /// Bind an authenticated local control socket or named pipe.
    #[arg(long, value_name = "PATH")]
    control_ipc: Option<String>,
    /// Read the pairing token from the first line of standard input.
    #[arg(long, default_value_t = false, conflicts_with = "token")]
    token_stdin: bool,
    /// Temporarily match a compatible Windows host to this display's physical mode.
    #[arg(long, default_value_t = false)]
    match_resolution: bool,
    /// Host IP:port or saved alias from known_hosts (alternative to --addr).
    #[arg(value_name = "TARGET")]
    target: Option<String>,
    /// Host IP:port or saved alias.
    #[arg(long, value_name = "TARGET")]
    addr: Option<String>,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long)]
    token: Option<String>,
    /// Assign or update a friendly alias in known_hosts on connect.
    #[arg(long)]
    alias: Option<String>,
    /// Trust On First Use: pin and save the host certificate on first connection.
    #[arg(long, default_value_t = false)]
    tofu: bool,
    /// Start Viewer in borderless desktop fullscreen mode (`Ctrl+Shift+F` toggles).
    #[arg(long, default_value_t = false)]
    fullscreen: bool,
    /// Show the real-time OSD diagnostics overlay on startup (`Ctrl+Shift+I` toggles).
    #[arg(long, default_value_t = false)]
    osd: bool,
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
    /// Read the pairing token from the first line of standard input.
    #[arg(long, default_value_t = false, conflicts_with = "token")]
    token_stdin: bool,
    /// Host IP:port or saved alias from known_hosts (alternative to --addr).
    #[arg(value_name = "TARGET")]
    target: Option<String>,
    /// Host IP:port or saved alias.
    #[arg(long, value_name = "TARGET")]
    addr: Option<String>,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long)]
    token: Option<String>,
    /// Assign or update a friendly alias in known_hosts on connect.
    #[arg(long)]
    alias: Option<String>,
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

#[derive(Args)]
struct BenchRemoteArgs {
    /// Host IP:port or saved alias from known_hosts (alternative to --addr).
    #[arg(value_name = "TARGET")]
    target: Option<String>,
    /// Host IP:port or saved alias.
    #[arg(long, value_name = "TARGET")]
    addr: Option<String>,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long)]
    token: Option<String>,
    /// Read a single pairing token from stdin.
    #[arg(long, conflicts_with = "token")]
    token_stdin: bool,
    /// Duration of sustained 60Hz smoothness phase in seconds.
    #[arg(long, default_value_t = 10)]
    duration_secs: u64,
    /// Number of Cursor-RTT round-trip probes.
    #[arg(long, default_value_t = 60)]
    cursor_probes: usize,
    /// Number of Motion-to-Photon color-flip probes.
    #[arg(long, default_value_t = 30)]
    mtp_probes: usize,
    /// Run without SDL2 window/presentation to isolate network+decode from display/upload.
    #[arg(long, default_value_t = false)]
    headless: bool,
    /// Output machine-readable JSON instead of formatted text.
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Args)]
struct BenchArgs {
    #[command(subcommand)]
    action: BenchAction,
}

#[derive(Subcommand)]
enum BenchAction {
    /// Deterministic local QUIC benchmark (quality, 4:4:4/4:2:0 latency, recovery, process resources).
    Local(BenchLocalArgs),
    /// Multi-round cross-machine live benchmark (Cursor-RTT, MTP, smoothness, dual resources).
    Remote(BenchRemoteSuiteArgs),
    /// Compare two unified benchmark JSON reports (`baseline.json` vs `candidate.json`).
    Compare(BenchCompareArgs),
}

#[derive(Args)]
struct BenchLocalArgs {
    #[arg(long, value_enum, default_value = "auto")]
    encoder: EncoderArg,
    #[arg(long, default_value_t = 1920)]
    width: u32,
    #[arg(long, default_value_t = 1080)]
    height: u32,
    /// Fail benchmark gates if encoder or decoder falls back to software.
    #[arg(long, default_value_t = false)]
    require_hw: bool,
    /// Number of deterministic local rounds to aggregate.
    #[arg(long, default_value_t = 3)]
    rounds: usize,
    /// Write structured unified JSON report to this path.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Print unified JSON report to stdout instead of formatted summary table.
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Args)]
struct BenchRemoteSuiteArgs {
    /// Host IP:port or saved alias from known_hosts (alternative to --addr).
    #[arg(value_name = "TARGET")]
    target: Option<String>,
    /// Host IP:port or saved alias.
    #[arg(long, value_name = "TARGET")]
    addr: Option<String>,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long)]
    token: Option<String>,
    /// Read a single pairing token from stdin.
    #[arg(long, conflicts_with = "token")]
    token_stdin: bool,
    /// Duration of sustained 60Hz smoothness phase per round in seconds.
    #[arg(long, default_value_t = 10)]
    duration_secs: u64,
    /// Cursor round trips per round. Use 0 to skip, otherwise each round needs a sample.
    #[arg(long, default_value_t = 60)]
    cursor_probes: usize,
    /// Color flips per round. Use 0 to skip, otherwise each round needs a sample.
    #[arg(long, default_value_t = 30)]
    mtp_probes: usize,
    /// Run without SDL2 window/presentation to isolate network+decode from display/upload.
    #[arg(long, default_value_t = false)]
    headless: bool,
    /// Number of remote rounds to run and aggregate.
    #[arg(long, default_value_t = 3)]
    rounds: usize,
    /// Fail benchmark gates if encoder or decoder falls back to software.
    #[arg(long, default_value_t = false)]
    require_hw: bool,
    /// Optional SSH host alias (e.g. `g16`) to probe remote Host CPU/RSS/GPU/NVENC resources.
    #[arg(long)]
    host_ssh: Option<String>,
    /// Write structured unified JSON report to this path.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Print unified JSON report to stdout instead of formatted summary table.
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Args)]
struct BenchCompareArgs {
    baseline: PathBuf,
    candidate: PathBuf,
    /// Exit non-zero for incomplete comparisons, failed candidate gates or regressions.
    #[arg(long, default_value_t = false)]
    fail_on_regression: bool,
    /// Print machine-readable JSON comparison instead of table.
    #[arg(long, default_value_t = false)]
    json: bool,
}

enum Dispatch {
    Immediate(ImmediateCommand),
    Observed(ObservedCommand),
}

enum ImmediateCommand {
    HostCtl(HostCtlArgs),
    BenchCompare(BenchCompareArgs),
    CheckTelemetry(CheckTelemetryArgs),
    AnalyzeTelemetry(AnalyzeTelemetryArgs),
    GdmUnlockHelper,
    DisplayRestoreWatchdog(Option<PathBuf>),
    Monitors,
    AuthorizeMonitors(AuthorizeMonitorsArgs),
    Doctor,
    Hosts(HostsArgs),
}

enum ObservedCommand {
    Host(HostArgs),
    Viewer(ViewerArgs),
    Unlock(UnlockArgs),
    Loopback(LoopbackArgs),
    Verify(VerifyArgs),
    BenchLocal(BenchLocalArgs),
    BenchRemoteSuite(BenchRemoteSuiteArgs),
    BenchRemote(BenchRemoteArgs),
}

impl Commands {
    fn classify(self) -> Dispatch {
        use Dispatch::{Immediate, Observed};
        match self {
            Self::HostCtl(args) => Immediate(ImmediateCommand::HostCtl(args)),
            Self::Host(args) => Observed(ObservedCommand::Host(args)),
            Self::Viewer(args) => Observed(ObservedCommand::Viewer(args)),
            Self::Unlock(args) => Observed(ObservedCommand::Unlock(args)),
            Self::Loopback(args) => Observed(ObservedCommand::Loopback(args)),
            Self::Verify(args) => Observed(ObservedCommand::Verify(args)),
            Self::BenchRemote(args) => Observed(ObservedCommand::BenchRemote(args)),
            Self::Bench(args) => match args.action {
                BenchAction::Local(args) => Observed(ObservedCommand::BenchLocal(args)),
                BenchAction::Remote(args) => Observed(ObservedCommand::BenchRemoteSuite(args)),
                BenchAction::Compare(args) => Immediate(ImmediateCommand::BenchCompare(args)),
            },
            Self::CheckTelemetry(args) => Immediate(ImmediateCommand::CheckTelemetry(args)),
            Self::AnalyzeTelemetry(args) => Immediate(ImmediateCommand::AnalyzeTelemetry(args)),
            Self::DisplayRestoreWatchdog { mock_state_file } => {
                Immediate(ImmediateCommand::DisplayRestoreWatchdog(mock_state_file))
            }
            Self::GdmUnlockHelper => Immediate(ImmediateCommand::GdmUnlockHelper),
            Self::Monitors => Immediate(ImmediateCommand::Monitors),
            Self::AuthorizeMonitors(args) => Immediate(ImmediateCommand::AuthorizeMonitors(args)),
            Self::Doctor => Immediate(ImmediateCommand::Doctor),
            Self::Hosts(args) => Immediate(ImmediateCommand::Hosts(args)),
        }
    }

    fn console_log(&self) -> ConsoleLog {
        let json = match self {
            Self::HostCtl(args) => args.json,
            Self::BenchRemote(args) => args.json,
            Self::AnalyzeTelemetry(args) => args.json,
            Self::Bench(args) => match &args.action {
                BenchAction::Local(local) => local.json,
                BenchAction::Remote(remote) => remote.json,
                BenchAction::Compare(compare) => compare.json,
            },
            _ => false,
        };
        if json {
            ConsoleLog::Stderr
        } else {
            ConsoleLog::Stdout
        }
    }
}

#[cfg(target_os = "linux")]
fn command_wants_viewer_gpu(cmd: &Commands) -> bool {
    match cmd {
        Commands::Viewer(args) => args.headless_frames.is_none(),
        Commands::BenchRemote(args) => !args.headless,
        Commands::Bench(BenchArgs {
            action: BenchAction::Remote(args),
        }) => !args.headless,
        Commands::Loopback(args) => args.headless_frames.is_none(),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn should_set_linux_viewer_wmclass(cmd: &Commands, value: Option<&std::ffi::OsStr>) -> bool {
    command_wants_viewer_gpu(cmd) && value.is_none_or(std::ffi::OsStr::is_empty)
}

#[cfg(target_os = "linux")]
fn maybe_set_linux_viewer_wmclass(cmd: &Commands) {
    use localdesk_control::icon::{DESKTOP_APP_ID, VIEWER_WMCLASS_KEYS};
    // SDL reads these with getenv during video initialization, before window creation.
    for key in VIEWER_WMCLASS_KEYS {
        if should_set_linux_viewer_wmclass(cmd, std::env::var_os(key).as_deref()) {
            std::env::set_var(key, DESKTOP_APP_ID);
        }
    }
}

#[cfg(target_os = "linux")]
fn should_enable_linux_optimus_prime(
    wants_viewer_gpu: bool,
    render_pref: Option<&str>,
    optimus_auto: Option<&str>,
    has_glx_vendor: bool,
    has_prime_offload: bool,
    has_nvidia_dev: bool,
    has_nvidia_glx_lib: bool,
) -> bool {
    if !wants_viewer_gpu || !has_nvidia_dev || !has_nvidia_glx_lib {
        return false;
    }
    if has_glx_vendor || has_prime_offload {
        return false;
    }
    if render_pref
        .map(|s| s.trim().eq_ignore_ascii_case("sdl"))
        .unwrap_or(false)
    {
        return false;
    }
    if optimus_auto
        .map(|s| {
            let v = s.trim();
            v == "0"
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("no")
                || v.eq_ignore_ascii_case("off")
        })
        .unwrap_or(false)
    {
        return false;
    }
    true
}

#[cfg(target_os = "linux")]
fn has_nvidia_glx_library() -> bool {
    use std::ffi::{c_char, c_int, c_void};
    const RTLD_LAZY: c_int = 0x1;
    extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }
    let h = unsafe { dlopen(c"libGLX_nvidia.so.0".as_ptr(), RTLD_LAZY) };
    if h.is_null() {
        return false;
    }
    unsafe {
        dlclose(h);
    }
    true
}

#[cfg(target_os = "linux")]
fn maybe_enable_linux_optimus_prime(cmd: &Commands) {
    let wants_gpu = command_wants_viewer_gpu(cmd);
    if !wants_gpu {
        return;
    }
    let render_pref = std::env::var("LOCALDESK_VIEWER_RENDER").ok();
    let optimus_auto = std::env::var("LOCALDESK_OPTIMUS_AUTO").ok();
    let has_glx_vendor = std::env::var_os("__GLX_VENDOR_LIBRARY_NAME").is_some();
    let has_prime_offload = std::env::var_os("__NV_PRIME_RENDER_OFFLOAD").is_some();
    let has_nvidia_dev = std::path::Path::new("/dev/nvidia0").exists();
    let has_nvidia_glx_lib = has_nvidia_dev && has_nvidia_glx_library();

    if should_enable_linux_optimus_prime(
        wants_gpu,
        render_pref.as_deref(),
        optimus_auto.as_deref(),
        has_glx_vendor,
        has_prime_offload,
        has_nvidia_dev,
        has_nvidia_glx_lib,
    ) {
        std::env::set_var("__NV_PRIME_RENDER_OFFLOAD", "1");
        std::env::set_var("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "windows")]
    localdesk_capture_windows::enable_dpi_awareness();

    let cli = Cli::parse();
    #[cfg(target_os = "linux")]
    {
        // Finish process environment changes before Tokio starts any worker threads.
        maybe_set_linux_viewer_wmclass(&cli.command);
        maybe_enable_linux_optimus_prime(&cli.command);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build Tokio runtime")
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("{err:#}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(async_main(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn async_main(cli: Cli) -> Result<()> {
    let console_log = cli.command.console_log();
    match cli.command.classify() {
        Dispatch::Immediate(command) => run_immediate(command, cli.log_dir).await,
        Dispatch::Observed(command) => {
            let _obs_guard = observability::init_observability(
                cli.log_level.as_deref(),
                cli.log_dir,
                console_log,
            )?;
            run_observed(command).await
        }
    }
}

async fn run_immediate(command: ImmediateCommand, log_dir: Option<PathBuf>) -> Result<()> {
    match command {
        ImmediateCommand::BenchCompare(args) => {
            bench_suite::run_bench_compare(bench_suite::BenchCompareOptions {
                baseline: args.baseline,
                candidate: args.candidate,
                fail_on_regression: args.fail_on_regression,
                json: args.json,
            })
        }
        ImmediateCommand::CheckTelemetry(args) => {
            telemetry_check::run_check_telemetry(telemetry_check::CheckTelemetryOptions {
                file: args.file,
                log_dir,
                role: args.role,
                session_id: args.session_id,
                peer: args.peer,
                last_intervals: args.last_intervals,
                allow_malformed: args.allow_malformed,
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
            })
        }
        ImmediateCommand::AnalyzeTelemetry(args) => {
            telemetry_analyze::run_analyze_telemetry(telemetry_analyze::AnalyzeOptions {
                file: args.file,
                log_dir,
                role: args.role,
                session_id: args.session_id,
                compare: args.compare,
                json: args.json,
                fail_on_regression: args.fail_on_regression,
            })
        }
        ImmediateCommand::DisplayRestoreWatchdog(path) => {
            localdesk_capture_windows::display_mode::watchdog::run(path.as_deref())
        }
        ImmediateCommand::GdmUnlockHelper => run_gdm_unlock_helper().await,
        ImmediateCommand::Monitors => run_monitors().await,
        ImmediateCommand::AuthorizeMonitors(args) => run_authorize_monitors(args.view_only).await,
        ImmediateCommand::Doctor => run_doctor().await,
        ImmediateCommand::HostCtl(args) => run_host_ctl(args).await,
        ImmediateCommand::Hosts(args) => run_hosts(args).await,
    }
}

pub(crate) struct PasswordScrub<'a>(pub(crate) &'a mut str);

impl Drop for PasswordScrub<'_> {
    fn drop(&mut self) {
        localdesk_proto::zeroize_volatile_str(self.0);
    }
}

async fn run_gdm_unlock_helper() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::io::BufRead;
        let mut buf = String::new();
        if let Err(err) = std::io::stdin().lock().read_line(&mut buf) {
            drop(PasswordScrub(&mut buf));
            return Err(anyhow::anyhow!("failed to read password from stdin: {err}"));
        }
        while buf.ends_with(['\n', '\r']) {
            buf.pop();
        }
        let secret = PasswordScrub(&mut buf);
        let result = localdesk_capture_linux::unlock_via_gdm_direct(secret.0).await;
        drop(secret);
        result.map_err(|err| anyhow::anyhow!("{err}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        anyhow::bail!("GDM unlock helper is only supported on Linux");
    }
}

async fn run_observed(command: ObservedCommand) -> Result<()> {
    match command {
        ObservedCommand::Host(args) => {
            run_host(
                HostOptions {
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
                    control_ipc: host::HostControlIpcMode::resolve(
                        args.control_ipc,
                        args.ephemeral,
                    ),
                    ephemeral: args.ephemeral,
                    monitor: args.monitor,
                    unattended: args.unattended,
                },
                args.no_mdns,
            )
            .await
        }
        ObservedCommand::Viewer(args) => {
            let kh = load_default_known_hosts()?;
            let addr = resolve_host_target(
                args.target.as_deref(),
                args.addr.as_deref(),
                kh.as_ref(),
            )?;
            run_viewer(ViewerOptions {
                control_ipc: args.control_ipc,
                addr,
                fingerprint: args.fingerprint,
                token: if args.token_stdin { Some(read_token_from_stdin()?) } else { args.token },
                alias: args.alias,
                tofu: args.tofu,
                persist_known_host: true,
                headless_frames: args.headless_frames,
                encoder_label: "h264".to_string(),
                enable_input: !args.no_input,
                auto_reconnect: !args.no_reconnect && args.headless_frames.is_none(),
                match_resolution: args.match_resolution,
                fullscreen: args.fullscreen,
                osd: args.osd,
            })
            .await
        }
        ObservedCommand::Unlock(args) => {
            let kh = load_default_known_hosts()?;
            let addr = resolve_host_target(
                args.target.as_deref(),
                args.addr.as_deref(),
                kh.as_ref(),
            )?;
            run_unlock(UnlockOptions {
                addr,
                fingerprint: args.fingerprint,
                token: if args.token_stdin { Some(read_token_from_stdin()?) } else { args.token },
                alias: args.alias,
                tofu: args.tofu,
                persist_known_host: true,
            })
            .await
        }
        ObservedCommand::Loopback(args) => {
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
                control_ipc: host::HostControlIpcMode::Disabled,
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
                control_ipc: None,
                addr,
                fingerprint: Some(fingerprint),
                token: Some(token),
                alias: None,
                tofu: false,
                persist_known_host: false,
                headless_frames: args.headless_frames,
                encoder_label,
                enable_input: args.enable_input,
                auto_reconnect: false,
                match_resolution: false,
                fullscreen: false,
                osd: false,
            })
            .await
            .context("loopback viewer failed");

            stop.store(true, Ordering::Release);
            let _ = host_task.await;
            viewer_res
        }
        ObservedCommand::Verify(args) => {
            verify::run_verify(args.encoder.into(), args.width, args.height, args.require_hw).await
        }
        ObservedCommand::BenchLocal(local_args) => {
            bench_suite::run_bench_local(bench_suite::BenchLocalOptions {
                encoder: local_args.encoder.into(),
                width: local_args.width,
                height: local_args.height,
                require_hw: local_args.require_hw,
                rounds: local_args.rounds,
                out: local_args.out,
                json: local_args.json,
            })
            .await
        }
        ObservedCommand::BenchRemoteSuite(remote_args) => {
            let kh = load_default_known_hosts()?;
            let addr = resolve_host_target(
                remote_args.target.as_deref(),
                remote_args.addr.as_deref(),
                kh.as_ref(),
            )?;
            bench_suite::run_bench_remote_suite(bench_suite::BenchRemoteSuiteOptions {
                addr,
                fingerprint: remote_args.fingerprint,
                token: if remote_args.token_stdin { Some(read_token_from_stdin()?) } else { remote_args.token },
                duration_secs: remote_args.duration_secs,
                cursor_probes: remote_args.cursor_probes,
                mtp_probes: remote_args.mtp_probes,
                headless: remote_args.headless,
                rounds: remote_args.rounds,
                require_hw: remote_args.require_hw,
                host_ssh: remote_args.host_ssh,
                out: remote_args.out,
                json: remote_args.json,
            })
            .await
        }
        ObservedCommand::BenchRemote(args) => {
            let kh = load_default_known_hosts()?;
            let addr = resolve_host_target(
                args.target.as_deref(),
                args.addr.as_deref(),
                kh.as_ref(),
            )?;
            run_bench_remote(BenchRemoteOptions {
                addr,
                fingerprint: args.fingerprint,
                token: if args.token_stdin { Some(read_token_from_stdin()?) } else { args.token },
                duration_secs: args.duration_secs,
                cursor_probes: args.cursor_probes,
                mtp_probes: args.mtp_probes,
                headless: args.headless,
                json: args.json,
            })
            .await
        }
    }
}

fn read_token_from_stdin() -> Result<String> {
    read_token(std::io::stdin().lock())
}

fn read_token(input: impl std::io::BufRead) -> Result<String> {
    use std::io::BufRead;
    const MAX: usize = 4096;
    let mut line = String::with_capacity(MAX + 2);
    let result = input.take((MAX + 2) as u64).read_line(&mut line);
    let secret = PasswordScrub(&mut line);
    result.context("read pairing token")?;
    let token = match secret.0.strip_suffix('\n') {
        Some(s) => s.strip_suffix('\r').unwrap_or(s),
        None => &*secret.0,
    };
    anyhow::ensure!(token.len() <= MAX, "pairing token too long");
    localdesk_transport::validate_pairing_token(token)?;
    Ok(token.to_owned())
}

async fn run_host_ctl(args: HostCtlArgs) -> Result<()> {
    let endpoint = match args.socket {
        Some(path) => ControlEndpoint::custom(path),
        None => ControlEndpoint::default_host_endpoint()?,
    };
    let req = match args.action {
        HostCtlAction::Status => ControlRequest::GetStatus,
        HostCtlAction::Pairing => ControlRequest::GetPairingInfo,
        HostCtlAction::SwitchMonitor { index } => ControlRequest::SwitchMonitor { index },
        HostCtlAction::RotateToken { kick } => ControlRequest::RotateToken { kick_current: kick },
        HostCtlAction::DisconnectViewer => ControlRequest::DisconnectViewer,
        HostCtlAction::Shutdown => ControlRequest::Shutdown,
    };
    let reply = HostControlClient::call(&endpoint, req, std::time::Duration::from_secs(5)).await?;
    let payload = match reply {
        ControlResponse::Ok(payload) => payload,
        ControlResponse::Err { code, .. } => {
            let reason = match code.as_str() {
                "ERR_UNAUTHORIZED" => "unauthorized",
                "ERR_BAD_REQUEST" => "invalid control request",
                "ERR_SWITCH_MONITOR" => "monitor switch failed",
                "ERR_ROTATE_TOKEN" => "could not rotate pairing token",
                _ => "host control request failed",
            };
            anyhow::bail!("{reason}")
        }
    };
    // The client verifies the response kind before exposing any payload.
    let json = match payload {
        ControlPayload::Status(v) => serde_json::to_value(v)?,
        ControlPayload::Pairing(v) => serde_json::to_value(v)?,
        ControlPayload::SwitchMonitor(v) => serde_json::to_value(v)?,
        ControlPayload::RotateToken { rotated, disconnected } => serde_json::json!({
            "rotated": rotated, "disconnected": disconnected,
        }),
        ControlPayload::DisconnectViewer(v) => serde_json::to_value(v)?,
        ControlPayload::Shutdown(v) => serde_json::to_value(v)?,
    };
    if args.json {
        println!("{json}");
    } else {
        println!("{json:#}");
    }
    Ok(())
}

pub(crate) fn resolve_host_target(
    target: Option<&str>,
    addr: Option<&str>,
    kh: Option<&KnownHosts>,
) -> Result<SocketAddr> {
    use hosts::TargetResolveError::*;
    use viewer::ViewerConfigError;
    match hosts::resolve_host_target(target, addr, kh) {
        Ok(addr) => Ok(addr),
        Err(MissingTarget) => Err(ViewerConfigError::InvalidTarget).context(
            "missing host target: pass `<ALIAS|IP:PORT>` or `--addr <IP:PORT>` (see `localdesk hosts`)"
        ),
        Err(ConflictingTarget { target, addr }) => Err(ViewerConfigError::InvalidTarget)
            .with_context(|| format!("conflicting target '{target}' and --addr '{addr}'; pass only one")),
        Err(UnknownHost(raw)) => Err(ViewerConfigError::UnknownHost(raw.clone())).with_context(|| format!(
            "unknown host alias or invalid socket address '{raw}'; pass `<IP:PORT>` or check `localdesk hosts`"
        )),
    }
}

async fn run_hosts(args: HostsArgs) -> Result<()> {
    if let Some(HostsAction::Discover { timeout_ms }) = &args.action {
        for info in hosts::discover(std::time::Duration::from_millis(*timeout_ms)).await? {
            for ip in info.ipv4_addrs {
                println!(
                    "{}  {ip}:{}  {}",
                    info.host_name,
                    info.port,
                    info.short_fingerprint.as_str()
                );
            }
        }
        return Ok(());
    }
    let mut kh = load_default_known_hosts()?
        .ok_or_else(|| anyhow::anyhow!("unable to determine config directory for known_hosts"))?;
    match args.action.unwrap_or(HostsAction::List) {
        HostsAction::Discover { .. } => Ok(()),
        HostsAction::SetMac { target, mac } => {
            let addr = resolve_host_target(Some(&target), None, Some(&kh))?;
            hosts::set_host_mac(&mut kh, addr, mac)?;
            println!("Saved MAC for {addr}");
            Ok(())
        }
        HostsAction::Wake { target } => {
            let addr = resolve_host_target(Some(&target), None, Some(&kh))?;
            hosts::wake_host(&kh, addr)?;
            println!("Sent Wake-on-LAN packet for {addr}");
            Ok(())
        }
        HostsAction::List => {
            print!("{}", format_hosts_table(&kh));
            Ok(())
        }
        HostsAction::Alias { target, alias } => {
            let addr = resolve_host_target(Some(&target), None, Some(&kh))?;
            hosts::set_host_alias(&mut kh, addr, alias.clone())?;
            println!("Set alias '{alias}' -> {addr}");
            Ok(())
        }
        HostsAction::Unalias { target } => {
            let addr = resolve_host_target(Some(&target), None, Some(&kh))?;
            hosts::remove_host_alias(&mut kh, addr)?;
            println!("Removed alias for {addr}");
            Ok(())
        }
    }
}

async fn run_monitors() -> Result<()> {
    print!("{}", monitors::format_monitors_table(&monitors::list_local_monitors().await?));
    Ok(())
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
        Ok(())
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
    let report = doctor::collect_doctor_report().await;
    print!("{}", doctor::format_doctor_report(&report));
    anyhow::ensure!(report.blocking_count == 0, "doctor found {} blocking issue(s)", report.blocking_count);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use localdesk_transport::KnownHostEntry;

    #[test]
    fn token_stdin_excludes_argv_and_rejects_malformed_input() -> Result<()> {
        for cmd in ["viewer", "unlock", "bench-remote"] {
            Cli::try_parse_from(["localdesk", cmd, "--token-stdin"])?;
            let err = Cli::try_parse_from(["localdesk", cmd, "--token-stdin", "--token", "canary"])
                .err().context("conflicting credentials accepted")?;
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
            assert!(!err.to_string().contains("canary"));
        }
        for line in ["", "\n", " x\n", "a b\n", "a\r\r\n", "abc\t", "a\x01", "a\0", "x\r"] {
            assert!(read_token(line.as_bytes()).is_err());
        }
        assert!(read_token("x".repeat(4097).as_bytes()).is_err());
        assert!(read_token(b"ok\r\nnext".as_slice())? == "ok");
        assert!(read_token(b"ok".as_slice())? == "ok");
        Ok(())
    }

    #[test]
    fn bench_suite_stdin_excludes_argv() -> Result<()> {
        Cli::try_parse_from(["localdesk", "bench", "remote", "--token-stdin"])?;
        assert!(Cli::try_parse_from([
            "localdesk", "bench", "remote", "--token-stdin", "--token", "dummy",
        ]).is_err());
        Ok(())
    }

    #[test]
    fn resolution_cli_opt_in_and_watchdog() -> Result<()> {
        for (flag, expected) in [(None, false), (Some("--match-resolution"), true)] {
            let parsed =
                Cli::try_parse_from(["localdesk", "viewer", "localhost"].into_iter().chain(flag))?;
            let Commands::Viewer(args) = parsed.command else {
                anyhow::bail!("expected viewer")
            };
            assert_eq!(args.match_resolution, expected);
        }
        let parsed = Cli::try_parse_from([
            "localdesk",
            "__display-restore-watchdog",
            "--mock-state-file",
            "state",
        ])?;
        assert!(matches!(
            parsed.command.classify(),
            Dispatch::Immediate(ImmediateCommand::DisplayRestoreWatchdog(Some(_)))
        ));
        Ok(())
    }

    #[test]
    fn command_dispatch_classifies_every_cli_path() {
        let classify = |args: &str| {
            Cli::try_parse_from(std::iter::once("localdesk").chain(args.split_whitespace()))
                .unwrap()
                .command
                .classify()
        };
        for args in [
            "bench compare a.json b.json",
            "check-telemetry",
            "__display-restore-watchdog",
            "__gdm-unlock-helper",
            "monitors",
            "authorize-monitors",
            "doctor",
            "hosts",
            "host-ctl status",
        ] {
            assert!(matches!(classify(args), Dispatch::Immediate(_)), "{args}");
        }
        for args in [
            "host",
            "viewer 127.0.0.1:19443",
            "unlock 127.0.0.1:19443",
            "loopback",
            "verify",
            "bench local",
            "bench remote 127.0.0.1:19443",
            "bench-remote 127.0.0.1:19443",
        ] {
            assert!(matches!(classify(args), Dispatch::Observed(_)), "{args}");
        }
    }

    #[test]
    fn only_json_output_reserves_stdout_for_benchmark_results() {
        for args in [
            &["host-ctl", "status"][..],
            &["bench", "local"][..],
            &["bench", "local", "--out", "report.json"],
            &["bench", "remote", "127.0.0.1:9443", "--headless"],
            &["bench-remote", "127.0.0.1:9443"],
            &["bench", "compare", "a.json", "b.json"],
        ] {
            let command = std::iter::once("localdesk").chain(args.iter().copied());
            let text = Cli::try_parse_from(command.clone()).unwrap();
            let json = Cli::try_parse_from(command.chain(["--json"])).unwrap();
            assert_eq!(text.command.console_log(), ConsoleLog::Stdout);
            assert_eq!(json.command.console_log(), ConsoleLog::Stderr);
        }
        let verify = Cli::try_parse_from(["localdesk", "verify"]).unwrap();
        assert_eq!(verify.command.console_log(), ConsoleLog::Stdout);
    }

    #[test]
    fn resolve_host_target_handles_addr_alias_and_errors() {
        let dir = std::env::temp_dir().join(format!(
            "localdesk-main-hosts-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let kh_path = dir.join("known_hosts");
        let mut kh = KnownHosts::load(&kh_path).unwrap();
        let addr: SocketAddr = "10.110.216.46:9443".parse().unwrap();
        kh.upsert(
            addr,
            KnownHostEntry {
                fingerprint: "ab".repeat(32),
                token: "SECRET_991122".to_string(),
                alias: Some("msi".to_string()),
            },
        )
        .unwrap();

        assert_eq!(
            resolve_host_target(Some("msi"), None, Some(&kh)).unwrap(),
            addr
        );
        assert_eq!(
            resolve_host_target(None, Some("MSI"), Some(&kh)).unwrap(),
            addr
        );
        assert_eq!(
            resolve_host_target(None, Some("10.110.216.46:9443"), Some(&kh)).unwrap(),
            addr
        );
        assert_eq!(
            resolve_host_target(Some("msi"), Some("MSI"), Some(&kh)).unwrap(),
            addr
        );

        assert!(resolve_host_target(None, None, Some(&kh)).is_err());
        assert!(resolve_host_target(Some("msi"), Some("127.0.0.1:9443"), Some(&kh)).is_err());
        let unknown = resolve_host_target(Some("unknown"), None, Some(&kh)).unwrap_err();
        assert!(viewer::is_non_retryable_connect_error(&unknown));

        let table = format_hosts_table(&kh);
        assert!(table.contains("msi"));
        assert!(table.contains("10.110.216.46:9443"));
        assert!(!table.contains("SECRET_991122"), "hosts table leaked token");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_viewer_wmclass_respects_gui_and_overrides() -> Result<()> {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        for (args, gui) in [
            ("viewer localhost", true),
            ("viewer localhost --headless-frames 10", false),
            ("host", false),
            ("bench-remote localhost", true),
            ("bench-remote localhost --headless", false),
            ("bench remote localhost", true),
            ("bench remote localhost --headless", false),
            ("loopback", true),
            ("loopback --headless-frames 10", false),
        ] {
            let cmd = Cli::try_parse_from(["localdesk"].into_iter().chain(args.split_whitespace()))?
                .command;
            for value in [None, Some(OsStr::new(""))] {
                assert_eq!(should_set_linux_viewer_wmclass(&cmd, value), gui, "{args}");
            }
            for value in [OsStr::new("custom"), OsStr::from_bytes(&[255])] {
                assert!(!should_set_linux_viewer_wmclass(&cmd, Some(value)), "{args}");
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_optimus_prime_policy_respects_command_overrides_and_hardware() {
        let viewer_gui = Cli::try_parse_from(["localdesk", "viewer", "127.0.0.1:9443"])
            .unwrap()
            .command;
        let viewer_headless =
            Cli::try_parse_from(["localdesk", "viewer", "127.0.0.1:9443", "--headless-frames", "10"])
                .unwrap()
                .command;
        let bench_gui = Cli::try_parse_from(["localdesk", "bench-remote", "127.0.0.1:9443"])
            .unwrap()
            .command;
        let bench_headless =
            Cli::try_parse_from(["localdesk", "bench-remote", "127.0.0.1:9443", "--headless"])
                .unwrap()
                .command;
        let host_cmd = Cli::try_parse_from(["localdesk", "host"]).unwrap().command;

        assert!(command_wants_viewer_gpu(&viewer_gui));
        assert!(!command_wants_viewer_gpu(&viewer_headless));
        assert!(command_wants_viewer_gpu(&bench_gui));
        assert!(!command_wants_viewer_gpu(&bench_headless));
        assert!(!command_wants_viewer_gpu(&host_cmd));

        assert!(should_enable_linux_optimus_prime(
            true, None, None, false, false, true, true
        ));
        assert!(!should_enable_linux_optimus_prime(
            false, None, None, false, false, true, true
        ));
        assert!(!should_enable_linux_optimus_prime(
            true,
            Some("sdl"),
            None,
            false,
            false,
            true,
            true
        ));
        assert!(should_enable_linux_optimus_prime(
            true,
            Some("cuda_gl"),
            None,
            false,
            false,
            true,
            true
        ));
        for off in ["0", "false", "OFF", "No"] {
            assert!(!should_enable_linux_optimus_prime(
                true,
                None,
                Some(off),
                false,
                false,
                true,
                true
            ));
        }
        assert!(!should_enable_linux_optimus_prime(
            true, None, None, true, false, true, true
        ));
        assert!(!should_enable_linux_optimus_prime(
            true, None, None, false, true, true, true
        ));
        assert!(!should_enable_linux_optimus_prime(
            true, None, None, false, false, false, true
        ));
        assert!(!should_enable_linux_optimus_prime(
            true, None, None, false, false, true, false
        ));
    }
}

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;
