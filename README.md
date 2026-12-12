# LocalDesk

Low-latency LAN remote desktop for **Linux (Wayland)** and **Windows 10/11**, written in Rust over QUIC + H.264.

## Core Capabilities (v1.1.0)

- **Cross-platform Capture & Input**:
  - **Linux Host**: `xdg-desktop-portal` (`RemoteDesktop + ScreenCast + Clipboard`) + PipeWire capture with persistent `restore_token` reuse, PipeWire `VideoMaxFramerate` `--fps` cap, Wayland idle/lock-screen resilience (`org.gnome.SessionManager.Inhibit`, PipeWire/Portal invalidation + ScreenSaver unlock auto-rebuild), and out-of-band GNOME/GDM remote unlock (`localdesk unlock`).
  - **Windows Host**: DXGI Desktop Duplication with primary-monitor selection, Per-Monitor DPI v2 coordinate normalization, `SendInput` scancode injection, display sleep inhibit (`SetThreadExecutionState`), GDI `BitBlt` initial static-desktop fallback, and Host-side hardware cursor compositing.
- **Sharp Text & Low Latency**: `h264_nvenc` (VBR CQ18, zero-latency `p4`, direct BGRA input) with `libx264` fallback; defaults to `--chroma 444` (full chroma resolution for crisp colored text) with `--chroma 420` option, and 10-second periodic GOP (`fps * 10`) with on-demand IDR for connect/takeover/recovery/PLI.
- **Encrypted Transport & Persistent TOFU**: QUIC (`quinn` + `rustls-ring`) with persisted Host TLS identity (`host_cert.der`/`host_key.der`/`host_token`, `0700`/`0600` on Unix) and Viewer Trust-On-First-Use (`--tofu`) pinning into `known_hosts`.
- **Persistent Multi-Session Host & Anti-Stuck-Key**: Survives disconnects and invalid pairing tokens, supports authenticated session **Takeover**, emits cached IDR keyframes on static-desktop reconnects, and guarantees full key/button release via `InputGuard` on disconnect/focus loss.
- **Observability & Loop-Safe Clipboard**: Zero-dependency local rotating logs (`localdesk-*.log`) and 5s + `session_end` JSONL telemetry (`telemetry-*.jsonl`) with `--log-level` / `--log-dir` (default `<config_dir>/logs`, `0700`/`0600` on Unix) and sensitive-field redaction, NTP-style min-RTT `Ping`/`Pong` clock-offset calibration, `Welcome` capability negotiation, and 256 KiB-bounded bidirectional plain-text clipboard sync with echo-loop suppression.

## Usage

Check installed version:

```bash
localdesk --version
```

Global logging/telemetry flags (available on all subcommands): `--log-level <level>` (e.g. `error|warn|info|debug|trace`) and `--log-dir <path>`.

### 1. Start Host (controlled machine)

```bash
localdesk host --bind 0.0.0.0:9443
```

Optional flags: `--source auto|wayland|dxgi|synthetic`, `--chroma 444|420`, `--encoder auto|nvenc|x264`, `--fps 60`, `--bitrate 12000`, `--token <6-digit>`, `--ephemeral`, `--no-input`.

### 2. Connect Viewer (controlling machine)

First connection (Trust-On-First-Use pins Host SHA-256 into `known_hosts`):

```bash
localdesk viewer --addr <HOST_IP>:9443 --tofu --token <PAIRING_TOKEN>
```

Subsequent connections (reuses pinned fingerprint and saved token):

```bash
localdesk viewer --addr <HOST_IP>:9443
```

For explicit fingerprint pinning:

```bash
localdesk viewer --addr <HOST_IP>:9443 --fingerprint <SHA256_HEX> --token <PAIRING_TOKEN>
```

### 3. Remote Unlock (Linux GNOME Wayland)

Unlock a locked GNOME Wayland Host (or one started while locked in standby) out-of-band without evicting an active Viewer, with masked password input and automatic `systemd-run --user` routing when the Host was launched inside an SSH session:

```bash
localdesk unlock --addr <HOST_IP>:9443
```

Supports `--tofu`, `--fingerprint <SHA256_HEX>`, and `--token <PAIRING_TOKEN>` (or reuses saved `known_hosts` credentials).

### 4. Viewer Shortcuts

- **Double-tap Right Ctrl**: Toggle full keyboard grab (forwards solo `Win`/`Super` and `Win+<Key>` system combos while grabbed — using a Viewer-scoped Win32 `WH_KEYBOARD_LL` hook on Windows — while Non-Grab keeps `Win` local; automatically releases held inputs on focus loss).
- **`Ctrl+Shift+1`** (ungrabbed): Toggle `1:1` native pixel size vs aspect-preserving fit.
- **`Ctrl+Shift+K`** (ungrabbed): Force IDR keyframe request.

### 5. Automated Verification Suite

```bash
cargo run --release --offline -p localdesk-app -- verify
```

Runs 6 suites (20 checks): `4:4:4` text/stroke quality, `1080p60` `4:2:0`/`4:4:4` latency, packet-loss PLI recovery, static idle zero-encode, input ordering + RTT + disconnect anti-stuck-key, and multi-session lifecycle + Takeover + static TTFF + clipboard anti-loop.

## Platform & Distribution Notes

- **Linux (Wayland)**: ScreenCast/RemoteDesktop tokens are persisted under `~/.config/localdesk/` (`0600`) to avoid repeated GNOME permission prompts.
- **Windows**: Run `localdesk.exe host` inside an interactive user session (**Session 1**, not Session 0 SSH/service) and allow inbound **UDP 9443** in Windows Defender Firewall.
- **Portable Windows Bundle (`./scripts/build-win64.sh`)**: Bundles `localdesk.exe` alongside `SDL2.dll` (zlib license) and FFmpeg shared DLLs (LGPL/GPL depending on build configuration).

## Known v1.1 Limitations

- Runs in standard user context (does not bypass Windows UAC/UIPI prompts to control elevated/admin windows or lock screens).
- Dynamic host display resolution changes during an active session require restarting `localdesk host`.
- `2560x1440 4:4:4` software decoding (`thread_count = 1`) takes ~15–21 ms per frame and can queue during sustained >60 fps full-screen motion; pass `--chroma 420` when lower decode CPU is preferred.
- X11 fallback, audio streaming, and file transfer are out of scope for v1.1.
