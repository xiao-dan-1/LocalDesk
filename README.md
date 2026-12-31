# LocalDesk

**Built for LAN. Feels local.**<br>
为局域网而生，体验如同本机。

Low-latency LAN remote desktop for **Linux (Wayland)** and **Windows 10/11**, written in Rust over QUIC + H.264 / HEVC.

LocalDesk 是一款专注于极致局域网体验的高性能远程桌面。

## Product Philosophy · 产品哲学

- **Latency First** · 延迟优先
- **Pixel Perfect** · 像素级清晰
- **Native Feel** · 原生操作手感
- **LAN First** · 局域网优先

One question guides our architecture, performance optimizations, and feature choices.<br>
每一次架构设计、性能优化、功能取舍，都可以回到同一个问题。

> **Will this make it easier to forget you’re controlling another computer remotely?**<br>
> **它能否让用户更难察觉自己正在远程操作另一台电脑？**

## Release status

The current release is [v1.18.1](CHANGELOG.md#1181---2026-12-31). It fixes 17 edge cases and invariant violations across crates and speeds up five hot paths with techniques including AVX2 and SWAR. A new property test suite shrinks failing cases automatically. Consolidating shared code removed a net 820 lines of production code. This release adds no external dependencies.

[v1.18.0](CHANGELOG.md#1180---2026-12-29) expanded pairing, discovery and Viewer controls. Pair with a QR code or open a pairing link on Android. Find computers over mDNS, track them by fingerprint in `known_hosts` and wake them over the LAN. The Viewer adds an auto-hiding top toolbar. The desktop app can focus or gracefully close an existing Viewer and adds light and dark themes, a HiDPI tray, native shortcuts and an embedded Windows icon. The Host limits handshakes and pairing attempts, and adaptive bitrate control now accounts for encoder backpressure.

[v1.17.0](CHANGELOG.md#1170---2026-12-29) introduced the Linux and Windows desktop app. Use `localdesk-desktop` to launch the native Viewer, manage the local Host and switch displays from one app. The desktop app and `localdesk host-ctl` share authenticated local controls through `localdesk-control`.

[v1.16.1](CHANGELOG.md#1161---2026-12-29) builds on [v1.16.0](CHANGELOG.md#1160---2026-12-28). It unifies end-to-end video recovery, gives Web and FFI clients a shared bounded mailbox, and expands the release gate to 10 stages with `syn` AST boundary checks, QuickJS browser tests and Android verification.

[v1.11.0](CHANGELOG.md#1110---2026-12-19) enabled CUDA-GL by default on compatible Windows systems and added opt-in per-frame diagnostics on both platforms.

[v1.10.2](CHANGELOG.md#1102---2026-12-19) fixed telemetry checks, Wayland input cleanup, log rotation and control message error reporting.

[v1.10.1](CHANGELOG.md#1101---2026-12-19) fixed encoder startup failures, enabled CUDA device reuse across resolution changes on Linux and improved frame handling and color response measurements.

[v1.10.0](CHANGELOG.md#1100---2026-12-18) introduced `localdesk bench`, streaming recovery fixes and [ordered pointer input](#pointer-input-and-compatibility). Some later test builds also report `1.10.0`. For A/B tests, record the Git revision and SHA-256 of both Host and Viewer binaries.

The [1440p frame pacing investigation](docs/archive/FRAME_PACING_1_10.md) covers local GPU load, Windows desktop timing and Wi-Fi scans. Intermittent stalls and the two-hour color stability check remain open.

## Core Capabilities

- **Cross-platform Capture & Input**:
  - **Linux Host**: `xdg-desktop-portal` (`RemoteDesktop + ScreenCast + Clipboard`) + PipeWire capture with persistent `restore_token` reuse, PipeWire linear DMA-BUF (`modifier=0`) with cached `mmap` + `DMA_BUF_IOCTL_SYNC` + AVX2 write-combining copy, retention of the latest valid damage frame, and Host capture-loop pacing (default integer-divisor `max_framerate = target_fps`, e.g. `48 Hz` on `144 Hz` displays and `60 Hz` on `60/120 Hz`, overridable via `LOCALDESK_PW_MAX_FPS`), `SPA_META_Header` invalid/corrupted/cursor-only DMA-BUF filtering with immediate `cursor_pending` wakeup, `localdesk monitors` (Mutter `DisplayConfig`) + `localdesk authorize-monitors` (interactive multi-monitor + clipboard portal consent with atomic `0600` token preservation) + `--monitor reselect`, multi-stream single-active-node `StreamRc` hot-switch (`PwCommand::SwitchNode` with monotonic `frame_seq` and live `active_node_id` pointer routing), idle/minimized PipeWire suspension (`StreamRc::set_active`), recycled frame buffer pool, `CursorMode::Metadata` + `Meta::Cursor` / `Meta::VideoDamage` out-of-band cursor separation (with automatic `Embedded` fallback and zero-damage pure-cursor frame suppression), Wayland unattended/lock-screen/sleep resilience (`--unattended` 12s consent guard + `CaptureAvailabilityState`, `org.gnome.SessionManager.Inhibit`, `systemd-logind PrepareForSleep` watcher, `localdesk doctor` readiness audit, `localdesk-autolock.service`, Unix `SIGTERM` clean release), and out-of-band GNOME/GDM remote unlock (`localdesk unlock`).
  - **Windows Host**: DXGI Desktop Duplication with D3D11 zero-copy capture→NVENC GPU surface encoding (`D3D11CapturedSurface`), explicit multi-monitor enumeration & runtime hot-switching (`localdesk monitors`, `host --monitor <index|name|primary>`, live `ScreenCapturer::switch_monitor` with automatic rollback and dynamic `shared_bounds` mouse remapping), recycled frame buffer pool, Per-Monitor DPI v2 coordinate normalization, `SendInput` scancode injection (via compile-time keymap LUT), UIPI / Secure Desktop privilege block detection (`ControlMsg::InputBlockStatus` edge-triggered alerts with Viewer `[INPUT BLOCKED]` / `[UIPI BLOCK]` / standalone 3-line ASCII banner) and Windows `localdesk doctor` IL/desktop readiness diagnostics, Windows console QuickEdit hang prevention + VT ANSI auto-detection, display sleep inhibit (`SetThreadExecutionState`), GDI `BitBlt` initial static-desktop fallback, out-of-band DXGI cursor extraction (`GetFramePointerShape` + `PointerPosition`, eliminating per-frame CPU cursor cloning/compositing and emitting 0 video frames on cursor-only motion), early `AcquireNextFrame` `capture_us` telemetry stamping, and automatic DXGI pipeline/staging/shared-`MonitorBounds` recreation on `DXGI_ERROR_ACCESS_LOST` or display mode changes.
- **Cursor display and zero-copy video**. During active control, the Viewer uses the remote cursor shape as the native pointer when possible. Leaving the viewport or losing focus restores the local pointer. The overlay uses the local position during control and falls back to the Host's reported position. SDL and OpenGL share the same pixel and hotspot rounding. On Linux and Windows with compatible NVIDIA graphics, the desktop Viewer defaults to `auto`. It tries OpenGL presentation of 8-bit YUV444P and NV12 CUDA surfaces without CPU readback and falls back to SDL if interop fails. Set `LOCALDESK_VIEWER_RENDER=sdl` before starting the Viewer to force SDL.
- **Text quality and codec selection**. The default `--chroma 444` preserves full color resolution for text. With `--encoder auto`, the Host tries HEVC NVENC, H.264 NVENC and then software H.264 (`libx264`). With `--chroma 420`, it starts with H.264 NVENC.
  - **Backend selection**. `LOCALDESK_NVENC_BACKEND=auto` prefers native NVENC on drivers supporting API 12.0 or later. `native` also permits fallback if the driver or device fails. Use `ffmpeg` to bypass native NVENC. Windows can register DXGI textures directly with NVENC. Linux reuses CUDA resources on resize and uploads BGRA from host memory.
  - **Native rate control**. Native NVENC keeps `frameRateNum` fixed at the configured frame rate during bitrate changes. For variable frame rates, `AbrController` scales the utilization budget to the observed cadence, bounded to 40–100% of the nominal bitrate. With intra-refresh and CQ18, average and peak are set monotonically to the target bitrate, with a nominal 150 ms VBV and a 100,000-bit floor capped by 300 ms. Plain VBR fallback uses a 1.35× peak and 200 ms VBV at the ceiling, then 1.05× and 125 ms below it. The Host retries plain VBR if intra-refresh initialization fails.
  - **Viewer**. The Viewer tries hardware decoding for the incoming codec and can fall back to single-threaded software decoding of that same codec. Prewarming the hardware device reduces startup work. The CPU path reuses decoded frame buffers and uses AVX2 for YUV444P to BGRA conversion when available.
- **Closed-Loop ABR, Event-Driven Viewer & Congestion Resilience**: Uses CUBIC congestion control with a `64 KiB` initial window by default (`LOCALDESK_QUIC_CC=bbr` opt-in), `send_fairness(false)`, fast ACK thresholds (`max_ack_delay = 2 ms`), and decoupled Host QUIC video send (`write_all_chunks`) with bounded concurrent uni streams (`6`) and flow-control windows.
  - **Viewer**: Up to 4 concurrent video reads and 8 frames waiting for reordering, with a combined limit of 11. `VideoReorderBuffer` tracks repair generations across capture, QUIC writes and the reorder queue, preserves reference order, requests an IDR on overflow or a confirmed stream failure, and frees the oldest reader if all slots stay blocked for `500 ms`. After an accepted repair, it cancels blocked expired delta frames and resumes only from an independent keyframe. An incomplete read can still finish during a quiet desktop interval. An early end to the stream triggers recovery even if no later frame arrives. A newer IDR cancels superseded streams with `STOP_SENDING`. SDL wakeups are event-driven (`ViewerLatest` / `ViewerWakeEvent`), with dedicated `spawn_blocking` decoding.
  - **Host**: QUIC-driven fast-drop / slow-ramp bitrate control every `500 ms` (`AbrController` with sliding-window min-RTT, `bp_streak` debounce, and idle immunity). Deferred increases are rechecked on eligible recovery samples through the same anti-oscillation gate. Native NVENC applies bitrate cuts without forcing an IDR. Only FFmpeg HEVC NVENC retains the two-second cut cooldown. Before encoding a delta frame, the Host reserves a real queue slot and considers send pressure, RTT growth and recent frame size alongside its `25 ms` stall guard. PLI throttling remains at `250 ms`. The Host coalesces confirmed failures within this window and skips a deferred request if it has already sent a newer IDR. On Wayland, an accepted request wakes the existing capture wait. Native Linux NVENC can reuse the resident pixels of the same immutable pinned frame for a cached IDR, while the FFmpeg fallback reuses pinned Linux BGRA buffers. Video stream counts use actual QUIC stream indexes. Viewer control writes and the Linux Wayland portal input worker coalesce free pointer motion while preserving drag and key/button order. If capture goes idle after a skipped update, the Host retries the newest cached frame once when the same session has queue space, preserving its capture timestamp.
- **Idle suspension and display changes**. Minimizing the Viewer pauses capture. The Host can send a fresh keyframe from the cached frame when the Viewer resumes or reconnects to a static desktop. Switch monitors, toggle fullscreen or change resolution without reconnecting. The Viewer title shows the active monitor.
- **Encrypted transport and Host identity**. QUIC uses `quinn` and `rustls-ring` with an 81-byte `VideoFrameHeader`. The Host persists `host_cert.der`, `host_key.der` and `host_token` in a private directory (Unix permissions `0700` for the directory and `0600` for files). The Viewer can pin the certificate with `--tofu` and save a `known_hosts` alias.
- **Session takeover and reconnect**. The Host accepts new sessions after disconnects or invalid tokens. An authenticated Viewer can take over a session. On recoverable disconnects, the Viewer keeps its window open and retries with a backoff from 500 ms to 5 s unless started with `--no-reconnect`. It stops retrying after takeover, authentication failure or certificate rejection.
- **Observability, Real-Time OSD & Bidirectional Text + Image Clipboard**: Local rotating logs (`localdesk-*.log`), unified `serde_json`-backed 5s + `session_end` JSONL telemetry (`telemetry-*.jsonl`, `decode_queue` vs `decode_exec` split, `100 ms` active-motion `active_jitter_ms`, 36,000-sample `session_stats` with truncation flags) with `--log-level` / `--log-dir` (default `<config_dir>/logs`, `0700`/`0600` on Unix) and sensitive-field redaction (including live active encoder/decoder backend updates on fallback and live `width`/`height` on resize), low-overhead Viewer real-time OSD overlay (`--osd`, `Ctrl+Shift+I` / `I`, 2s sliding-window metrics plus `+{recent}/{total} (gap {gap})` drop summary), `check-telemetry` & `bench-remote` quantitative checks, NTP-style min-RTT `Ping`/`Pong` clock-offset calibration, `Welcome` capability negotiation, 256 KiB-bounded bidirectional plain-text clipboard sync, and out-of-band `16 MiB`-bounded bidirectional image clipboard (supporting native X11/XWayland `libX11`/`libXfixes` `INCR` + `wl-clipboard` fallback on Linux Viewer, `PNG`/`CF_DIBV5`/`CF_DIB` on Windows, `BMP`/`JPEG`/`WebP` → PNG transcoding, and image-over-URI/path priority when both text and image are present) over dedicated low-priority bidirectional QUIC streams with echo-loop suppression.

### Pointer input and compatibility

The Host and Viewer negotiate the pointer protocol during the QUIC handshake. Both ends must support `localdesk-v4` for resolution matching.

| Peers | Negotiated protocol | Pointer behavior |
| --- | --- | --- |
| Both support v4 | `localdesk-v4` | Inherits v3 pointer behavior, including reliable fallback, and adds optional resolution matching. |
| Highest common version is v3 and QUIC datagrams | `localdesk-v3` | Motion and cursor positions can use datagrams. Button and wheel actions travel reliably with their target coordinates when available. |
| Highest common version is v3 but datagrams are unavailable | `localdesk-v3` | Motion and cursor updates use the reliable control stream. |
| A current build and an older peer offering v1, including v1.9.0 | `localdesk-v1` | All pointer updates use the reliable stream. Packet loss can delay later updates. |
| A current build and a peer offering only `localdesk-v2` | None | The handshake fails. Current builds offer v4, v3 and v1. |

With v4 or v3, the Host discards stale motion and can buffer the latest move for each upcoming command. The Viewer can resend the latest pointer move once after 18 ms. The Host can do the same for a cursor position. If the Viewer cannot send the initial motion datagram, it sends that move reliably.

If you drag to one point and release at another, the Viewer sends the last pending move with the release. This also works when you release outside the viewport, where the release has no target. Earlier motion samples can still be combined or lost.

On Windows, the Host maps input to the selected monitor and prevents Windows from merging moves while a mouse button is held. If positioning fails, the Host blocks new mouse presses and wheel events until a move succeeds. It still attempts releases.

On focus loss, monitor changes or disconnect, the Host tries to release held keys and buttons. Failed releases remain pending for the next cleanup attempt. Windows may keep rejecting input while the desktop is locked or a higher-privilege window has focus.

## Usage

Check installed version:

```bash
localdesk --version
```

Global logging/telemetry flags (available on all subcommands): `--log-level <level>` (e.g. `error|warn|info|debug|trace`) and `--log-dir <path>`.

Set `LOCALDESK_VIEWER_SCALE_FILTER=auto|linear` to choose the CUDA-GL video filter. The default `auto` uses Lanczos2 with anti-ringing for scaled video and passes 1:1 pixels through unchanged. Use `linear` for bilinear filtering.

Set `LOCALDESK_DECODE_PROFILE` to a writable JSONL file path before launching `viewer` or `verify` to append per-frame decode timings in microseconds. Viewer also reports texture updates, drawing (including `draw_surface_us` and `fence_create_us`), receive-to-present time and overwritten frames. Use a separate file per run and exit normally to flush buffered output. Leave the variable unset or empty to disable profiling.

### 1. Start Host (controlled machine)

```bash
localdesk host --bind 0.0.0.0:9443
```

Optional flags: `--source auto|wayland|dxgi|synthetic`, `--monitor <index|name|primary|reselect>`, `--chroma 444|420`, `--encoder auto|hevc-nvenc|nvenc|x264`, `--fps 60`, `--bitrate 12000`, `--token <6-digit>`, `--ephemeral`, `--no-input`, `--unattended`.

List available monitors (`localdesk monitors`) before selecting `--monitor`, or check Linux Wayland / Windows Host privilege & desktop readiness (`localdesk doctor`).

### 2. Connect Viewer (controlling machine)

Optional `--match-resolution` is off by default. With v4 it requests the Viewer display’s physical resolution on the Windows Host. The Host restores the previous mode on disconnect unless the display was changed independently. An independent watchdog handles Host crashes.

First connection (Trust-On-First-Use pins Host SHA-256 into `known_hosts`; `--alias` optionally saves a friendly name):

```bash
localdesk viewer --addr <HOST_IP>:9443 --tofu --token <PAIRING_TOKEN> --alias msi
```

Subsequent connections (by IP:port or saved alias; `--fullscreen` starts in borderless fullscreen; `--osd` enables the real-time diagnostics overlay on startup; `--no-reconnect` exits on disconnect):

```bash
localdesk viewer msi
localdesk viewer --addr <HOST_IP>:9443 --fullscreen
```

Manage saved host profiles & aliases (pairing tokens are never printed):

```bash
localdesk hosts
localdesk hosts alias <HOST_IP>:9443 msi
localdesk hosts unalias msi
```

For explicit fingerprint pinning:

```bash
localdesk viewer --addr <HOST_IP>:9443 --fingerprint <SHA256_HEX> --token <PAIRING_TOKEN>
```

### 3. Remote Unlock (Linux GNOME Wayland)

Unlock a locked GNOME Wayland Host (or one started while locked in standby) out-of-band without evicting an active Viewer, with masked password input and automatic `systemd-run --user` routing when the Host was launched inside an SSH session:

```bash
localdesk unlock msi
```

Supports positional `<TARGET>` / `--addr`, `--tofu`, `--fingerprint <SHA256_HEX>`, `--token <PAIRING_TOKEN>`, and `--alias` (or reuses saved `known_hosts` credentials).

### 4. Viewer Shortcuts

- **Double-tap Right Ctrl** to toggle full keyboard grab. On Windows, a Viewer-scoped `WH_KEYBOARD_LL` hook forwards solo `Win`/`Super` and `Win+<Key>` combinations while grabbed. Otherwise `Win` stays local. Losing focus requests release of held inputs.
- **`Ctrl+Shift+F`** (ungrabbed; **`F`** in `--no-input` view-only mode): Toggle borderless desktop fullscreen (`[FS]` indicator).
- **`Ctrl+Shift+M`** cycles monitors when ungrabbed. Use **`M`** in `--no-input` mode. Switching requests release of held inputs and a fresh keyframe.
- **`Ctrl+Shift+1`** (ungrabbed): Toggle `1:1` native pixel size vs aspect-preserving fit.
- **`Ctrl+Shift+I`** (ungrabbed; **`I`** in `--no-input` view-only mode): Toggle the low-overhead OSD real-time diagnostics overlay.
- **`Ctrl+Shift+K`** (ungrabbed): Force IDR keyframe request.

### 5. Verification, Benchmarks & Telemetry

Build in a separate directory so the checks leave the installed Host binary untouched. Run these commands from the repository root.

```bash
cargo build --release --locked -p localdesk-app --target-dir target/bench-dev
export PATH="$PWD/target/bench-dev/release:$PATH"
localdesk verify --require-hw
localdesk verify --require-hw --width 2560 --height 1440
```

`verify` runs 10 loopback suites with 33 checks by default or 35 with `--require-hw`. They cover text and color quality, latency and jitter, keyframe recovery, idle capture, input, session takeover, resizing, congestion control, monitor switching and clipboard sync.

For a fast local feedback loop, use `./scripts/dev-check.sh`. The default `--changed` mode selects checks from the files changed from `HEAD`. Use `-p localdesk-app --bin localdesk -- reorder::` for a focused package and test filter, `--all` for the incremental workspace preflight, and `--tune-bin` to build the incremental `dev-release` tuning binary under `/var/tmp/localdesk-dev-inner`. The inner loop keeps its target directory outside the repository and enforces `-D warnings`.

Run the hermetic outer loop with `./scripts/check.sh --no-hw`, `./scripts/check.sh --hw-full`, or either with `--no-android` when the Android toolchain is intentionally unavailable. The default ten stages include 1080p hardware verification, Rust architecture probes, JavaScript tests in QuickJS, Android unit tests, live Host JNA tests and Android lint. Set `JAVA_HOME` to JDK 17 and `ANDROID_HOME` or `ANDROID_SDK_ROOT` to an SDK with API 35 and NDK 27.1.12297006. The fallback paths are `~/.local/opt/jdk-17` and `~/Android/Sdk`. Prime Cargo and Gradle caches before running offline. Missing tools, fewer than 94 Android tests, skipped tests or stale reports fail the run.

Each run takes a nonblocking lock on a fixed per-user build directory and clears it before and after use. If the lock is unavailable, concurrent or nested checks immediately use a fresh random directory with `sccache` disabled. When installed, `sccache` defaults to a `2G` limit and a separate Unix socket per `SCCACHE_DIR`. Set `LOCALDESK_NO_SCCACHE=1` to use plain `rustc`.

- **Idle capture**. The idle check starts when the synthetic desktop freezes. Each outstanding warmup frame can arrive once without counting as a new frame. Cursor-only updates must still arrive during the 550 ms observation window.
- **Input order** checks the full sequence of 200 moves and 50 key, button and wheel events after the Host shuts down. Extra, missing, reordered or mistargeted events fail the check. This uses reliable input and a recording injector. Desktop injection and datagram reordering need separate tests.

**Session telemetry** requires a log from a real session. After a Viewer session ends, run the following command to check hardware acceleration, latency, SDL presentation, jitter, dropped frames, codec errors and QUIC loss.

```bash
localdesk check-telemetry --role viewer
```

By default, `check-telemetry` reads the newest nonempty `telemetry-*.jsonl` file. Use `--file` to choose a log and `--role` or `--session-id` to filter sessions. Use `--last-intervals N` to check the last N five-second windows in place of the `session_end` summary. Add `--allow-sw` to permit software codecs.

To attribute the bottleneck and compare two runs with a noise floor, use `analyze-telemetry`. It reports median per-stage latency (encode, net, decode, present, total), jitter, bitrate, RTT, loss and the dominant bottleneck (`network_queue`, `bitrate_abuse`, `decode`, `encode`, `render`, or `mixed`).

```bash
localdesk analyze-telemetry --file ~/.config/localdesk/logs/telemetry-2026-12-23.jsonl --role viewer
localdesk analyze-telemetry --file candidate.jsonl --compare baseline.jsonl --fail-on-regression
localdesk analyze-telemetry --file telemetry.jsonl --role viewer --json
```

`--compare` treats the `--compare` file as the baseline. Differences below the median absolute deviation and 5% relative noise floor are reported as `within_noise`. `--fail-on-regression` exits non-zero only when a metric regresses beyond that floor. `--json` prints a single JSON document to stdout.

Even when using the session summary, the checker inspects each active interval for hardware fallback and missing required samples. With `--last-intervals N`, only the selected windows count. An idle window does not establish a hardware or jitter failure. A selection with no frames still lacks enough data to pass.

For short bursts of stutter, compare `active_jitter_ms` in the five-second records with the session summary. A low session P95 can hide a burst. To locate a delay, compare consecutive frame intervals at capture, send, receive and presentation. Jitter alone cannot identify the cause.

#### Unified benchmarks

Use the build above for `bench local`, `bench remote` and `bench compare`. Only unified reports can be passed to `bench compare`. The older `bench-remote` command produces a single round with `--json`.

**Local A/B test.** Run the first command with a baseline build that supports `bench`, then the second with the candidate on the same machine. Keep resolution, codec, drivers and load fixed. `bench local` repeats the QUIC loopback verification suites for image quality, latency, jitter and recovery. It does not measure desktop capture or a physical display.

```bash
# Baseline build
localdesk bench local --width 2560 --height 1440 --rounds 3 --require-hw --out baseline.json
# Candidate build
localdesk bench local --width 2560 --height 1440 --rounds 3 --require-hw --out candidate.json
localdesk bench compare baseline.json candidate.json --fail-on-regression --json > comparison.json
```

**Live remote test.** Use a paired Host alias (here `msi`) or `IP:port`. **The test moves the remote pointer and can take over an active session.** For color response and 60 Hz animation, run [win-bench-stimulus.ps1](scripts/win-bench-stimulus.ps1) on the Windows Host's interactive desktop and capture its primary display. The script covers that display. Press Esc to exit.

```bash
localdesk bench remote msi --rounds 3 --duration-secs 10 --cursor-probes 60 --mtp-probes 30 --out remote.json
```

For a single session, use the following alternative.

```bash
localdesk bench-remote msi --duration-secs 10 --cursor-probes 60 --mtp-probes 30
```

Each round measures cursor round trips, color changes and frame pacing in that order. `--duration-secs` controls only the pacing phase. The color probe measures the software response to a pointer move. `--headless` skips Viewer presentation.

**Remote sample requirements.** Each enabled probe in `bench remote` needs at least one valid sample in **every round**, with P50, P95 and P99 values. Partial timeouts are recorded. A round with no valid sample fails the corresponding coverage check.

| Probe | What counts as a sample | Disable with | Coverage check |
| --- | --- | --- | --- |
| Cursor round trip | A new position report matches both target coordinates within tolerance | `--cursor-probes 0` | `cursor_rtt.coverage` |
| Color response | The expected color appears on a frame captured after the request, outside the clock uncertainty window | `--mtp-probes 0` | `mtp.coverage` |

Under `rounds[].report`, check `cursor_rtt.count` and `motion_to_photon.count` for sample counts. With no samples, the corresponding summary is `null`. Review `cursor_timeouts`, `mtp_timeouts` and `mtp_skipped_reason`. If the center patch was missing, check that the stimulus is visible on the captured screen. Even with both probes disabled, the pacing phase moves the pointer.

The color probe pairs the clock offset with half the round-trip time from the same ping. It skips measurement without a clock sample. A failed pixel read raises an error. The smoothness phase no longer samples the center pixel.

The probe waits up to 600 ms for the response. It checks for further frames until 120 ms after sending the request. A late response can leave no time for that check. Under `rounds[].report`, `mtp_observations` counts probes with a later matching capture (`unchanged`), a later unexpected color (`changed`), or no newer capture (`no_followup`). A change still counts if the target color returns. The `mtp.followup` check runs only when a later capture exists and fails on any such change. A static desktop may send a single frame. That frame can establish response time but cannot prove continued color stability. `uncertain_timeouts` counts timeouts where a matching frame had ambiguous capture timing.

A Host running this revision gives a cached keyframe a new sequence number and preserves its original capture timestamp. Such a replay cannot demonstrate a new capture. On resume, capture-to-encode and total latency for that frame include time in the cache. Older Hosts can refresh the timestamp on replay, so use updated peers for this check.

**Reports and automation**

- Both suites record build metadata, per-round results, CPU, memory and available GPU metrics. For optional Host sampling, add `--host-ssh <alias>` to `bench remote`. This SSH alias is independent of the LocalDesk target and must support a non-interactive Linux or WSL shell.
- Use `--json` for a single JSON document on stdout. Console diagnostics go to stderr. For `bench local` and `bench remote`, `--out FILE` also saves the report. Using `--out` alone keeps the text summary. Check the exit status even if you received a report.
- Compare local reports with local reports and remote reports with remote reports. Keep the display mode and enabled probes consistent. Review environment warnings. `bench compare` rechecks probe coverage in both reports, including older schema 1 reports.
- `--fail-on-regression` returns a nonzero status for a regression, a failed candidate check or an incomplete comparison. Check `candidate_gates_passed` and `comparison_complete` even when `regressed_count` is zero. Comparison can be incomplete if a round is missing or if the candidate lacks a baseline metric needed to detect regressions.

### 6. Unattended Host Services (Optional)

- **Linux (`systemd --user`, GNOME Wayland)**:

  1. Run `localdesk host` interactively once in the desktop session (or run `localdesk authorize-monitors` to authorize multiple monitors cleanly without overwriting your existing token on cancel) and accept the GNOME Portal share prompt to persist `restore_token` (`~/.config/localdesk/wayland_rd_restore_token`).
  2. Install and enable the `--unattended` user service (add `--with-autolock` when pairing with GDM `AutomaticLogin` for cold-reboot lock-screen standby + `localdesk unlock`):

  ```bash
  localdesk doctor
  ./scripts/install-linux-user-service.sh --dry-run --with-autolock
  ./scripts/install-linux-user-service.sh --install --with-autolock   # optional: --bin <path> --args "<host args>"
  systemctl --user daemon-reload
  systemctl --user enable --now localdesk-host.service
  systemctl --user enable localdesk-autolock.service
  ```

- **Windows (Session 1 interactive logon, defaults to `-RunLevel Highest` (`High IL`) for elevated app control — run once from Administrator PowerShell; pass `-RunLevel Limited` if non-elevated mode is explicitly desired)**:

  ```powershell
  .\scripts\install-win11-logon-task.ps1 -BinaryPath "C:\path\to\localdesk.exe" -DryRun
  .\scripts\install-win11-logon-task.ps1 -BinaryPath "C:\path\to\localdesk.exe"   # optional: -HostArgs / -TaskName / -RunLevel Highest|Limited
  Start-ScheduledTask -TaskName 'LocalDeskHost'
  ```

## Platform & Distribution Notes

- **Linux (Wayland)**: ScreenCast/RemoteDesktop tokens are persisted under `~/.config/localdesk/` (`0600`) to avoid repeated GNOME permission prompts.
- **Windows**: Run `localdesk.exe host` inside an interactive user session (**Session 1**, not Session 0 SSH/service; use `-RunLevel Highest` / Administrator so UIPI does not block elevated windows like `v2rayN` or Task Manager) and allow inbound **UDP 9443** in Windows Defender Firewall.
- **Portable Windows Bundle (`./scripts/build-win64.sh`)**: Bundles `localdesk.exe` alongside `SDL2.dll` (zlib license) and FFmpeg shared DLLs (LGPL/GPL depending on build configuration).

## Known Limitations

- Interactive `High IL` (`-RunLevel Highest`) covers elevated desktop apps; UAC Secure Desktop (`Winlogon`) and Windows lock screens remain out of scope (they require a `SYSTEM` service).
- If the Viewer struggles to decode HEVC `4:4:4`, try `--chroma 420 --encoder auto` on the Host. This selects H.264 and reduces color resolution. A Viewer switching to software decoding does not change the format the Host sends.
- X11 fallback, audio streaming, and file transfer are out of scope.
