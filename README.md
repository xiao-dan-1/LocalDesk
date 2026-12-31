# LocalDesk

English | [简体中文](README.zh-CN.md)

**Built for LAN. Feels local.**

Low-latency LAN remote desktop for **Linux (Wayland)** and **Windows 10/11**, written in Rust over QUIC + H.264 / HEVC.

Latest release: [v1.18.3](CHANGELOG.md#1183---2026-12-31) · [Changelog](CHANGELOG.md) · [Documentation](#documentation)

## Philosophy

**Latency First** · **Pixel Perfect** · **Native Feel** · **LAN First**

> One question guides every architecture, performance, and feature choice:
>
> **Will this make it easier to forget you’re controlling another computer remotely?**

```text
Host (Linux Wayland PipeWire / Windows DXGI)
  └─ Hardware Encode (HEVC / H.264, 4:4:4 or 4:2:0) ─▶ QUIC (TLS 1.3 + Datagrams)
       └─▶ Native Viewer (CUDA-GL / SDL) · Desktop App · Android · Web · Automation CLI
```

- **Clear text.** Full-chroma `4:4:4` is the default. Compatible NVIDIA hardware
  supports hardware encoding and decoding, zero-copy CUDA-GL presentation and
  Lanczos2 scaling, with automatic SDL and software fallbacks.
- **Direct control.** Native cursor shapes and ordered, low-latency pointer input
  keep clicks on target. The top toolbar hides when you return to the desktop.
- **Find and wake a computer.** Discover Hosts with mDNS, pin SHA-256 fingerprints
  in `known_hosts` on first use, send Wake-on-LAN packets or pair Android by QR code.
- **Stay connected.** QUIC provides end-to-end TLS 1.3 between peers. LocalDesk
  limits handshakes and pairing attempts, adapts bitrate, reconnects automatically
  and syncs text and images through the clipboard in both directions.
- **Unattended access.** Run a Linux `systemd --user` service with GNOME/GDM
  remote unlock or an elevated Windows logon task in Session 1.

## Platforms & Clients

| Role | Platform and entry point | Capabilities |
| --- | --- | --- |
| Host | Linux Wayland / GNOME · `localdesk host` | Portal and PipeWire, multiple monitors, user service and `localdesk unlock` |
| Host | Windows 10/11 · `localdesk.exe host` | DXGI and D3D11 zero-copy NVENC, multiple monitors, optional `--match-resolution` from Viewer |
| Desktop app | Linux and Windows · `localdesk-desktop` | Launcher, mDNS, Host controls, pairing QR code, tray and system light/dark themes |
| Native Viewer | Linux and Windows · `localdesk viewer` | CUDA-GL or SDL2, toolbar, OSD and two-way text and image clipboard |
| Android client | `arm64-v8a` · `android/` | Jetpack Compose, MediaCodec, UniFFI, 16 KiB-aligned APK and `localdesk://pair` links |
| Web gateway | WebCodecs browser · `localdesk-web` | H.264 `4:2:0` without transcoding over loopback HTTP/WS or LAN HTTPS/WSS |
| Automation CLI | Linux and Windows · `localdesk-ctl` | `automation/1` JSONL, read-only by default, `--control` for one-shot writes |

## Quick Start

### 1. Start the Host

Run this on the computer you want to control. Grant desktop access if prompted.

```bash
localdesk host --bind 0.0.0.0:9443
```

Use `localdesk monitors` to list displays and `localdesk doctor` to check readiness.
Keep the Host running. In another terminal, use `localdesk host-ctl pairing`
to reveal the pairing token. Keep it private.

### 2. Connect

**Desktop app.** Open `localdesk-desktop` to find a LAN Host and launch the Viewer.
On the Host computer, the same app manages the local Host and displays its QR code.
For shortcuts, use [install-linux-desktop-entry.sh](scripts/install-linux-desktop-entry.sh)
or [install-win11-shortcuts.ps1](scripts/install-win11-shortcuts.ps1).

**Android.** Expand the QR code in `localdesk-desktop`. Use your phone's scanner
to open it in LocalDesk or paste a `localdesk://pair?...` link into the app.
Check the prefilled fingerprint, enter the token if needed and confirm.
The Android client needs no camera permission.

**CLI Viewer.** Replace the angle-bracketed values with the Host address and token.
Verify the full certificate fingerprint on the Host before first pairing.

```bash
# Discover hosts on the LAN
localdesk hosts discover

# Trust on first use (TOFU) pins SHA-256 in known_hosts and saves the alias
localdesk viewer --addr <HOST_IP>:9443 --tofu --token <PAIRING_TOKEN> --alias msi

# Reconnect by alias, optionally adding --fullscreen, --osd or --match-resolution
localdesk viewer msi
```

Use `--token-stdin` in place of `--token <PAIRING_TOKEN>` to keep the token
out of shell history. Use `--fingerprint <SHA256_HEX>` for explicit pinning.

### 3. Everyday Host and session commands

```bash
localdesk hosts                  # List saved hosts and short fingerprints
localdesk hosts wake msi         # After localdesk hosts set-mac msi <MAC>
localdesk unlock msi             # Unlock a locked GNOME Wayland Host out of band
```

### Viewer Shortcuts

Move the pointer to the top edge to show the auto-hiding toolbar. Switch monitors,
toggle fullscreen, 1:1 scaling, OSD or keyboard grab, or disconnect.
The toolbar stays out of the way while dragging or grabbing the keyboard.

Use the first five shortcuts with the keyboard ungrabbed. View-only mode uses
`--no-input`. On Windows, keyboard grab forwards Win/Super and its combinations.

| Action | Input enabled | View-only |
| --- | --- | --- |
| Toggle fullscreen | `Ctrl+Shift+F` | `F` |
| Toggle 1:1 native size / fit | `Ctrl+Shift+1` | `1` |
| Toggle OSD, also when disconnected | `Ctrl+Shift+I` | `I` |
| Switch monitor | `Ctrl+Shift+M` | `M` |
| Request a keyframe (IDR) | `Ctrl+Shift+K` | `K` |
| Toggle keyboard grab | Double-tap `Right Ctrl` within 400 ms while connected | — |
| Exit Viewer | `Esc` when disconnected | `Esc` |

## Known Limitations

- **LAN only.** Internet relay, NAT traversal, audio streaming, file transfer
  and Linux X11 Host capture are outside the project's scope.
- **Windows privileges.** Session 1 with `-RunLevel Highest` (High IL) covers
  elevated apps. UAC Secure Desktop (Winlogon) and Windows lock screens would
  require a `SYSTEM` service and are unsupported.
- **HEVC `4:4:4` decoding.** If a client struggles, start the Host with
  `--chroma 420 --encoder auto` for H.264 `4:2:0`. Software decoding in the
  Viewer leaves the Host's stream chroma unchanged.
- **One active session.** A newly authenticated Viewer or `localdesk-ctl` client
  takes over, even in observe mode. `localdesk unlock` runs out of band and
  leaves the active Viewer connected.

## Documentation

| Guide | What you can do |
| --- | --- |
| [Unattended Host](docs/unattended-host.md) | Pair devices, set up login services and manage permissions |
| [Protocol and input](docs/protocol-and-input.md) | Check compatibility, video paths, input ordering and recovery |
| [Benchmarks and telemetry](docs/benchmarks-and-telemetry.md) | Verify a build, investigate latency and compare runs |
| [Development](docs/development.md) | Build clients, run checks and use Web or automation |
| [Changelog](CHANGELOG.md) | Review releases and fixes |
| [Frame pacing archive](docs/archive/FRAME_PACING_1_10.md) | Read the 1440p investigation |
