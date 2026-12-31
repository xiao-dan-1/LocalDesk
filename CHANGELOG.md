# Changelog

All notable changes to LocalDesk are documented in this file.

## [Unreleased]

## [1.18.3] - 2026-12-31

### Fixed
- **Desktop darkening and gaps during partial redraws** (`bcb12b1`). LocalDesk now vendors `iced_tiny_skia` in `third_party/iced_tiny_skia` via `[patch.crates-io]`. The renderer clips retained-buffer draws to damaged regions and includes shadows, strokes, glyphs and fractional pixels in the damage bounds. Desktop cards retain their contrast without shadows, and icons reuse cached geometry. L1–L3 checks cover renderer invariants, compare partial and full redraws offscreen and verify that `dev-check.sh` routes changes to the vendored renderer.
- **Viewer taskbar grouping and repeated focus requests** (`df61d1a`). The desktop and Viewer share application and tray icon generation and `DESKTOP_APP_ID` in `localdesk-control::icon`. The native Viewer uses the same window icon and identifies itself as `localdesk-desktop` through X11 `WM_CLASS` and the Wayland app ID so desktop shells can group the windows together. The Viewer enforces a 320×240 minimum and recovers from invalid window sizes. Repeated focus requests use `X11NetActiveWindow`, `SdlRestoreThenRaise` or `SdlRaiseOnly` according to the platform and window state to keep an active window from collapsing. The workspace suite now covers 904 tests, including 57 in `localdesk-desktop` and 20 in `architecture.rs`.

## [1.18.2] - 2026-12-31

### Changed
- **Sequoia desktop redesign and vector rendering** (`efb49b8`, `9ac2531`). The sidebar and workspace adapt to the window size. Semantic design tokens in `tokens.rs` and reusable controls in `components.rs` give the views a consistent appearance. Rounded icons and device badges in `icons.rs` use only the `geometry` feature of `iced_tiny_skia`, keeping the renderer CPU-only and free of `wgpu`. The app discards stale copy-link results when the pairing view changes. Rotating a code requires confirmation. Dialogs guard focus and block background actions. Seventeen new interaction and offscreen rendering tests bring the desktop suite to 46. They use the native renderer and a test-only dependency on `iced_runtime`. The 15 tests in `architecture.rs` include checks on renderer dependencies.
- **English and Simplified Chinese documentation** (`a3e1ecc`, `4381327`, `8aa2cac`). The shorter `README.md` and new `README.zh-CN.md` link to four manuals in `docs/` (`unattended-host.md`, `protocol-and-input.md`, `benchmarks-and-telemetry.md` and `development.md`). The L4 documentation now reflects the L1–L3 checks. Rust comments and library error messages are clearer.

### Fixed
- **L1 safety, authentication and session state** (`6857c2d`). BGRA conversion checks odd widths and strides. The CSC worker pool synchronizes shutdown with draining, and CUDA-GL and NVENC handles have a single owner responsible for release. Windows restricts system DLL loading to the system directory and preserves display-mode watchdog errors. Authentication now validates `SecretToken` during deserialization, checks IPC access, wipes partial passwords with volatile writes and uses a common lock. Display switches propagate cursor state, and pausing the FFI invalidates pending frames. Web fixes cover logout, write deadlines, fragment login and input release. Android recovers from decoder failures, bounds scale to finite values and checks for cancellation during clipboard and refresh operations.
- **L2 and L3 test and CI checks** (`33a900b`, `e85f8e5`). Stricter workspace Rust and Clippy checks deny `unwrap_used`, `expect_used`, `panic`, `exit`, `mem_forget` and `allow_attributes`. Kotlin and Android lint treat warnings as errors. AST checks cover all 13 crates. New unit, property, QuickJS and Android tests extend coverage, and each required suite must run at least one test. `dev-check.sh` routes mixed changes to the appropriate checks. `install-linux-user-service.sh` quotes paths and writes files atomically. Windows installers resolve defaults from `$PSScriptRoot`. Checks in `verify`, `telemetry_check`, `bench_suite`, `recovery_sim` and `pbt.rs` now reject cases that previously passed incorrectly.

## [1.18.1] - 2026-12-31

### Fixed
- **17 edge-case and invariant defects across workspace crates** (`7732cbe`). The protocol parser now handles Annex-B boundaries and canonical padding. Media conversion checks NV12 and I420 plane bounds and clamps the blue channel when `U >= 248`. The decoder and NVENC validate dimensions and buffer sizes. Session code handles reorder sequence exhaustion with `NextExpected::Exhausted` and validates input. Transport fixes cover authentication rate limits, mDNS identity and frame validation. Control messages require one JSON object per line. Additional checks cover desktop probes, HTTP and WebSocket frames, CUDA-GL, the OSD and the Viewer viewport.

### Changed
- **Benchmarked hot-path optimizations** (`4042cc6`). AVX2 and word-at-a-time (SWAR) scanning sped up `AnnexBFrame::parse` by 27–38×. Eight-lane hashing sped up `ClipboardImageGuard::fingerprint` by 27–44×. A streaming AVX2 worker pool made `evaluate_bgra_quality` 5× faster. Scratch buffers made `LatencyStats::report` 1.5–4× faster with bit-exact results. WebSocket unmasking (`ws::unmask`) ran 12× faster. AVX2 also sped up NV12 and I420 conversion to BGRA by 4.5–6× while the YUV444P path retained exact `i32` arithmetic.
- **Shared helpers across crates and the app** (`939e733`). Consolidated volatile zeroization, constant-time comparison, hex encoding, media plane copies, BGRA-to-RGBA conversion for PNGs and strict JSON object-line parsing. Sharing statistics, telemetry, verification and clipboard helpers brought the net reduction to 820 lines of production code without changing dependencies.

### Added
- **Property tests with automatic shrinking and no new dependencies** (`0697074`). The test runner in `crates/pbt.rs` uses deterministic SplitMix64 seeds and runs 256 cases by default. It minimizes failures by removing chunks and shrinking integers. The 46 property tests across 11 crates cover previously reported classes of bugs.

## [1.18.0] - 2026-12-29

### Added
- **Auto-hiding Viewer toolbar (Phase D3d)** (`e95d563`). Move the pointer to the top edge to switch displays, toggle fullscreen, restore 1:1 sizing, show the OSD, grab the keyboard or disconnect. Guards prevent accidental activation during remote drags and keyboard grabs. Both the CUDA-GL 4:4:4 zero-copy path and the SDL renderer skip all GPU work for the hidden toolbar. The 4:4:4 path passed the ABBA latency check.
- **Pairing QR codes and Android deep links (Phase D3a)** (`519c8ac`, `4dec8d0`). The desktop Host lets you choose a network interface and display a collapsible QR code. It clears sensitive pairing state when hidden. Android can open or paste a `localdesk://pair` link to fill in the connection form and waits for confirmation. This requires no camera access or additional system permissions. The canonical URI lives in `localdesk-transport::pairing_uri` and the pure Rust QR encoder in `localdesk-control::qr`.
- **LAN discovery and Wake-on-LAN (E2)** (`2e6f691`, `d43b937`). Hosts advertise `_localdesk._udp.local.` over mDNS without credentials unless started with `--no-mdns`. Find them in the desktop app or with `localdesk hosts discover`. Automatic migration to `known_hosts` v2 groups changing DHCP addresses by the certificate's 64-digit hexadecimal fingerprint and still rejects conflicting identities. Bind a MAC address with `localdesk hosts set-mac` and wake a saved computer with `localdesk hosts wake`.
- **Desktop themes, tray and OS integration (Phases D3b and D3c)** (`4dec8d0`, `4f3aca3`). Choose the system, light or dark theme. The adaptive HiDPI tray icon uses 4×4 supersampling and Windows 11 supports a native dark tray menu. Use `install-linux-desktop-entry.sh` for a Linux desktop entry and SVG icon or `install-win11-shortcuts.ps1` for Windows shortcuts. The Windows desktop build embeds six PNG sizes in its ICO and a `PerMonitorV2` manifest. Windows scheduled tasks now support Host restart from the desktop app.
- **Viewer shortcuts and session controls (E4)** (`f2a183b`). The desktop app displays shortcuts from the same registry the Viewer uses. It can focus an existing Viewer to avoid a duplicate launch or request a graceful close. Authenticated local controls use a mode `0600` Unix socket on Linux and a protected named pipe across integrity levels on Windows.

### Changed
- **QUIC and pairing limits (E1)** (`bbe6a8a`). The Host limits concurrent QUIC handshakes to 16 by default and throttles each source. Repeated pairing failures trigger exponential backoff both per source IP and globally. Rotating the pairing code preserves these limits.

### Fixed
- **Adaptive bitrate under encoder backpressure (E3)** (`89ebfac`). The controller now counts frames skipped under encoder backpressure so it no longer mistakes an overloaded encoder for low utilization. A deterministic closed-loop simulation in `crates/abr_sim.rs` checks the controller across multiple seeds.

## [1.17.0] - 2026-12-29

### Added
- **Linux and Windows desktop app (Phase D2)**. Use `localdesk-desktop` to connect to saved computers, confirm a certificate on first use, launch the native Viewer or unlock a remote Linux desktop. The Host panel shows active connections and diagnostics and lets you start or stop the Host, rotate the pairing code, disconnect a Viewer and switch displays.
- **System tray and single-instance activation**. The desktop interface uses `iced 0.14` with CPU-only rendering via `tiny-skia`. With a tray available, closing the last window stops status polling. An event from `tray-icon` or a second launch reopens the window through the running instance. Without a tray, closing the window exits the app.
- **Shared Host controls (Phase D1)**. The desktop app and `localdesk host-ctl` use `localdesk-control` for authenticated local requests. Linux checks peer credentials with `SO_PEERCRED` on a mode `0600` Unix socket. Windows checks the session, owner and protected access list on the open named pipe so a standard desktop app can control an elevated Host in the same session.

### Changed
- **Pairing and sign-in**. `QuicHost` accepts a rotated pairing code on the next handshake without restarting. Both `localdesk viewer` and `localdesk unlock` accept `--token-stdin` to keep the pairing code out of process arguments.
- **Release checks**. Rust AST checks enforce desktop dependency and credential-handling boundaries. ELF and PE checks verify desktop linkage, the Windows GUI subsystem and the eight bundled DLLs. On Linux Wayland and Windows 11, hardware tests covered native desktop startup, tray activation and local Host control, including cross-integrity access and cross-session rejection on Windows.

## [1.16.1] - 2026-12-29

### Fixed
- **End-to-end video recovery contract** (`88f9286`, `7ff3f82`) centralized Host PLI admission in `localdesk-transport` (`pli.rs`) and receiver-driven retries in `localdesk-session` (`receive.rs`). The Host coalesces repair requests within the 250 ms throttle window. On a static desktop or after a lost IDR, receivers retry without a stream number until they accept a newer IDR. Desktop, Web and Android clients keep automatic recovery separate from explicit user refreshes and record recovery telemetry by source.
- **FFI foreground video resume** (`a699bb1`) restored explicit decoder configuration on the first IDR after returning from the background. Subsequent IDRs with unchanged parameters no longer trigger redundant configuration sends.

### Changed
- **Shared bounded mailbox for Web and FFI** (`df12aca`, `ac0344b`) replaced separate video and event queues, overload disconnects and duplicate `KeyframeGate` logic with `Inbox` in `localdesk-session::mailbox`. It reserves space for each complete batch released by the reorder buffer, commits parameter-set updates at handoff and coalesces transient state independently of bounded lifecycle transitions. Input stays responsive during temporary WebSocket stalls. At the write deadline, the gateway closes persistently stalled connections with code `1013`.
- **AST architecture checks, QuickJS browser tests and a 10-stage release gate** (`2bb7147`, `a53de8b`) replaced substring scans and splits at `#[cfg(test)]` with one `syn 2.0.119` AST analyzer in `crates/localdesk-app/tests/architecture.rs` that checks exact declaration kinds across production modules. On non-Windows platforms, `crates/localdesk-web/tests/web_js.rs` uses the `rquickjs` dev-dependency to run the unmodified browser ES modules `app.js`, `decoder.js` and `protocol.js`. The 10 stages of `./scripts/check.sh` now include Android unit tests, lint and live Host JNA end-to-end tests. Missing toolchains and stale test reports fail the Android gate unless explicitly skipped with `--no-android`.

## [1.16.0] - 2026-12-28

### Added
- **ALPN `localdesk-v5` and dynamic encoder profile switching** (`64ef501`): added `ClientCapabilities`, `StreamProfile`, `NegotiatedVideo`, dynamic Host encoder switching across H.264/HEVC and 4:4:4/4:2:0 profiles, and a unified Web keycode-to-HID keymap.
- **UI/media-free `localdesk-session` crate** (`3a784c6`, `3b4ffa7`, `a33eea5`): extracted reusable client session lifecycle and reconnect state machine with `KnownHostStore` (`FileKnownHostStore` and `MemoryKnownHostStore`), fail-closed TOFU pin persistence, background reconnect gating, and immediate foreground resume wakeups.
- **Headless automation CLI `localdesk-ctl`** (`3ffdb14`, `ee4e0e6`): added `localdesk-cli` (`localdesk-ctl`) with `automation/1` JSONL framing, explicit `--control` / `agent --mode control` write guards, status/monitors/input/clipboard/optional screenshot operations, and `--token-stdin`/`--token-fd` overrides.
- **Zero-transcode WebCodecs gateway `localdesk-web`** (`a37540d`, `70dfdfa`, `0f44055`, `fa0c6a6`): added loopback HTTP/WebSocket and LAN HTTPS/WSS gateway with isolated TLS certificate management (`tokio-rustls`/`rcgen`), session-cookie access auth, zero-build WebCodecs SPA with display-size rendering, input/cursor/clipboard, OSD, WSS auto-selection, and LAN unlock UI, with zero `sdl2`/FFmpeg dependencies.
- **Mobile FFI engine `localdesk-ffi` and Android native client** (`3b4ffa7`, `288f617`, `f05c0be`, `fc72411`, `a33eea5`, `8a77417`, `1c3cf1e`): added single-source Annex-B / `avcC` / `hvcC` bitstream parsing in `localdesk-proto`, `ClientCapabilities::mobile()` with Host inline-header validation and fail-closed recovery, UniFFI `0.33.0` `localdesk-ffi` engine with bounded video/event dispatch and 16 KiB Android ELF alignment, and a Jetpack Compose Android client featuring Gradle/UniFFI automation, 16 KiB APK verification (`verify-apk-16kb.sh`), async `MediaCodec` rendering, pointer-ID touch/trackpad gestures with cursor reconciliation, live video OSD, Connect draft persistence, keep-screen-on, and seamless rotation.
- **Layered developer checks** (`46602ee`, `fd0ab2a`, `e13c61f`, `0a13f14`): added `scripts/dev-check.sh` incremental inner loop (`--changed`, `--all`, `--tune-bin`) and locked canonical ephemeral slot plus UDS-isolated `sccache` acceleration in `scripts/check.sh`.

### Changed
- **Host and Viewer architecture hardening** (`213e4ef`, `cd26a88`, `3346b24`): unified Host video recovery epoch, split hot-path video link state from telemetry, unified Viewer session phase state machine, extracted SDL UI controller and `viewport` module, breaking the `cuda_gl` cycle, enforced QUIC idle liveness and `RecoveryPhase` backoff, and added L2 workspace/crate dependency boundary fitness tests.
- **Build and test performance** (`0b2565a`): added the `dev-release` incremental tuning profile, stripped dev-dependency debuginfo, and deduplicated media test frames.

### Fixed
- **Handshake and encoder guards** (`ee4e0e6`): closed protocol-error handshakes explicitly and gated software intra-refresh.
- **Gate script stability** (`0836fbd`, `e13c61f`, `0a13f14`): prevented interactive `rm` hangs on read-only objects, PTY deadlocks, duplicate UDS daemons, and Host runtime socket interference in `scripts/tests/isolated-gates.sh`.

## [1.15.1] - 2026-12-25

### Fixed
- Video recovery & repair generations: recover truncated video while the desktop is idle, coalesce confirmed failures during the PLI throttle window, wake the Wayland capture wait on acceptance, track repair generations across capture, QUIC writes and the Viewer reorder queue, cancel blocked expired delta frames after accepted repair, resume only from independent keyframes, count actual QUIC stream indexes, and reserve real queue slots before encoding.
- ABR bitrate synchronization: rejected bitrate decreases no longer accumulate across idle or suppressed ticks, and native NVENC recovery has a separate cooldown from FFmpeg reconfiguration.
- Pointer coalescing: merge queued free pointer motion in the Viewer control writer and Linux Wayland portal input worker while preserving drag and key/button order.
- Gate script cleanup: prevent `scripts/check.sh` and `scripts/tests/isolated-gates.sh` from hanging interactively on read-only `.git/objects` during TTY cleanup.

### Changed
- Hot-path & buffer reuse: reuse resident Linux NVENC input on repeated submissions of the same pinned surface, reuse pinned Linux BGRA buffers in the FFmpeg fallback, reuse uniquely owned frame wrappers, and remove redundant bitrate and decoder telemetry locks.
- Release-line alignment & diagnostics: bring the `v1.14.4` QUIC `send_fairness(false)`, 2 ms ACK, 8-frame reorder queue, clock-offset recalibration and sparse-window OSD improvements into the `1.15.x` line, with regression tests and an optional `input_pixel_echo` loopback probe using `SDL_VIDEODRIVER=dummy`.

## [1.15.0] - 2026-12-24

### Added
- `localdesk analyze-telemetry` reads telemetry JSONL and reports active-window medians (frames ≥ 5 and fps ≥ 5) for encode, net, decode, present and total latency. It attributes the dominant bottleneck (`network_queue`, `bitrate_abuse`, `decode`, `encode`, `render`, or `mixed`) and supports `--file`, `--role`, `--session-id`, `--json`, baseline `--compare` with median-absolute-deviation and 5% noise floors, and `--fail-on-regression`.

### Fixed
- Native NVENC CQ rate control uses monotonic average and peak bitrate settings with a nominal 150 ms VBV buffer (bounded to at least 300 ms at low rates). The rate-ladder, cold-start, burst and decoded text-quality tests are expanded, and Suite 8 is tightened.
- Viewer reorder-stall recovery retries keyframe requests up to three times at 500 ms intervals, shortens active gap timeouts to two frame intervals (100–250 ms), reduces post-loss recovery time, and has the Host drop stale queued P-frames after an accepted PLI.
- `AbrController` requires nominal bitrate utilization for local RTT-spike and backpressure cuts, preventing bitrate collapse at low VFR utilization.
- Linux Wayland PipeWire capture no longer drops the final damage frame: the pre-copy pacer is removed and the host capture loop paces while always taking the latest captured frame.
- The Wayland portal input worker coalesces queued absolute pointer-motion events while preserving key and action ordering.
- The Viewer clears stale `osd_force_refresh` state so the SDL loop no longer spins when OSD is disabled.

## [1.14.4] - 2026-12-22

### Changed
- QUIC uses `send_fairness(false)` and requests a 2 ms maximum ACK delay with `ACK_FREQUENCY`. The Viewer buffers up to 8 reordered frames within an 11-frame total limit.
- The clock offset estimator keeps 180 samples (3 minutes) and rebases after three consecutive outliers in the same direction following an NTP clock step.

### Fixed
- The OSD labels latency windows of 1-4 frames with the sample count and keeps measured values visible in muted colors. A single frame shows `--` for jitter because no frame interval exists.

## [1.14.3] - 2026-12-22

### Fixed
- Native NVENC keeps `frameRateNum` at the configured frame rate. Removing dynamic updates from `FpsFilter` prevents 2×–4× outbound bitrate spikes and cascading ABR cuts when window dragging starts after idle.
- `AbrController` (`AbrCadence` and `effective_budget_kbps`) and the gate for publishing bitrate cuts share a budget scaled by observed frame rate and clamped to 40%–100%. With the fixed time base, 24/30 fps VFR can recover while sparse 0–12 fps updates no longer trigger false increases.

### Validation
- `--hw-full` replaces `native_dynamic_fps` with `native_vfr_idle_burst_bounded` to check idle-to-motion bitrate spikes on real hardware.

## [1.14.2] - 2026-12-22

### Changed
- Poteto Pyramid L2/L3 gates now close production `.expect()` and `unreachable!` paths, and `--hw-full` runs the unified six GPU hardware checks.
- QUIC Host and Client UDP sockets request 4 MiB receive and send buffers, replacing the Linux 208 KiB and Windows 64 KiB defaults for large IDR bursts.
- Linux PipeWire to native NVENC uses three RAII CUDA pinned-staging slots with zero extra copies, reducing 1080p/1440p upload plus encode P50 by about 9% and P95 by 10–11%; a post-resolution-change `libnvcuvid` crash is fixed.


## [1.14.1] - 2026-12-21

### Fixed
- v1.14.0 was held before production because the scaling shader exceeded the 0.50 ms GPU P95 limit at low clocks. It was never deployed.
- The scalarized 8-tap Lanczos2-Cross shader uses four central `texelFetch` reads for exact 2×2 anti-ringing and four outer `GL_LINEAR` samples per plane. This cuts 4:4:4 sampling from 48 to 24 reads. Standalone RTX 2070 tests at P2, 1215 MHz reduced GPU P95 from 0.614–0.639 ms to 0.348–0.356 ms.
- At 1440p → 1080p, edge energy rose 25.52% on light backgrounds and 25.63% on dark backgrounds versus bilinear. One-pixel stroke contrast rose 13.74% and 13.88%, respectively. The 1:1 error was zero, with 0/0 ringing excursions.

### Validation and known limits
- Release checks cover Linux workspace tests, both Clippy targets, Windows imports and DLLs, Markdown links, isolated script tests and 35 hardware checks at 1080p. The six GPU tests cover dynamic FPS, bitrate changes, CUDA reuse and fallback, software selection, asynchronous presentation and standalone scaling. See the release archive for measured pass counts and clocks.
- GPU timing depends on clock and hardware. Linux 1440p timing remains sensitive to thermal throttling after builds. The bitrate ceiling remains a rate-control target.

## [1.14.0] - 2026-12-21

### Added
- The Viewer can request a temporary Windows Host display mode with `--match-resolution`. This option is off by default. Only peers that negotiate `localdesk-v4` exchange the new messages. Older peers retain v3 or v1 controls.
- CUDA-GL uses Lanczos2 with anti-ringing for scaled video. Set `LOCALDESK_VIEWER_SCALE_FILTER=linear` to select bilinear filtering. Decode profiles now separate `draw_surface_us` and `fence_create_us`.

### Changed
- Native NVENC updates `frameRateNum` as input cadence changes. Three rate-control tiers ease transitions from the ceiling to deeper congestion cuts.
- NVENC resources use RAII. The Viewer, Host, media and both capture backends now separate platform and session responsibilities. Workspace Clippy treats warnings as errors. A link checker covers tracked Markdown, including the history moved to `docs/archive/`.

### Fixed
- Adjusting the frame budget for 30 fps input avoids underusing a 60 fps bitrate allocation. ABR filters isolated low-loss signals to reduce repeated cuts and recoveries.
- Windows retries DXGI acquisition on the same display while a mode change settles. An independent watchdog restores the previous mode on Host failure if the applied mode still matches.

### Validation and known limits
- A Windows force-termination test first observed the original 2560×1440 at 200 Hz after 243 ms. The watchdog exited within 290 ms and the registry mode stayed unchanged.
- The ceiling is a rate-control target. A short window including the first IDR reached 16.71 Mbps. The RTX 2070 recorded a Lanczos2 GPU P95 of 0.487 ms, close to the 0.50 ms limit. Linux 1440p timing can fluctuate under thermal throttling after a rebuild.
- The v1.13.1 entry and all earlier entries are byte-for-byte unchanged.

## [1.13.1] - 2026-12-20

### Fixed
- The Host finishes the QUIC `Reject` stream and waits for acknowledgement or peer closure within the handshake deadline. This reduces the risk of losing a pairing rejection when the connection closes.
- The Viewer isolates decoder output by session generation so a late frame from a previous connection cannot replace a newer frame.
- Windows verifies D3D11 multithread protection before sharing capture surfaces and uses CPU staging if the check fails. Borrowed texture handles carry the device generation, and DXGI releases acquired frames on early returns.
- Linux marks a PipeWire stream inactive before dropping its listener and then the stream. GDM verification now requires a subscribed message stream so immediate responses are captured.

### Changed
- Resource owners enforce FFmpeg and GPU teardown order. Typed NVENC ABI checks and dynamic driver loading guard the native encoder. If CUDA-GL cleanup fails twice, the Viewer logs the failure and retains in-flight storage to prevent premature reuse.
- Verification now rejects missing samples and empty test runs. Hardware checks report CPU temperature, throttling and load when available. Each Windows benchmark uses a separate temporary directory, task and readiness signal.

### Validation and known limits
- The final M4 regression passed 384 Linux tests with 14 ignored, Windows x64 cross-checks and 35/35 hardware checks at 1080p. Windows desktop tests at 2560×1440 delivered 150 native and 90 FFmpeg D3D11 frames with no codec errors.
- The Linux 1440p jitter check can still exceed 10 ms immediately after a heavy build. Thermal readings are diagnostic only. Quality and performance thresholds, the wire protocol and the default telemetry schema are unchanged.

## [1.13.0] - 2026-12-20

### Added
- The Host now prefers a clean-room native NVENC backend on compatible NVIDIA drivers. Windows registers DXGI D3D11 textures directly for zero-copy encoding. Linux reuses a CUDA device and registered input buffers across encoder rebuilds. The Wayland capture path still copies pixels through host memory.
- Set `LOCALDESK_NVENC_BACKEND=ffmpeg` to use the previous backend. The default `auto` path falls back to FFmpeg when native initialization fails. Dynamic driver loading adds no bundled DLLs.

### Changed
- Native NVENC changes bitrate in place with both reset and force-IDR disabled. Explicit keyframe requests and resolution changes still produce IDRs. The Host uses encoder capabilities to skip the two-second bitrate-cut cooldown on the native path and retains it for FFmpeg HEVC NVENC.
- The Host checks send pressure, recent frame size and RTT growth before encoding delta frames. Keyframes bypass this check and the Host retries a deferred final desktop update after congestion clears.

### Fixed
- Improve conversion precision for dark, limited-range BT.601 NV12 pixels.
- Use capped CQ18 with driver-selected VBV settings at the top rate and a short, bitrate-targeted VBV after a cut. Bound intra-frame QP on recovery independently of resolution.

### Validation and known issues
- Pre-release hardware checks passed 35/35 at 1080p and 1440p on both the Linux RTX 2070 and Windows RTX 4070 Ti SUPER. The first Linux 1440p run exceeded the 10 ms jitter limit at 10.64 ms. Two repeats passed. Two Windows 1440p runs each measured a 37.2% reduction, 0.9992 recovery SSIM and zero extra IDRs.
- The reduction measures relative frame size. High-entropy 1440p content still averaged 34,477 bytes per frame on Windows at the 1.5 Mbps setting. The opening IDR grew from about 230 KB to 485 KB. The H.264 recovery step also undershot its initial average on Linux.

## [1.12.0] - 2026-12-20

### Added
- **Asynchronous CUDA-GL presentation**. The Viewer rotates three presentation slots and defers releasing decoded CUDA frames until the asynchronous upload is complete. Non-blocking fence polling avoids the former per-frame stream synchronization on the UI thread.
- **Transit jitter telemetry**. Optional `transit_jitter_ms` summarizes the absolute difference between successive presentation and capture intervals. It uses RFC 3550 interarrival differences with percentiles instead of a smoothed estimator. Duplicate capture timestamps are skipped and clock regressions reset the reference. The OSD jitter display prefers this measure while retaining the existing 15/30 ms warning thresholds. Existing telemetry fields remain available.

### Fixed
- **Concurrent NVIDIA decoder tests**. Serialize tests that share `libnvcuvid` state to avoid intermittent concurrent test crashes.

### Validation and known issues
- On Windows with an RTX 4070 Ti SUPER, P8 samples of `texture_update + draw_present` fell from 5.41/7.87 ms P50/P95 to 0.165/0.246 ms. The 1080p 4:4:4 run requested 20 fps at 600 kbps and delivered about 10 fps. P8 graphics clocks ranged from 210 to 405 MHz. Performance at 20 fps with 1185/405 MHz clocks and PCIe Gen1 remains unverified. These timings measure UI thread blocking, excluding display scanout.
- The three-slot CUDA-GL path still requires broader field validation across GPU vendors, hybrid-GPU laptops, long-duration color stability and resize/fallback conditions.

## [1.11.1] - 2026-12-19

### Fixed
- **Bitrate recovery on quiet desktops**. The Host uses QUIC transmit bytes and the elapsed sampling interval to compute `AbrSample.measured_kbps`. New increases require at least 55% utilization of both the controller target and the applied encoder limit (`applied_kbps`). A pending increase can be applied once the current encoder limit reaches 55% utilization and the other recovery checks pass. An ineligible active interval resets `clean_ticks`. Completely idle intervals pause the count.
- **HEVC NVENC keyframe bursts**. After the first eligible drop, the Host spaces consecutive bitrate reductions for `hevc_nvenc` at least two seconds apart. During continued congestion it rechecks the encoder limit even when the controller has reached its floor. This reduces extra IDRs at the cost of potentially delaying a second reduction.

### Validation and known issues
- Linux workspace tests passed 303 checks with 10 ignored. Release testing uses one test thread to avoid an intermittent concurrent test crash in `libnvcuvid.so.1`. Six HEVC NVENC trials on an RTX 2070 showed an IDR after each rate change and no extra IDRs in the constant-rate control. The 1080p hardware check (`verify --require-hw`) passed 35/35.
- Reverse-path delays of 60–96 ms on campus Wi-Fi still need a wired comparison. Two-hour color stability, fallback on non-NVIDIA and multi-GPU systems, and the concurrent test crash remain open.

## [1.11.0] - 2026-12-19

### Added
- **Local frame diagnostics (`1429bff`)**. Set `LOCALDESK_DECODE_PROFILE` to a JSONL file to record decode stages in Viewer and verify. Viewer also records presentation timings and frames replaced before presentation. Profiling is off by default. The wire format and standard telemetry schema are unchanged.
- **Windows CUDA-GL presentation (`89db419`)**. The desktop Viewer now defaults to `auto` on Windows and Linux. Windows loads `nvcuda.dll` from the system directory and checks the OpenGL device with `cuGLGetDevices_v2`. Zero-copy accepts 8-bit YUV444P and NV12 CUDA surfaces. The Viewer falls back to SDL if initialization or interop fails. Set `LOCALDESK_VIEWER_RENDER=sdl` to skip CUDA-GL.

### Validation and known issues
- On an RTX 4070 Ti SUPER, the T7-b 1080p HEVC 4:4:4 test at 20 fps measured lower receive-to-present P50/P95/P99 with CUDA-GL in each of P2, P3, P5 and P8. At P8 with video/memory clocks of 1185/405 MHz and PCIe Gen1, P95 fell from 31.97 to 21.94 ms and P99 from 60.91 to 26.30 ms (42 SDL and 111 CUDA-GL frames). The runs spent different amounts of time in each state. Across all states, P95 rose from 12.67 to 14.24 ms at 20 fps and from 3.52 to 4.44 ms at 60 fps.
- After the startup fix, T7-c recorded zero downloads on all 1,559 decoded frames, including frame zero in both runs. Presentation continued through a window resize from 1280×720 to 1920×1080 and back. These pre-release runs used synthetic video.
- Intermittent 1440p stalls, the wired-network comparison, two-hour color stability and field checks of fallback on non-NVIDIA and multi-GPU systems remain open.

## [1.10.2] - 2026-12-19

### Fixed
- **Telemetry checks** inspect the encoder, decoder and required latency samples in each selected active window. A later hardware window can no longer hide software fallback. Missing percentiles stay distinct from measured zeroes. Older records use their own jitter measurements when mixed with newer records.
- **Wayland input** tracks pressed keys and buttons only after the input queue accepts the event. Failed releases remain pending for cleanup in the same Portal session. A rebuilt session ignores releases for inputs it never pressed.
- **Log rotation** closes the current file without creating a placeholder. If the active log cannot reopen, the next write retries its original path. Records that failed to write are not replayed.
- **Control messages** preserve the protocol error type for oversized and invalid messages. The Host can distinguish these failures from transport errors even when the error text changes.

The wire protocol and performance thresholds are unchanged. Intermittent stalls and the two-hour color stability check remain open.

## [1.10.1] - 2026-12-19

### Fixed
- **Color probes (`5f12546`)** reject stale or ambiguously timed frames and report pixel sampling failures separately. When a newer capture is available, remote checks and strict comparisons flag unexpected color changes. A `no_followup` result leaves color stability unverified.
- **Frame handling (`c05c787`)** keeps compatible BGRA capture buffers alive until NVENC releases them. CPU decoding and Windows staging readback reuse initialized buffers. The synthetic source renders the same pixels directly into the output buffer. Cached keyframes retain the original capture timestamp and get a new outgoing sequence number.
- **Linux resolution changes (`cdfc8cc`)** can reuse the CUDA device held by the current NVENC encoder. Separate encoders retain separate devices. If the device cannot be used, FFmpeg can retry device selection. A failed rebuild leaves the previous encoder usable.
- **Encoder startup (`cdfc8cc`)** now releases only the options returned by FFmpeg. This prevents a double free after an open failure and lets `--encoder auto` continue to the next available backend.

### Validation and known issues
The two-hour color stability check and intermittent 1440p stalls remain open. The measurements below used development builds that still reported 1.10.0.

- **Build checks (`cdfc8cc`)**. Linux release-mode workspace tests passed 276 with 9 ignored by default. The NVENC device reuse test also passed when run explicitly. Hiding the GPU from the test process confirmed software fallback across resolution changes. The Windows x64 application and media tests cross-compiled and linked. This check did not run either executable on Windows.
- **Frame pacing (2026-12-19)**. In three Linux Host to Windows Viewer trials, 36 of 417 consecutive video stream intervals exceeded 50 ms during Linux Wi-Fi scans. Outside the scans, 4 of 1,799 intervals in the same trials exceeded 50 ms. A separate numbered UDP stream also stalled. Only one simultaneous comparison completed, and some stalls occurred without a scan. See the [measurements and limits](docs/archive/FRAME_PACING_1_10.md).
- **Linux NVENC (2026-12-18)**. In three paired 1440p loopback trials, reusing the device reduced the median of the worst monitor switch times from 531.3 to 250.1 ms. A separate run including the encoder startup fix passed 34/35 checks. Resize recovery took 329.13 ms and monitor switching took 342.6 ms. The 4:4:4 jitter P95 of 10.061 ms missed the limit of less than 10 ms.

## [1.10.0] - 2026-12-18

Linux and Windows first ran this version on December 18. The local tag `v1.10.0` was added on December 19 at `abe2f14` to identify the deployed source and package versions. The original builds used `eef81d1` with local version changes.

### Added
- **Unified benchmarks (`2f1e79b`)**: `localdesk bench local` and `bench remote` aggregate multiple rounds into JSON reports with build details, process CPU and memory usage, and available GPU metrics. `bench compare` checks two reports from the same suite and can fail on regressions. The single-session `bench-remote` command remains available. See the [benchmark examples](docs/benchmarks-and-telemetry.md#unified-benchmarks).

### Changed
- **Developer checks and maintenance (`4671bda`)**: Split Viewer input, video reordering and benchmark code into separate modules, consolidated shared native bindings, and added workspace lints and [scripts/check.sh](scripts/check.sh) for tests, builds and hardware verification.
- **Pointer protocol (`eef81d1`)**. Current peers negotiate `localdesk-v3`. Button and wheel actions carry their optional target on the reliable stream. Motion datagrams carry ordering information so a late move cannot retarget a click or start a drag. Peers that share only `localdesk-v1` use reliable input. A v2-only peer cannot connect. See [pointer compatibility](docs/protocol-and-input.md#pointer-input-and-compatibility).
- **Benchmark reports (`eef81d1`)**. Each enabled cursor or color probe needs a valid sample in every remote round. Setting its probe count to zero skips that phase. `bench compare` rechecks both reports and distinguishes missing data from a performance regression. With `--fail-on-regression`, an incomplete comparison or a failed candidate check also produces a nonzero exit status.
- **Timers (`eef81d1`)**. The Host and Viewer schedule timers for pointer retransmission and video stall detection only when a deadline is set.

### Fixed
- **Viewer recovery (`3de76ca`)**: Incomplete video streams no longer block a newer keyframe indefinitely. The Viewer bounds pending reads and reordering, preserves frame dependencies and avoids duplicate recovery requests.
- **Bitrate recovery (`3de76ca`)**: The Host rechecks deferred bitrate increases after cooldown when network conditions permit, without replaying stale decreases.
- **Idle desktop updates (`3de76ca`)**: If a full send queue causes the Host to skip the last desktop change before capture goes idle, it retries the latest cached frame once when the same session has room.
- **Clicks and drags (`571b169`, `eef81d1`)**. The Viewer preserves the final pending drag position before button release, including releases outside the viewport. Windows maps absolute input to the intended monitor pixel and keeps separate movement messages during a drag. SDL and OpenGL now agree on cursor position and hotspot rounding.
- **Rejected Windows input (`eef81d1`)**. A zero return from `SendInput` counts as failure even when the system error code is zero. Failed positioning blocks new mouse presses and scrolling until positioning succeeds. The Host records only successful input, retries outstanding releases during cleanup and limits injection warnings to one per two seconds.
- **Image clipboard (`eef81d1`)**. Both peers stop receiving quietly on normal closure or takeover. A connection failure ends the receive loop with a warning. A malformed, reset or timed-out transfer leaves the receiver ready for the next image.
- **Verification and JSON output (`eef81d1`)**. The idle check now counts frames from the capture freeze. The input check compares the full sequence after Host shutdown. Benchmark commands with `--json` keep console logs on stderr, and the multi-round runner parses each child process's entire JSON output.
- **Cross-platform tests (`ad2a36d`, `ec3e463`)**. The Linux CPU model parser only builds on Linux. Protocol tests pin input event and mouse button wire IDs.

### Validation and known issues
- **Input and display checks (2026-12-17)**. An isolated Windows test window received all 52 replayed actions at their target pixels and all 17 final drag moves before an immediate release at a different position. Separate Windows tests simulated injection failures across 65,536 key and button combinations. Linux offscreen tests checked 1,296 cursor placements across SDL and OpenGL. The Windows desktop tests preceded the injection-failure changes.
- **Compatibility and limits (2026-12-17)**. Of 38 QUIC loopback sessions, 20 negotiated v3 and 18 used v1. Two additional v2-only handshakes failed as expected. All 800 pending drag endpoints arrived, and all 204 simulated datagram send failures fell back to the reliable stream. In the final burst run, newer moves replaced 25 earlier samples. Applications that need every intermediate drawing sample can still miss points. The final fixes have yet to be retested end to end on two physical desktops.
- **Build checks (`eef81d1`)**. The committed source passed 264 Linux workspace tests with 8 ignored by default. All 8 also passed in a separate release-mode run of the development build. The Windows capture library passed 21 native tests.
- **Local hardware verification (2026-12-17)**. Initial single runs passed 35/35 checks at both 1080p and 1440p. On retest, 1080p passed 35/35. At 1440p, `verify --require-hw` and all three `bench local` rounds passed 33/35. In 4:4:4 mode, the three rounds delivered 52.0–54.8 fps against a minimum of 55 fps. Median total latency was 25.95–27.08 ms, above the 25 ms threshold. The cause remains unknown.
- **Windows Host to Linux Viewer (`cf2ce5d`)**: After a controlled read stall, the correct final color arrived in 5/5 candidate runs versus 0/5 baseline runs. This does not establish a general latency improvement. The two-hour stability test stopped at 29 min 19 s after an unexpected color change. The cause and intermittent frame gaps over 100 ms remain under investigation. See the [test results](docs/archive/LOCALDESK_NATIVE_RESULT.md), [experiment log](docs/archive/LOCALDESK_AB_LOG.md) and [decision to defer a separate engine](docs/archive/LOCALDESK_ENGINE_DECISION.md).

## [1.9.0] - 2026-12-15

### Added
- **P2 QUIC unreliable datagrams (`ALPN localdesk-v2`) for low-latency pointer & cursor updates (`8c1d18d`, `e540618`)**:
  - Added compact fixed-layout `DatagramMsg` (`MouseMoveAbs`, `CursorPos`, `DATAGRAM_MAGIC = "LD"`, `DATAGRAM_MAX_WIRE_LEN = 16`) and RFC 1982 signed-delta `DatagramSeqGuard` (`localdesk-proto`), plus `ALPN localdesk-v2` negotiation (`64 KiB` datagram send/receive buffers with automatic `localdesk-v1` control-stream fallback) in `localdesk-transport`.
  - Routed high-frequency pointer moves and cursor positions over QUIC datagrams with an 18 ms settle retransmit echo (`host.rs`, `viewer.rs`), reinforced Suite 4 (`datagrams_enabled && dgram_cursor_pos > 0`, `verify.rs`), and added `DatagramMouseCmd::CancelSettle` cancellation before reliable click/drag/wheel/release events (`e540618`) so lost datagram retransmits cannot warp the Host cursor backwards (`viewer.rs`).
- **P0 observability split & P1/P1.1 low-latency streaming pipeline (`8bebe11`)**:
  - **P0 Telemetry Split (`localdesk-core`, `observability.rs`, `viewer.rs`, `host.rs`, `telemetry_check.rs`)**: Split `decode_us` into `decode_queue_us` + `decode_exec_us` (`from_timestamps_with_decode_start`), added `ACTIVE_FRAME_GAP_THRESHOLD_US` (`100 ms`) pause-filtered `active_jitter_ms` (`telemetry_check` prefers `active_jitter` over idle-polluted raw jitter), and exported `osd.rs` timing breakdowns.
  - **P1/P1.1 NVENC `intra-refresh`, Event-Driven Viewer & ABR Reconfig Gate (`localdesk-media`, `localdesk-transport`, `host.rs`, `viewer.rs`)**: Enabled NVENC `intra-refresh` + `no-scenecut` (with fresh-context fallback on unsupported GPUs) and tightened VBV `rc_buffer_size` (`200 ms` normal / `125 ms` throttled); replaced `50 ms` Condvar/polling wakeups with event-driven `ViewerLatest` (`ViewerWakeEvent` / bounded `viewer_event_wait_ms`), bounded concurrent QUIC stream receive (`MAX_CONCURRENT_VIDEO_RECV = 8`, `write_all_chunks`), `VideoReorderBuffer` (`MAX_REORDER_QUEUE`, stall PLI, IDR superseding `STOP_SENDING`), and Host `should_apply_abr_reconfig` anti-oscillation gating.

### Baseline Verification (v1.9.0 `--locked`)
- **Unit & Integration Tests**: `cargo test --locked --offline --workspace` passed **198 passed, 0 failed, 7 ignored** (0 compiler warnings); `./target/release/localdesk --version` -> `localdesk 1.9.0`; Linux `cargo build --release --locked --offline` and `./scripts/build-win64.sh` (`--locked --offline`) built with 0 warnings; `dist/SHA256SUMS.txt` (`sha256sum -c`: OK): `target/release/localdesk` `4d47875eee181391895d0b9557dd45c0b03f79d0ff41a32c1e6cac807944b83d`, `dist/localdesk-win64/localdesk.exe` `6756629f26239ce85e72c570ac845482e34df043bdef480a60d0d0651cd1eca5`.
- **`localdesk verify --require-hw` (`35/35 PASSED`)**:
  - Linux (`RTX 2070`) `1080p`: `4:2:0 [h264_nvenc → h264-cuda]` `59.7 fps`, `dec=3.36/3.92 ms`, `enc=4.75/6.15 ms`, `total=8.26/10.15 ms`, `jitter=2.54 ms`; `4:4:4 [hevc_nvenc → hevc-cuda]` `59.7 fps`, `dec=4.79/5.38 ms`, `enc=5.89/6.67 ms`, `total=10.91/11.91 ms`, `jitter=2.71 ms`, `SSIM=0.9999`, `PSNR=46.68 dB`, `Stroke=100.0%`, Suite 7 `max=319.38 ms`, Suite 8 `55445→20268 B (-63.4%), rec_ssim=0.9998`, Suite 9 `max=359.4 ms`, Suite 10 `ttff=38.8 ms, paused_frames=0, px=true/true, echo=0, rtt=0.17 ms`.

## [1.8.0] - 2026-12-15

### Added
- **Low-overhead real-time OSD diagnostics overlay (`0945495`)**: Added `--osd` CLI startup flag (`main.rs`) and `Ctrl+Shift+I` / `I` live toggle (`viewer.rs`) backed by `osd.rs`, `osd_font.rs`, `cuda_gl.rs` GL texture overlay compositing, and `OsdSampler` 2-second sliding-window telemetry snapshots (`osd.rs`, `viewer.rs`, `LatencyStats::pop_front` in `localdesk-core`).
- **Windows UIPI / Secure Desktop detection, Viewer OSD alert & `-RunLevel Highest` elevation (`70656d0`, `7106af5`)**:
  - **Protocol & Core**: Appended `ControlMsg::InputBlockStatus { blocked, reason }` (`16`) with discriminant stability and roundtrip tests (`localdesk-proto`), plus `InputBlockStatus` and `InputInjector::poll_input_block_status` (`localdesk-core`).
  - **Windows Host Detection & Diagnostics (`localdesk-capture-windows`, `main.rs`)**: Added `WindowsIntegrityLevel`, `probe_input_desktop`, foreground/under-cursor process token IL inspection, pure classifier `evaluate_windows_input_block`, startup IL warning + 2 s-throttled `SendInput == 0` fallback in `WindowsInputInjector`, and a Windows `localdesk doctor` branch (`inspect_windows_host_readiness`).
  - **Edge-Triggered Control-Plane Alert & Viewer Banner (`host.rs`, `osd.rs`, `viewer.rs`)**: Polls `InputBlockStatus` every 200 ms in `host.rs` and emits transitions only on change; Viewer surfaces `warn!` logs, `[INPUT BLOCKED]` window title prefix, `[UIPI BLOCK]` OSD row/badge, and a standalone 3-line ASCII alert banner (`format_input_block_banner_rows`) even when regular OSD is off, auto-clearing on recovery/reconnect.
  - **Elevated Interactive Logon Task (`scripts/install-win11-logon-task.ps1`) & Console VT/QuickEdit (`observability.rs`)**: Defaulted `-RunLevel` to `Highest` (with `-RunLevel Limited` opt-out and admin-shell preflight check) so Session 1 Hosts run at `High` IL alongside elevated apps without UAC/Session 0 service complexity; enabled `ENABLE_VIRTUAL_TERMINAL_PROCESSING` (with plain-text fallback) and cleared `ENABLE_QUICK_EDIT_MODE` (`observability.rs`) so elevated `conhost.exe` windows render clean colors and never freeze `stdout` on mouse click.

### Fixed
- **QUIC congestion control default & Viewer receive/decode decoupling (`16071c6`)**: Restored CUBIC as the default QUIC congestion controller with a `64 KiB` `CUBIC_INITIAL_WINDOW_BYTES` (`LOCALDESK_QUIC_CC=bbr` opt-in) to avoid `quinn-proto` BBR `ProbeRtt` 200 ms Wi-Fi latency spikes (`localdesk-transport`), and split async QUIC video reception (`video_recv_task`) from synchronous `spawn_blocking` decoding (`decode_task`) over a bounded `mpsc::channel(4)` in `viewer.rs`.
- **OSD `Media` row `Drop` truncation & window/cumulative clarity (`f251d68`)**: Added `format_drop_summary` (`+{recent}/{total} (gap {gap})`, compacting to `+{recent}/{total} (g{gap})` with `truncate_ascii(..., 16)` fallback) and rebalanced `Drop` (`<17`) / `PLI` (`<5`) column widths inside `OSD_FIXED_COLS=48` (`crates/localdesk-app/src/osd.rs`).
- **Native X11/XWayland Linux Viewer clipboard, image/text priority & Windows `CF_DIBV5` (`6f4972d`, `3f1624c`)**:
  - Added zero-dependency `dlopen(libX11/libXfixes)` X11/XWayland `CLIPBOARD` backend in `crates/localdesk-app/src/linux_clipboard.rs` (supporting `TARGETS`, `TIMESTAMP`, `INCR` chunked transfers, and `wl-clipboard` fallback), replacing `wl-paste`/`wl-copy`-only image handling in `viewer.rs`.
  - Added `decode_image_to_png` (`BMP`/`JPEG`/`WebP` → PNG via FFmpeg in `localdesk-media`), `should_prefer_clipboard_image_over_text` (`localdesk-proto`) across Windows, Linux Wayland Host, and Linux Viewer, Windows `OpenClipboard` `last_seq` retry fix + `CF_DIBV5` (`17`) fallback (`localdesk-capture-windows`), and `warn!`/`info!` clipboard telemetry logging (`host.rs`, `viewer.rs`, `localdesk-capture-linux`).
  - Hardened `linux_clipboard.rs` (`X11Fns::load` `lib_xfixes` cleanup on error, ICCCM `XA_INTEGER` for `TIMESTAMP` replies, startup `last_seen_ts` seeding to prevent re-emitting preexisting selection on first focus, and `XSelectInput(..., 0)` cleanup on foreign `INCR` requestor windows).
- **Wayland PipeWire invalid/cursor-only buffer filtering & immediate cursor wakeup (`faee2ca`, `localdesk-capture-linux/src/lib.rs`)**:
  - Negotiated `SPA_META_Header` (`build_meta_header_param_pod`), added `inspect_pipewire_video_buffer` / `classify_pipewire_video_buffer` / `select_latest_valid_video_buffer` to reject missing-data, corrupted (`SPA_META_HEADER_FLAG_CORRUPTED`, `SPA_CHUNK_FLAG_CORRUPTED`), empty (`SPA_CHUNK_FLAG_EMPTY`), `chunk_size == 0`, and zero-damage cursor-only DMA-BUF buffers without overwriting valid frames in a batch or advancing `PipeWireFramePacer`, and removed the unsafe DMA-BUF `chunk_size == 0` fallback to `maxsize`.
  - Added `WaylandRuntime.cursor_pending` (`Arc<AtomicBool>`) and mutex-synchronized `wake_for_cursor_update` so cursor-only metadata updates never suffer a 50 ms `Condvar` timeout stall in `next_frame()`.

### Baseline Verification (v1.8.0 `--locked`)
- **Unit & Integration Tests**: `cargo test --locked --offline --workspace` passed **187 passed, 0 failed, 7 ignored** (0 compiler warnings); `./target/release/localdesk --version` -> `localdesk 1.8.0`; Linux `cargo build --release --locked --offline` and `./scripts/build-win64.sh` (`--locked --offline`) built with 0 warnings; `dist/SHA256SUMS.txt` (`sha256sum -c`: OK): `target/release/localdesk` `73a5b6315595dc4623761a10aa85546a0bb4f04a296a45361bec1d92e91cfab6`, `dist/localdesk-win64/localdesk.exe` `213775e710e3e22c6887bda783815a820316bb76f307f8ba681312b398252cf9`.
- **`localdesk verify --require-hw` (`35/35 PASSED`)**:
  - Linux (`RTX 2070`) `1080p`: `4:2:0 [h264_nvenc → h264-cuda]` `59.6 fps`, `dec=3.31/3.68 ms`, `enc=4.47/5.34 ms`, `total=7.95/9.20 ms`, `jitter=2.52 ms`; `4:4:4 [hevc_nvenc → hevc-cuda]` `59.7 fps`, `dec=4.64/5.35 ms`, `enc=5.45/6.43 ms`, `total=10.28/11.87 ms`, `jitter=3.06 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=289.24 ms`, Suite 8 `56464→20211 B (-64.2%), rec_ssim=0.9998`, Suite 9 `max=310.7 ms`, Suite 10 `ttff=37.1 ms, paused_frames=0, px=true/true, echo=0, rtt=0.24 ms`.
- **Live `Win11 (g16)` ↔ Linux Viewer (UIPI / `High IL`)**: `RunLevel: Limited` (`Medium (0x2000)`) surfaced the `INPUT BLOCKED (WINDOWS UIPI)` / `UIPI: v2rayN.exe (High IL) > Host (Medium IL)` Viewer OSD banner and Host `WARN` log when focusing elevated `v2rayN`; upgrading `LocalDeskHost` via `install-win11-logon-task.ps1` to `RunLevel: Highest` (`High (0x3000)`, Session 1) restored full mouse move/click/wheel and keyboard input over `v2rayN` with no `[INPUT BLOCKED]` alert.

## [1.7.0] - 2026-12-14

### Added
- **Idle & minimized capture suspension (`8237ef9`)**: Added `ControlMsg::SetStreaming { paused: bool }` (`15`) (`localdesk-proto`), `ScreenCapturer::set_capture_active` (`localdesk-core`), PipeWire `PwCommand::SetActive` / `StreamRc::set_active` (`localdesk-capture-linux`), Host `stream_paused` suspension keeping `last_raw` cached IDR ready (`host.rs`), and Viewer `Minimized`/`Hidden` pause + `Restored`/`Shown`/`FocusGained` resume (`viewer.rs`), dropping idle `msi` Host CPU from `7.80%` to `0.41%–0.60%` (`pw-top` `I`).
- **Borderless fullscreen & saved `known_hosts` aliases (`8237ef9`)**: Added `KnownHosts` alias storage (`alias`, `find_by_alias`, `set_alias`, backwards-compatible 3/4-field entries in `localdesk-transport`), `localdesk hosts [list|alias|unalias]`, positional `<TARGET>` and `--alias` on `viewer`/`unlock`/`bench-remote`, and `--fullscreen` (`FullscreenType::Desktop`, `Ctrl+Shift+F` / `F`, `[FS]` badge) (`main.rs`, `viewer.rs`).
- **Out-of-band bidirectional PNG / `CF_DIB` image clipboard & Suite 10 (`8237ef9`)**: Added `BulkMessage::ClipboardImagePng` over dedicated low-priority bidirectional QUIC streams (`BulkSender`/`BulkReceiver`, `max_concurrent_bidi_streams(4)`), `ClipboardImageGuard` echo suppression, `rsmpeg` `AV_CODEC_ID_PNG` + `SwsContext` BGRA↔PNG (`localdesk-media`), Windows `"PNG"` + `CF_DIB` (`bgra_to_cf_dib`/`cf_dib_to_bgra`) (`localdesk-capture-windows`, `host.rs`, `viewer.rs`), Wayland Portal `image/png` (`localdesk-capture-linux`) and Linux Viewer `wl-paste`/`wl-copy` image support (`viewer.rs`), plus Suite 10 (`10. Idle & ImgClip`, expanding `verify` to `35` checks).
- **GPU zero-copy pipelines & `localdesk bench-remote` (`8237ef9`)**: Added Windows D3D11 zero-copy capture→NVENC encoding (`D3D11CapturedSurface`, `encode_d3d11_gpu`), `timeBeginPeriod`, and `AboveNormal` (`Priority = 3`) in `scripts/install-win11-logon-task.ps1`; Linux Viewer CUDA↔OpenGL zero-copy decode/render (`cuda_gl.rs`, `DecodedCudaFrame`) and Optimus PRIME selection (`main.rs`); BBR/CUBIC QUIC congestion selector (`localdesk-transport`); and `localdesk bench-remote` (Cursor-RTT, Motion-to-Photon, 60Hz smoothness) with `scripts/bench-remote-g16.sh` / `scripts/win-bench-stimulus.ps1`.

### Fixed
- **Wayland Portal clipboard consent & capability check (`8237ef9`)**: Extracted `request_clipboard_for_session()` so `authorize_wayland_monitors()` requests `org.freedesktop.portal.Clipboard` before consent, gated `spawn_clipboard_worker` on `response.is_clipboard_enabled()` (warning to re-run `localdesk authorize-monitors` when disabled), and upgraded `set_selection` failure logs to `warn!`.
- **`evaluate_bgra_quality` bottom-row coverage (`8237ef9`)**: Rounded `stripe_rows` up via `h.div_ceil(threads).div_ceil(8) * 8` (`localdesk-core/src/quality.rs`) so bottom rows are never dropped across non-multiple heights.

### Baseline Verification (v1.7.0 `--locked`)
- **Unit & Integration Tests**: Linux `cargo test --offline --workspace` (`8237ef9` / `1.7.0`) passed `163/163` (`6` ignored benchmarks/profilers, 0 warnings); `./target/release/localdesk --version` -> `localdesk 1.7.0`; `./target/release/localdesk doctor`: `0 blocking failure(s), 0 warning(s)` (7/7 PASS); Linux `--release` & `./scripts/build-win64.sh` (`--locked --offline`) built with 0 warnings; `sha256sum -c dist/SHA256SUMS.txt`: `OK` (`target/release/localdesk`: `2b594bb97898460f000143b1ef107b65fd5b747c9efc6d076635bc00a2e81a95`, `dist/localdesk-win64/localdesk.exe`: `34a308eaba23b0d00eaf8482c470c31786cd07d7074eabf0b936fc01b9fbab2e`).
- **Cutover & Cross-Machine Acceptance (`msi` ↔ `Win11`)**:
  - `msi` (`localdesk-host.service`, `MainPID=682504`, `active` & `enabled`): `stream_count=2`, `DataType::DmaBuf`, `hevc_nvenc`, `Wayland portal clipboard sync active`, `active=false`, `pw-top` `I`, `0` errors; cross-machine `Win11 <-> msi` acceptance passed `viewer msi --headless-frames 90` (`enc=6.00ms, net=6.33ms, dec=2.00ms, total=14.73ms`), borderless `--fullscreen` (`2560x1440`, `[FS]`), minimize/restore suspension (`frames=0` / `0` portal rebuilds), bidirectional PNG/`CF_DIB` image clipboard (`256x256` Win11→`msi` & `160x120` `msi`→Win11 pixel-exact, `0` echo), and `check-telemetry --role host --last-intervals 12` (`9/9 PASS`, `25.0s / 1222f`, `enc P95 max=5.99ms`, `jitter P95 max=4.09ms`, `0.00% (0/25957)` loss).
  - `Win11` (`localdesk-v1.7.0.exe` `34a308ea...ab2e` staged side-by-side preserving active `PID 38048` `localdesk.exe host` and `localdesk.v1.6.0.bak.exe` `13e525a2...10e2`).
- **`localdesk verify --require-hw` (`35/35 PASSED`)**:
  - Linux (`RTX 2070`) `1080p`: `4:2:0 [h264_nvenc → h264-cuda]` `59.6 fps`, `dec=2.82/3.40 ms`, `enc=4.09/4.71 ms`, `total=7.03/8.17 ms`, `jitter=1.56 ms`; `4:4:4 [hevc_nvenc → hevc-cuda]` `59.6 fps`, `dec=4.39/5.60 ms`, `enc=5.42/6.91 ms`, `total=9.98/12.67 ms`, `jitter=2.77 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=302.63 ms`, Suite 8 `56464→20211 B (-64.2%), rec_ssim=0.9998`, Suite 9 `max=278.9 ms`, Suite 10 `ttff=38.7 ms, paused_frames=0, px=true/true, echo=0, rtt=0.28 ms`.
  - Win11 (`RTX 4070 Ti SUPER`, `localdesk-v1.7.0.exe`) `1080p`: `4:2:0` `59.0 fps`, `dec=1.76/2.27 ms`, `enc=2.53/3.19 ms`, `total=4.43/5.36 ms`, `jitter=2.32 ms`; `4:4:4` `58.9 fps`, `dec=2.09/2.30 ms`, `enc=3.14/3.49 ms`, `total=5.37/6.35 ms`, `jitter=2.49 ms`, `SSIM=0.9999`, `PSNR=47.13 dB`, `Stroke=100.0%`, Suite 7 `max=150.99 ms`, Suite 8 `56584→20213 B (-64.3%), rec_ssim=0.9998`, Suite 9 `max=160.2 ms`, Suite 10 `ttff=30.7 ms, paused_frames=0, rtt=0.20 ms`.
  - Win11 (`RTX 4070 Ti SUPER`, `localdesk-v1.7.0.exe`) `1440p`: `4:2:0` `58.9 fps`, `dec=2.90/3.40 ms`, `enc=4.45/4.98 ms`, `total=7.52/8.25 ms`, `jitter=1.91 ms`; `4:4:4` `58.9 fps`, `dec=3.55/3.94 ms`, `enc=5.50/6.17 ms`, `total=9.21/10.08 ms`, `jitter=1.98 ms`, `SSIM=0.9999`, `PSNR=45.87 dB`, `Stroke=100.0%`, Suite 7 `max=173.04 ms`, Suite 8 `54476→32445 B (-40.4%), rec_ssim=0.9998`, Suite 9 `max=185.9 ms`, Suite 10 `ttff=24.6 ms, paused_frames=0, rtt=0.21 ms`.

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
