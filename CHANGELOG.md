# Changelog

All notable changes to LocalDesk are documented in this file.

## [1.6.0] - 2026-12-14

### Added
- **In-session multi-monitor hot-switch (`0d75f9c`, `0b171c2`, `b458875`, `5a90160`)**:
  - **Wire & trait (`0d75f9c`)**: Appended `MonitorInfoMsg`, `ControlMsg::MonitorList` (`13`), and `ControlMsg::SwitchMonitor` (`14`) while keeping wire discriminants `0..=12` intact (`localdesk-proto`), plus `CaptureMonitor` and `ScreenCapturer::{monitors, switch_monitor}` (`localdesk-core`).
  - **Host scheduler & Viewer ergonomics (`0b171c2`)**: Added `send_initial_monitors`, latest-wins `pending_monitor_switch` handling with `InputGuard::release_all()`, buffer recycling, cursor/pacer reset, immediate IDR + `MonitorList` broadcast (`host.rs`), and Viewer `Ctrl+Shift+M` (ungrabbed control + `emit_release_all`) / `M` (`--no-input` view-only) hotkeys with `[Mon X/N: <name>]` title-bar indicator (`viewer.rs`).
  - **Windows DXGI runtime switch (`b458875`)**: Implemented `DxgiCapturer::{monitors, switch_monitor}` via `recreate_duplication_inner(reason, false)` with clean pointer-state reset, dynamic `shared_bounds` coordinate remapping, and automatic rollback to the previous monitor selector on error (`localdesk-capture-windows`).
  - **Linux Wayland multi-stream single-active-node switch & `authorize-monitors` (`5a90160`)**: Enabled `.set_multiple(true)` in Portal `SelectSources`, matched streams to Mutter connectors via `match_portal_streams_to_monitors`, refactored `run_pipewire_loop` onto `PwCommand::{Quit, SwitchNode}` + `StreamRc` (keeping only the active monitor node streaming, routing live `active_node_id` pointer coordinates in `spawn_input_worker`), and added `localdesk authorize-monitors` (`--view-only`) to interactively authorize multiple monitors with atomic `0600` token preservation (`localdesk-capture-linux`, `main.rs`).
- **Linux Wayland unattended hardening & readiness (`f9ca68a`)**: Added `CaptureAvailabilityState` (`Ready`/`Locked`/`PortalNotReady`/`ConsentRequired`), `host --unattended` (12s portal consent timeout without deleting `restore_token`), `systemd-logind PrepareForSleep` invalidation/resume recovery watcher, `localdesk doctor` (7-point readiness check), `scripts/localdesk-autolock.service` + `install-linux-user-service.sh --with-autolock`, and updated `localdesk-host.service` portal unit ordering.
- **Suite 9 automated verification (`09db0ea`)**: Added `9. Multi-Monitor Switch` (`MultiMonitorCapturer` testing same-resolution `0->1` and cross-resolution `1->2->0` switches, `<= 500 ms` latency, `SSIM >= 0.96`, strictly monotonic `seq`, and `0` stuck keys), expanding `localdesk verify --require-hw` from `31` to `33` checks.

### Fixed
- **Monotonic `frame_seq` across PipeWire `SwitchNode` & static cached IDR (`cec4b85`)**: Moved `frame_seq` onto `WaylandRuntime` (separating `stream_frames` for pacer/first-frame logs) and added `ensure_monotonic_frame_seq` in `host.rs` so Viewer's `VideoSeqTracker` never drops post-switch or static-IDR frames (`seq_gap_dropped == 0`), verified live on `msi` `eDP-1 ↔ HDMI-1` (`11.05–11.40 ms` switch time).

### Baseline Verification (v1.6.0 `--locked`)
- **Unit & Integration Tests**: Linux `cargo test --locked --offline --workspace` passed `134/134` (`4` ignored benchmarks/profilers, 0 warnings); `./target/release/localdesk --version` -> `localdesk 1.6.0`; `./target/release/localdesk doctor`: `0 blocking failure(s), 0 warning(s)` (all 7 checks PASS); Linux `--release` & `./scripts/build-win64.sh` (`--locked --offline`) built with 0 warnings; `sha256sum -c dist/SHA256SUMS.txt`: `OK` (`target/release/localdesk`: `09a73ad7d48e6b7929c7befa6fe07b105c1642abbaa6846d63215279f122d123`, `dist/localdesk-win64/localdesk.exe`: `13e525a22aaeaaa3e3c1524bde2c996fd45401ee18b83f847ce61d7c860510e2`).
- **Multi-Monitor & Live Dual-Machine Cutover**:
  - `msi` (`./target/release/localdesk authorize-monitors` + `localdesk-host.service`, `MainPID=579001`, `active` & `enabled`): authorized `[0] eDP-1 (1920x1080, primary)` & `[1] HDMI-1 (1920x1080)` (`stream_count=2`, `max_framerate=60/1`, `cursor_mode=Metadata`, `DataType::DmaBuf`, `hevc_nvenc`, 0 errors); live Win11 → `msi` `Ctrl+Shift+M` `eDP-1 ↔ HDMI-1` switching verified at `11.05–11.40 ms` with `seq_gap_dropped = 0`. *(Empirical `pw-profiler -J` note: secondary `HDMI-1` attached to secondary `nvidia` GPU `card0` vs `i915` `card1` outputs `~37.6–38.2 Hz` from `gnome-shell` regardless of `LOCALDESK_PW_MAX_FPS=60` vs `120`.)*
  - `Win11` (`localdesk-v1.6.0.exe` swapped cleanly to `localdesk.exe` with `localdesk.v1.5.0.bak.exe` preserved; `localdesk-v1.6.0.exe monitors`): `[0] \\.\DISPLAY5 (NVIDIA GeForce RTX 4070 Ti SUPER, 2560x1440, 0,0, yes)`.
- **`localdesk verify --require-hw` (`33/33 PASSED`)**:
  - Linux (`RTX 2070`) `1080p`: `4:2:0 [h264_nvenc → h264-cuda]` `59.7 fps`, `dec=3.92/4.97 ms`, `enc=6.75/8.36 ms`, `total=11.06/12.59 ms`, `jitter=5.65 ms`; `4:4:4 [hevc_nvenc → hevc-cuda]` `59.7 fps`, `dec=5.17/6.23 ms`, `enc=6.74/8.36 ms`, `total=12.14/14.25 ms`, `jitter=5.10 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=337.18 ms`, Suite 8 `56464→20211 B (-64.2%), rec_ssim=0.9998`, Suite 9 `max=355.7 ms (61/356/338)`, `ssim=0.9998`, `held=0/1, release_all=1`.
  - Win11 (`RTX 4070 Ti SUPER`, `1.6.0`) `1080p`: `4:2:0` `58.8 fps`, `dec=1.86/2.03 ms`, `enc=3.41/3.72 ms`, `total=5.41/5.78 ms`, `jitter=1.05 ms`; `4:4:4` `58.8 fps`, `dec=2.04/2.22 ms`, `enc=3.11/3.39 ms`, `total=5.29/5.61 ms`, `jitter=1.06 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=153.36 ms`, Suite 8 `56584→20213 B (-64.3%), rec_ssim=0.9998`, Suite 9 `max=154.4 ms (32/154/151)`, `ssim=0.9998`, `held=0/1, release_all=1`.
  - Win11 (`RTX 4070 Ti SUPER`, `1.6.0`) `1440p`: `4:2:0` `59.0 fps`, `dec=3.03/3.31 ms`, `enc=6.08/6.51 ms`, `total=9.29/9.84 ms`, `jitter=1.76 ms`; `4:4:4` `58.8 fps`, `dec=3.66/4.01 ms`, `enc=5.55/6.41 ms`, `total=9.38/10.31 ms`, `jitter=2.01 ms`, `SSIM=0.9999`, `PSNR=45.87 dB`, `Stroke=100.0%`, Suite 7 `max=191.71 ms`, Suite 8 `54476→32445 B (-40.4%), rec_ssim=0.9998`, Suite 9 `max=207.9 ms (43/208/208)`, `ssim=0.9997`, `held=0/1, release_all=1`.

## [1.5.0] - 2026-12-14

### Added
- **Classified Viewer auto-reconnect (`becbf7c`)**: Added `CLOSE_CODE_NORMAL=0` / `AUTH_REJECTED=1` / `PROTOCOL_ERROR=2` / `CLOSE_CODE_EVICTED_TAKEOVER=3` and `DisconnectKind` (`localdesk-transport`, `host.rs`), keeping the Viewer SDL window persistent across recoverable disconnects (`500 ms..5 s` exponential backoff, `--no-reconnect` opt-out, immediate grab/cursor/held-key release on drop) while stopping cleanly without retry on `Takeover` eviction or auth/cert rejection (`viewer.rs`).
- **Unattended Host service templates (`becbf7c`)**: Added opt-in `scripts/localdesk-host.service`, `scripts/install-linux-user-service.sh` (`--dry-run` / `--install`), and `scripts/install-win11-logon-task.ps1` (Session 1 interactive logon template with `-DryRun`).
- **Multi-monitor enumeration & selection (`7b681e0`)**: Added `localdesk monitors` and `host --monitor` (`MonitorInfo`, `select_monitor_index`, `list_dxgi_monitors`, `DxgiCapturer::new_with_monitor` with primary fallback in `localdesk-capture-windows`; `WaylandMonitorInfo`, `list_wayland_monitors` via Mutter `DisplayConfig.GetCurrentState`, and `--monitor reselect` token reset in `localdesk-capture-linux`).
- **1440p GPU/copy breakdown profiler (`b3f9e2d`)**: Added `#[cfg(test)]` `encode_profiled` / `decode_profiled` and `#[ignore]` `profile_1440p_copy_and_codec_breakdown` (`localdesk-media`), measuring `RTX 2070` `1440p 4:4:4` (`cuda_readback 3.41 ms + avx2_csc 2.34 ms = 5.85 ms`, `66.0%` of `8.86 ms` decode P50).

### Changed
- **Wayland PipeWire integer-divisor pacing (`ab902d7`)**: Default `maxFramerate` to `target_fps` (overridable via `LOCALDESK_PW_MAX_FPS`), emitting an exact integer-divisor `48 Hz` on `144.003 Hz` displays and `60 Hz` on `60/120 Hz` displays, cutting live `Host Inter-Frame Jitter P95` from `18.80–22.59 ms` to `14.56 ms` (`Host check-telemetry` `9/9 PASS`).
- **Anti-oscillation ABR mild-backpressure debounce (`a72c18b`)**: Added `bp_streak` to `AbrController` (`localdesk-core`) requiring 2 consecutive `queue_backpressure 2..=3` ticks before `0.85x` drop while keeping `>=4` and `severe_congestion` immediate.

### Fixed
- **Verify Suite 4 1440p drain window (`ca9b1f0`)**: Updated `verify.rs` Suite 4 `200 ms` drain loop inner timeout from `20 ms` to `rem.min(80 ms)` so a single in-flight `1440p` frame drains before the strict `550 ms` `idle_frames == 0` check without relaxing any threshold.

### Baseline Verification (v1.5.0 `--locked`)
- **Unit & Integration Tests**: Linux `cargo test --locked --offline --workspace` passed `123/123` (`4` ignored benchmarks/profilers, 0 warnings); `./target/release/localdesk --version` -> `localdesk 1.5.0`; Linux `--release` & `./scripts/build-win64.sh` (`--locked --offline`) built with 0 warnings; `sha256sum -c dist/SHA256SUMS.txt`: `OK` (`target/release/localdesk`: `8e59dd7eff10a7afa524e5806f7abd845fe09089568e359b2b527d74c85f4555`, `dist/localdesk-win64/localdesk.exe`: `bc8b4bffdf8111d7492bab81513bd8e10c8462860498c457d2f8a7a3a700bebf`).
- **Multi-Monitor & Live Host**:
  - `msi` (`./target/release/localdesk monitors`): `[0] HDMI-1 (AOC 2491W, 1920x1080@60.000Hz, 0,0)` & `[1] eDP-1 (CMN 0x1760, 1920x1080@144.003Hz, 1920,0, primary)`.
  - `Win11` (`localdesk-v1.5.0.exe monitors` via Session 1): `[0] \\.\DISPLAY1 (NVIDIA GeForce RTX 4070 Ti SUPER, 2560x1440, 0,0, primary)`.
  - `msi` `systemd --user` (`localdesk-host.service`, `active` & `enabled`, `PID 546396`): `reusing saved Wayland RemoteDesktop restore_token`, `max_framerate=60/1`, `cursor_metadata=true`, `DataType::DmaBuf`, `hevc_nvenc`, listening on `0.0.0.0:9443`, 0 errors.
- **`localdesk verify --require-hw` (`31/31 PASSED`)**:
  - Linux (`RTX 2070`) `1080p`: `4:2:0 [h264_nvenc → h264-cuda]` `59.7 fps`, `dec=4.01/5.12 ms`, `enc=6.96/8.66 ms`, `total=11.45/12.95 ms`, `jitter=5.19 ms`; `4:4:4 [hevc_nvenc → hevc-cuda]` `59.6 fps`, `dec=5.18/6.54 ms`, `enc=6.62/8.29 ms`, `total=12.09/14.22 ms`, `jitter=4.51 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=360.18 ms`, Suite 8 `56464→20211 B (-64.2%), rec_ssim=0.9998`.
  - Linux (`RTX 2070`, uncontested) `1440p`: `4:2:0` `59.0 fps`, `dec=9.04/10.62 ms`, `enc=12.99/15.09 ms`, `total=22.45/24.75 ms`, `jitter=4.53 ms`; `4:4:4` `57.3 fps`, `dec=10.61/12.89 ms`, `enc=13.99/16.52 ms`, `total=24.74/30.03 ms`, `jitter=5.15 ms`, `SSIM=0.9999`, `PSNR=45.87 dB`, `Stroke=100.0%`, Suite 7 `max=357.02 ms`, Suite 8 `54476→32445 B (-40.4%), rec_ssim=0.9998`. *(Note: running concurrently against an active/idle NVENC context on `RTX 2070` scored `28–30/31` due to `1440p 4:4:4` `P50=25.18–27.63 ms > 25.00 ms`.)*
  - Win11 (`RTX 4070 Ti SUPER`, swapped live `localdesk.exe` `1.5.0`) `1080p`: `4:2:0` `59.0 fps`, `dec=1.91/2.16 ms`, `enc=3.52/4.04 ms`, `total=5.58/6.41 ms`, `jitter=1.11 ms`; `4:4:4` `58.8 fps`, `dec=2.08/2.31 ms`, `enc=3.14/3.51 ms`, `total=5.36/5.81 ms`, `jitter=1.11 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=169.93 ms`, Suite 8 `56584→20213 B (-64.3%), rec_ssim=0.9998`.
  - Win11 (`RTX 4070 Ti SUPER`) `1440p`: `4:2:0` `58.9 fps`, `dec=3.29/3.84 ms`, `enc=6.56/7.32 ms`, `total=10.03/10.78 ms`, `jitter=2.12 ms`; `4:4:4` `58.9 fps`, `dec=3.84/4.45 ms`, `enc=6.05/6.97 ms`, `total=10.09/11.24 ms`, `jitter=2.65 ms`, `SSIM=0.9999`, `PSNR=45.87 dB`, `Stroke=100.0%`, Suite 7 `max=194.74 ms`, Suite 8 `54476→32445 B (-40.4%), rec_ssim=0.9998`.

## [1.4.0] - 2026-12-13

### Added
- **Wayland linear DMA-BUF capture & cached `mmap` (`49c7afd`)**: Negotiate PipeWire linear DMA-BUF (`modifier=0`, `allow_dmabuf=true`) with a persistent `DmaBufMapCache`, `DMA_BUF_IOCTL_SYNC` read bracketing, AVX2 write-combining memory copy (`copy_from_wc_memory`), and pre-copy `PipeWireFramePacer` (`ScreenCapturer::is_self_paced`, `max_framerate=75/1`) in `localdesk-capture-linux`, `localdesk-core`, and `host.rs`.
- **Frame buffer recycling & decoupled QUIC send path (`51eb45c`)**: Added `ScreenCapturer::recycle_frame_buffer` across `localdesk-core`, `localdesk-capture-linux`, and `localdesk-capture-windows`, removed per-frame `last_raw` cloning in `host.rs`, and decoupled QUIC video sends from ABR/telemetry/control loops via `spawn_video_send_task`.
- **Unix `SIGTERM` shutdown & expanded regression/property tests (`4ab299b`)**: Added Unix `SIGTERM` graceful shutdown in `host.rs` releasing Wayland inhibit leases cleanly, plus historical bug regression/property tests and multi-trial microbenchmarks (`113` active tests + `3` ignored benchmark suites).

### Changed
- **Hardened ABR, bounded QUIC concurrency & tighter VBV (`51eb45c`, `4ab299b`)**: Added sliding-window min-RTT tracking, 2-tick debounce, coarse recovery, and queue backpressure (`>=5`) `severe_congestion` triggers to `AbrController`; bounded QUIC concurrent unidirectional streams (`6`) and flow-control windows (`localdesk-transport`); and tightened NVENC/capped-VBR `maxrate` (`1.35x`, `1.05x` throttled) and `bufsize` (`0.75s`, `0.35s` throttled).
- **Unified `serde_json` telemetry schema & zero-alloc hot paths (`4ab299b`)**: Unified host/viewer JSONL serialization (`observability.rs`) and `check-telemetry` parsing (`telemetry_check.rs`) via `serde_json`, added a compile-time keymap LUT (`keymap.rs`), zero-alloc `[u8; 81]` `VideoFrameHeader` framing (`localdesk-proto`), 4-thread `f32` `evaluate_bgra_quality` (`quality.rs`), and deduplicated helper logic across `host.rs`, `verify.rs`, and `localdesk-capture-windows`.

### Baseline Verification (v1.4.0 `--locked`)
- **Unit & Integration Tests**: Linux `cargo test --locked --offline --workspace` passed `113/113` (`3` ignored benchmarks, 0 warnings); `./target/release/localdesk --version` -> `localdesk 1.4.0`; Linux `--release` & `./scripts/build-win64.sh` (`--locked --offline`) built with 0 warnings; `sha256sum -c dist/SHA256SUMS.txt`: `OK` (`target/release/localdesk`: `35ae5116...12b31`, `dist/localdesk-win64/localdesk.exe`: `54fd78a0...4e223`).
- **`localdesk verify --require-hw` (`31/31 PASSED`)**:
  - Linux (`RTX 2070`) `1080p`: `4:2:0 [h264_nvenc → h264-cuda]` `59.7 fps`, `dec=4.10/5.00 ms`, `enc=6.84/8.32 ms`, `total=11.32/12.71 ms`, `jitter=4.48 ms`; `4:4:4 [hevc_nvenc → hevc-cuda]` `59.8 fps`, `dec=5.12/6.11 ms`, `enc=6.57/7.77 ms`, `total=11.96/13.22 ms`, `jitter=4.31 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=340.40 ms`, Suite 8 `PLI=1/8 (16f)`, `56464→20211 B (-64.2%), rec_ssim=0.9998`.
  - Linux (`RTX 2070`) `1440p`: `4:2:0` `59.0 fps`, `dec=8.17/10.62 ms`, `enc=11.98/15.26 ms`, `total=20.39/24.81 ms`, `jitter=5.05 ms`; `4:4:4` `58.3 fps`, `dec=10.30/12.54 ms`, `enc=13.49/16.22 ms`, `total=24.14/27.58 ms`, `jitter=7.24 ms`, `SSIM=0.9999`, `PSNR=45.87 dB`, `Stroke=100.0%`, Suite 7 `max=398.95 ms`, Suite 8 `PLI=1/8 (16f)`, `54476→32445 B (-40.4%), rec_ssim=0.9998`.
  - Win11 (`RTX 4070 Ti SUPER`, staged side-by-side `localdesk-v1.4.0.exe` `1.4.0`) `1080p`: `4:2:0` `58.9 fps`, `dec=1.94/2.14 ms`, `enc=3.46/3.83 ms`, `total=5.55/6.00 ms`, `jitter=1.48 ms`; `4:4:4` `58.9 fps`, `dec=2.08/2.26 ms`, `enc=3.22/3.57 ms`, `total=5.44/5.88 ms`, `jitter=1.25 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=140.98 ms`, Suite 8 `PLI=1/8 (18f)`, `56584→20213 B (-64.3%), rec_ssim=0.9998`.
  - Win11 (`RTX 4070 Ti SUPER`) `1440p`: `4:2:0` `59.0 fps`, `dec=3.10/3.40 ms`, `enc=6.02/6.49 ms`, `total=9.30/9.91 ms`, `jitter=1.26 ms`; `4:4:4` `58.9 fps`, `dec=3.48/3.75 ms`, `enc=5.47/6.02 ms`, `total=9.14/9.73 ms`, `jitter=1.31 ms`, `SSIM=0.9999`, `PSNR=45.87 dB`, `Stroke=100.0%`, Suite 7 `max=154.78 ms`, Suite 8 `PLI=1/8 (18f)`, `54476→32445 B (-40.4%), rec_ssim=0.9998`.
- **Live Wayland DMA-BUF & Hardened ABR Telemetry (`4ab299b`, `49c7afd`)**:
  - Live `4ab299b` Wayland LAN closed-loop: reduced forced IDRs (`3–10 → 1`) and Viewer `P99` (`51.6–59.4 ms → 21.1–25.6 ms`); `telemetry-2026-12-13.jsonl` `session_id=2` (`1718.01 s`, `59,001f`, `10.100.50.102`): `enc=6.35/7.39/10.28 ms`, `loss=0.01%`, `frames_dropped=0`.
  - Live `49c7afd` `msi` Host (`PID 473093`, `DataType::DmaBuf`, `modifier=0`): `copy_us=4019` (`seq=0`) / `3315` (`seq=60`, `cached_maps=8`); 24.8 min session `session_id=4` (`1489.64 s`, `87,603f`, `59.30 fps`): `enc=5.95/7.09/8.06 ms` (vs `v1.3.0` `session_id=3` `6.97/8.52/9.80 ms`), `loss=0.03% (80/302250)`, `frames_dropped=0`, `codec_errors=0`.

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
