# Changelog

All notable changes to LocalDesk are documented in this file.

## [1.2.0] - 2026-12-13

### Added
- **HEVC RExt `4:4:4` hardware encode & GPU-accelerated decode pipeline**: Added `VideoCodec::Hevc`, `--encoder hevc-nvenc`, default `Auto + Yuv444` selection of `hevc_nvenc` (`preset=p1`, `profile=rext`, `rgb_mode=yuv444`, `tune=ull`, `cq=18`) with `WARN`-logged fallback (`h264_nvenc` → `libx264`), and GPU hardware decoding (`CUDA` / `D3D11VA` / `VA-API` via shared `OnceLock` `AVHWDeviceContext`) with `WARN`-logged automatic SW fallback updating live `telemetry-*.jsonl` `decoder` (`c4bb2fd`).
- **Zero-`mmap` 4:4:4 decode path**: Reuses pre-allocated `sw_frame` buffers across `hwframe_transfer_data`, replaces slow `SwsContext` planar `YUV444P→BGRA` with a persistent 4-stripe AVX2 worker pool (`yuv444p_to_bgra_bt601`), and recycles decoded frame `Vec<u8>` allocations across `localdesk-media`, `viewer.rs`, and `verify.rs` (`c4bb2fd`).
- **In-session dynamic resolution & DPI adaptation**: Added full DXGI pipeline/staging/GDI/shared-`MonitorBounds` recreation (`DXGI_ERROR_ACCESS_LOST` & texture dimension mismatch) + live `WindowsInputInjector` bounds (`localdesk-capture-windows`), `RwLock<HostInfo>` + `QuicHost::update_stream_info` (`localdesk-transport`), logged mid-stream decoder rebuild preserving `recycled_bufs` (`localdesk-media`), Host/Viewer `ReleaseAll` anti-stuck-key + `telemetry-*.jsonl` `width`/`height` + SDL texture/viewport/`1:1` rebuild (`c4bb2fd`).
- **Automated Suite 7 (`7. Dynamic Resolution`)**: Expanded `localdesk verify` to 7 suites (22 checks) verifying `< 500 ms` mid-session down/up resize recovery, forced IDR, post-resize `SSIM >= 0.96`, held modifier release (`held=0/1`), and `Welcome` sync on reconnect (`c4bb2fd`).

### Baseline Verification (v1.2.0 `--locked`)
- **Unit & Integration Tests**: Linux `cargo test --locked --offline --workspace` passed 100% (0 warnings); `./target/release/localdesk --version` -> `localdesk 1.2.0`; Linux `--release` & `./scripts/build-win64.sh` (`--locked --offline`) built with 0 warnings; `sha256sum -c dist/SHA256SUMS.txt`: `OK` (`target/release/localdesk`: `5454d580...`, `dist/localdesk-win64/localdesk.exe`: `5de617aa...`).
- **`localdesk verify` (`22/22 PASSED` on both `1080p` & `1440p`)**:
  - Linux (`RTX 2070`) `1080p`: `4:4:4 [hevc_nvenc → hevc-cuda]` `59.6 fps`, `dec=5.07/6.33 ms`, `enc=6.06/9.13 ms`, `total=11.66/14.07 ms`, `SSIM=0.9999`, `PSNR=48.53 dB`, `Stroke=100.0%`, Suite 7 `max=362.95 ms`.
  - Linux (`RTX 2070`) `1440p`: `4:4:4 [hevc_nvenc → hevc-cuda]` `57.5 fps`, `dec=10.40/12.31 ms`, `enc=13.79/16.56 ms`, `total=24.30/27.94 ms`, `SSIM=0.9999`, `PSNR=48.19 dB`, `Stroke=100.0%`, Suite 7 `max=401.85 ms`.
  - Win11 (`RTX 4070 Ti SUPER`, staged `localdesk-v1.2.0.exe` `localdesk 1.2.0` alongside active `PID 40060`) `1080p`: `4:4:4 [hevc_nvenc → hevc-cuda]` `58.9 fps`, `dec=2.33/2.70 ms`, `enc=3.46/4.96 ms`, `total=6.01/7.62 ms`, `SSIM=0.9999`, `PSNR=48.53 dB`, `Stroke=100.0%`, Suite 7 `max=174.69 ms`.
  - Win11 (`RTX 4070 Ti SUPER`) `1440p`: `4:4:4 [hevc_nvenc → hevc-cuda]` `59.0 fps`, `dec=3.80/4.74 ms`, `enc=5.75/7.46 ms`, `total=9.92/11.32 ms`, `SSIM=0.9999`, `PSNR=48.19 dB`, `Stroke=100.0%`, Suite 7 `max=175.74 ms`.
- **Bidirectional Campus Wi-Fi & Fallback Log Audit** (`c4bb2fd`, `SECRET_SCAN_CLEAN=0_HITS`):
  - Fallback audit (`h264_nvenc` `4:4:4` loopback, `90f`): Viewer log emitted `WARN` fallback and `telemetry-*.jsonl` updated `"decoder":"h264-sw"`.
  - `Win11 Viewer ← msi Linux Host` (`hevc_nvenc → hevc-cuda` `4:4:4`): `1080p` (`300f`): `60.5 fps`, `dec=1.97/2.16 ms`, `total=12.22/15.74 ms`, `0` lost packets; `1440p` (`600f`): `59.4 fps`, `dec=3.45/3.96 ms`, `total=18.83/26.58 ms`, `frames_dropped=0`.
  - `msi Linux Viewer ← Win11 Session 1 DXGI Host` (`2560x1440 4:4:4`, temporary OpenWrt UDP `9443` rule removed after test): static TTFF `110.39 ms`; active (`300f`): `48.6 fps`, `enc=8.01/9.01 ms`, `net=3.96/12.11 ms`, `dec=7.96/9.05 ms`, `total=20.18/28.28 ms`, `quic_lost_packets=0/607`.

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
