# Changelog

All notable changes to LocalDesk are documented in this file.

## [1.3.0] - 2026-12-13

### Added
- **Anti-false-green verification & `check-telemetry` gate (`1e33373`, `afc35ee`)**: Added `--require-hw` (`is_hardware_encoder`/`is_hardware_decoder`), 180-frame Suite 2 latency + `Inter-Frame Jitter P95 < 10 ms`, dual `4:2:0`/`4:4:4` Suite 3 PLI checks, 36,000-sample `session_stats` with truncation tracking, zero-dependency `localdesk check-telemetry` JSONL audit gate, and Suite 8 (`8. Congestion & ABR`: `PLI Storm Throttling` + `Dynamic Bitrate Reconfig`), bringing `localdesk verify` to 8 suites / 31 checks.
- **Out-of-band remote cursor & zero-video cursor motion (`101f6cc`)**: Added `ControlMsg::CursorShape` + `cursor_shape_hash()` (`localdesk-proto`), `ScreenCapturer::{take_cursor_update, current_cursor_state}` (`localdesk-core`), DXGI `GetFramePointerShape` + `PointerPosition` out-of-band extraction eliminating per-frame CPU cursor clone/compositing (`localdesk-capture-windows`), Wayland `CursorMode::Metadata` + `Meta::Cursor`/`Meta::VideoDamage` negotiation (`hdr..=hdr+512*512*4`, unpremultiplied alpha, `Embedded` fallback) (`localdesk-capture-linux`), and Suite 4 `Cursor-Only Out-of-Band`.
- **Unified Viewer remote ground-truth cursor overlay (`101f6cc`)**: Replaced OS hardware cursor replacement with RAII `LocalCursorGuard` (`should_hide_local_cursor`) + unified GPU `ViewCursorOverlay` rendering at the remote host's ground-truth coordinates in both control and `--no-input` modes, restoring the local OS pointer immediately outside the active viewport and skipping video texture re-upload via `render_viewport_with_cursor()`.
- **Closed-loop ABR, stale-frame shedding & PLI throttling (`afc35ee`)**: Added `AbrController` (`localdesk-core`, 500 ms fast-drop / slow-ramp with idle immunity), in-place `FfmpegH264Encoder::set_bitrate_kbps` (`localdesk-media`, updating `bit_rate` and VBV `rc_max_rate`/`rc_buffer_size` without rebuild), `HostAbrLoop`, 25 ms send-stall pre-encode non-IDR shedding (`STALE_SEND_STALL_US`), and 250 ms `PliThrottle` (bypassed for `"user "` requests) in `host.rs`.

### Changed
- **Pre-warmed HW decoder & early DXGI capture stamp (`1e33373`, `af6b551`)**: Pre-warm `AVHWDeviceContext` before QUIC handshake in `viewer.rs` (eliminating cold CUDA frame-1 `P99` spikes from `157.62 ms` to `14.37 ms` on loopback), and stamp `acquired_us` immediately on `AcquireNextFrame` return in DXGI so copy/map latency is visible in `encode`/`total` telemetry.

### Fixed
- **Append-only `ControlMsg` wire layout & control error logging (`101f6cc`)**: Moved `ControlMsg::CursorShape` to the end of `enum ControlMsg` (discriminant `12`, locked by unit test) and upgraded unexpected control-channel deserialization/close errors from silent exit to `warn!` logs.

### Baseline Verification (v1.3.0 `--locked`)
- **Unit & Integration Tests**: Linux `cargo test --locked --offline --workspace` passed `78/78` (0 warnings); `./target/release/localdesk --version` -> `localdesk 1.3.0`; Linux `--release` & `./scripts/build-win64.sh` (`--locked --offline`) built with 0 warnings; `sha256sum -c dist/SHA256SUMS.txt`: `OK` (`target/release/localdesk`: `bc373f08...fd3596`, `dist/localdesk-win64/localdesk.exe`: `c4241b11...6a5443`).
- **`localdesk verify --require-hw` (`31/31 PASSED`)**:
  - Linux (`RTX 2070`) `1080p`: `4:2:0 [h264_nvenc → h264-cuda]` `59.7 fps`, `dec=3.89/4.63 ms`, `enc=6.47/7.75 ms`, `total=10.59/12.21 ms`, `jitter=3.73 ms`; `4:4:4 [hevc_nvenc → hevc-cuda]` `59.6 fps`, `dec=4.96/5.68 ms`, `enc=5.93/7.29 ms`, `total=11.14/12.86 ms`, `jitter=3.78 ms`, `SSIM=0.9999`, `PSNR=48.53 dB`, `Stroke=100.0%`, Suite 4 `Idle=0` & `Cursor-Only Out-of-Band`, Suite 7 `max=310.44 ms`, Suite 8 `PLI=1/8 (16f)`, `84071→20278 B (-75.9%), rec_ssim=0.9999`.
  - Win11 (`RTX 4070 Ti SUPER`, deployed `localdesk.exe` `1.3.0`) `1080p`: `4:2:0` `58.9 fps`, `total=5.75/6.66 ms`, `jitter=1.62 ms`; `4:4:4` `58.9 fps`, `dec=2.25/2.71 ms`, `enc=3.29/3.71 ms`, `total=5.67/6.54 ms`, `jitter=1.44 ms`, `SSIM=0.9999`, `PSNR=48.53 dB`, `Stroke=100.0%`, Suite 7 `max=174.05 ms`, Suite 8 `PLI=1/8 (18f)`, `84360→20212 B (-76.0%)`.
  - Win11 (`RTX 4070 Ti SUPER`) `1440p`: `4:2:0` `58.8 fps`, `total=9.91/12.27 ms`, `jitter=4.18 ms`; `4:4:4` `58.9 fps`, `dec=3.88/4.53 ms`, `enc=5.59/6.17 ms`, `total=9.60/11.26 ms`, `jitter=2.49 ms`, `SSIM=0.9999`, `PSNR=48.19 dB`, `Stroke=100.0%`, Suite 7 `max=242.15 ms`, Suite 8 `PLI=1/8 (18f)`, `77928→35311 B (-54.7%)`.
- **Weak-Network `tc netem` & Live Cross-Machine Check (`SECRET_SCAN` / `noqueue` clean)**:
  - `tc netem` (`lo` UDP `19444`, `4Mbit 20±5ms 2% loss` 4.5s → cleared mid-session, `600f` `1080p 4:4:4`, `afc35ee`): ABR fast-dropped `12000→8400→5880→4116→2881 kbps` and recovered `2881→4400→5666→6721 kbps`, recovery-window `check-telemetry`: Viewer `13/13 PASS` (`total P95=14.90 ms`, `P99=38.04 ms`, `jitter=4.22 ms`, `loss=0.00%`), Host `9/9 PASS`.
  - Live `Win11 1.3.0 → msi 1.3.0` (`PID 362032`, `pw-dump` `Meta: Cursor max=1048624`, `1920x1080 4:4:4`, `30f`): `HEADLESS_OK` (`39.2 fps`, `enc=7.40/9.50 ms`, `net=3.77/31.21 ms`, `dec=2.03/2.37 ms`, `total=13.35/44.63 ms`), Viewer logged `received remote cursor shape shape_hash=9275107550052590602 width=24 height=24 hotspot_x=4 hotspot_y=4 visible=true`, 0 errors.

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
