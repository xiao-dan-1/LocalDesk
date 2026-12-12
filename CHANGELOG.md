# Changelog

All notable changes to LocalDesk are documented in this file.

## [1.1.0] - 2026-12-13

### Added
- **Local observability & telemetry**: Zero-dependency non-blocking rotating logs (`localdesk-*.log`) and 5s + `session_end` JSONL telemetry (`telemetry-*.jsonl`) with `--log-level` / `--log-dir`, sensitive-field redaction, `QuicStatsSnapshot` metrics, and `present_stage_us`/`p99_ms`/jitter tracking (`f399930`).
- **Linux Wayland session resilience**: Host-lifetime `org.gnome.SessionManager.Inhibit` (`flags=12`) idle inhibition, Portal/PipeWire/input invalidation on sleep/lock, stale-frame quarantine with automatic `InputGuard` release, and `ScreenSaver` unlock-driven atomic capture rebuild (`f399930`).
- **Grab-mode `Win`/`Super` passthrough**: Isolated Grab vs Non-Grab handling across Linux and Windows, including a Viewer-scoped Win32 `WH_KEYBOARD_LL` hook thread (`WindowsKeyGrabHook`) that captures solo `Win` and `Win+<Key>` while preserving `2xRCtrl` ungrab and focus-loss reset (`f399930`).
- **Out-of-band GNOME/GDM remote unlock**: `localdesk unlock` CLI, non-evicting unlock session + locked-startup standby, `[HOST LOCKED | run: localdesk unlock]` Viewer HUD, `zbus` P2P `gdm-password` reauthentication, and `systemd-run --user` hopping when Host runs inside an SSH session (`8305e8b`).

### Changed
- **Wayland framerate cap & pacing**: Advertise PipeWire `VideoMaxFramerate` (`1/1..max_fps/1`) from `--fps` and throttle continuous redraw encoding in `host.rs` anchored at `encode_start` (`58b2b32`).
- **10-second periodic GOP**: Raised periodic GOP from `fps` (1s) to `fps * 10` (10s) in `localdesk-media` while keeping on-demand IDR for connect, takeover, recovery, and PLI (`58b2b32`).

### Baseline Verification (v1.1.0 `--locked`)
- Linux `cargo test --locked --offline --workspace`: `57/57` passed (0 warnings).
- Linux `./target/release/localdesk --version`: `localdesk 1.1.0`.
- Linux `localdesk verify` (`1920x1080` NVENC): `20/20` checks PASSED (`4:2:0` `59.6 fps`, `P50/P95=9.15/11.61 ms`; `4:4:4` `59.6 fps`, `P50/P95=13.85/16.42 ms`, `PSNR=44.79 dB`, `SSIM=0.9999`, `1px Stroke=99.2%`; `Recovery=24.36 ms`; `Static TTFF=23.60 ms`; `Clipboard 10/10`).
- Windows cross-build (`./scripts/build-win64.sh`, `--locked --offline --target x86_64-pc-windows-gnu`): succeeded (0 warnings); `sha256sum -c dist/SHA256SUMS.txt`: `OK` (`localdesk`: `55cab751...`, `localdesk.exe`: `0b2d4657...`). Note: Windows 11 on-device `localdesk.exe verify` has not yet been re-run for the `v1.1.0` build.

## [1.0.0] - 2026-12-12

### Added
- **Cross-platform remote desktop core**: Linux Wayland (`xdg-desktop-portal` + PipeWire) and Windows 10/11 (DXGI Desktop Duplication + `SendInput` with Per-Monitor DPI v2).
- **Low-latency H.264 pipeline**: `h264_nvenc` (capped VBR CQ18, `p4`, zero-latency, direct `BGRA`) and `libx264` fallback, defaulting to `--chroma 444` with fixed-point BT.601 `YUV444P→BGRA` decode and GPU-filtered SDL2 rendering (`direct3d11` + `allow_highdpi` on Windows).
- **Encrypted QUIC transport & TOFU**: `quinn` + `rustls-ring` with SHA-256 fingerprint pinning, persisted Host identity/token (`0700`/`0600` on Unix), and Viewer `--tofu` / `known_hosts` zero-arg reconnect.
- **Bidirectional HID input & anti-stuck-key**: Layout-independent USB HID `0x07` mapping to Linux `evdev` and Windows Set 1 scancodes, 8 ms/125 Hz mouse coalescing, letterbox hit-testing, double-`RCtrl` grab, IME bypass, and Host RAII `InputGuard`.
- **Persistent multi-session Host & DXGI hardening**: Takeover session replacement, bad-token resilience, static-desktop cached IDR TTFF, Windows `SetThreadExecutionState` sleep inhibit, GDI `BitBlt` initial static frame fallback, and Host-side DXGI hardware cursor compositing.
- **Telemetry & loop-safe clipboard**: NTP min-RTT `Ping`/`Pong` clock-offset calibration, `Welcome` encoder/chroma negotiation, and 256 KiB-bounded bidirectional plain-text clipboard sync (`CF_UNICODETEXT` on Windows, `org.freedesktop.portal.Clipboard` on Linux Wayland, SDL2 on Viewer).
- **CLI version & automated verification**: Enabled `localdesk --version` (`1.0.0`), `--locked` Windows cross-builds, and 20-check `localdesk verify` regression runner (`20/20 PASSED` on both Linux and Windows 11).

### Baseline Verification (v1.0.0 `--locked`)
- Linux `cargo test --locked --offline --workspace`: `31/31` passed (0 warnings).
- Linux `localdesk verify` (`1920x1080` NVENC): `20/20` checks PASSED (`4:4:4` `PSNR=44.79 dB`, `SSIM=0.9999`, `1px Stroke=99.2%`, `Static TTFF<=30ms`, `Clipboard 10/10`).
- Windows 11 (`RTX 4070 Ti SUPER`) `localdesk.exe verify`: `20/20` checks PASSED.
