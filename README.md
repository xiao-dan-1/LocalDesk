# LocalDesk

Low-latency LAN remote desktop for **Linux (Wayland)** and **Windows 10/11**, written in Rust over QUIC + H.264 / HEVC.

## Core Capabilities (v1.9.0)

- **Cross-platform Capture & Input**:
  - **Linux Host**: `xdg-desktop-portal` (`RemoteDesktop + ScreenCast + Clipboard`) + PipeWire capture with persistent `restore_token` reuse, PipeWire linear DMA-BUF (`modifier=0`) with cached `mmap` + `DMA_BUF_IOCTL_SYNC` + AVX2 write-combining copy and pre-copy `PipeWireFramePacer` (default integer-divisor `max_framerate = target_fps`, e.g. `48 Hz` on `144 Hz` displays and `60 Hz` on `60/120 Hz`, overridable via `LOCALDESK_PW_MAX_FPS`), `SPA_META_Header` invalid/corrupted/cursor-only DMA-BUF filtering with immediate `cursor_pending` wakeup, `localdesk monitors` (Mutter `DisplayConfig`) + `localdesk authorize-monitors` (interactive multi-monitor + clipboard portal consent with atomic `0600` token preservation) + `--monitor reselect`, multi-stream single-active-node `StreamRc` hot-switch (`PwCommand::SwitchNode` with monotonic `frame_seq` and live `active_node_id` pointer routing), idle/minimized PipeWire suspension (`StreamRc::set_active`), recycled frame buffer pool, `CursorMode::Metadata` + `Meta::Cursor` / `Meta::VideoDamage` out-of-band cursor separation (with automatic `Embedded` fallback and zero-damage pure-cursor frame suppression), Wayland unattended/lock-screen/sleep resilience (`--unattended` 12s consent guard + `CaptureAvailabilityState`, `org.gnome.SessionManager.Inhibit`, `systemd-logind PrepareForSleep` watcher, `localdesk doctor` readiness audit, `localdesk-autolock.service`, Unix `SIGTERM` clean release), and out-of-band GNOME/GDM remote unlock (`localdesk unlock`).
  - **Windows Host**: DXGI Desktop Duplication with D3D11 zero-copy capture→NVENC GPU surface encoding (`D3D11CapturedSurface`), explicit multi-monitor enumeration & runtime hot-switching (`localdesk monitors`, `host --monitor <index|name|primary>`, live `ScreenCapturer::switch_monitor` with automatic rollback and dynamic `shared_bounds` mouse remapping), recycled frame buffer pool, Per-Monitor DPI v2 coordinate normalization, `SendInput` scancode injection (via compile-time keymap LUT), UIPI / Secure Desktop privilege block detection (`ControlMsg::InputBlockStatus` edge-triggered alerts with Viewer `[INPUT BLOCKED]` / `[UIPI BLOCK]` / standalone 3-line ASCII banner) and Windows `localdesk doctor` IL/desktop readiness diagnostics, Windows console QuickEdit hang prevention + VT ANSI auto-detection, display sleep inhibit (`SetThreadExecutionState`), GDI `BitBlt` initial static-desktop fallback, out-of-band DXGI cursor extraction (`GetFramePointerShape` + `PointerPosition`, eliminating per-frame CPU cursor cloning/compositing and emitting 0 video frames on cursor-only motion), early `AcquireNextFrame` `capture_us` telemetry stamping, and automatic DXGI pipeline/staging/shared-`MonitorBounds` recreation on `DXGI_ERROR_ACCESS_LOST` or display mode changes.
- **Unified Remote Ground-Truth Cursor Overlay & Zero-Copy Viewer**: Inside an active control viewport (`enable_input && mouse_in_viewport && window_focused && !host_locked && remote_cursor_active`), the Viewer hides the local OS pointer via an RAII `LocalCursorGuard` and renders the remote cursor bitmap + hotspot directly on the GPU canvas at the remote host's ground-truth coordinates (immediately restoring the local OS pointer on letterbox black bars, focus loss, window leave, lock overlay, or exit, and skipping video texture re-upload on cursor-only redraws); on Linux NVIDIA/Optimus systems, decoded `CUDA` surfaces can present directly via CUDA↔OpenGL interop (`cuda_gl.rs`) without CPU readback.
- **Sharp `4:4:4` Text & Low Latency (`1080p` / `1440p`)**: Defaults to `--chroma 444` (full chroma resolution for crisp colored text) with `--encoder auto` selecting **HEVC RExt `4:4:4`** (`hevc_nvenc`, capped VBR CQ18 with `1.35x` maxrate / `200 ms` normal & `125 ms` throttled VBV bufsize, zero-latency `p1`, `intra-refresh` + `no-scenecut` suppressing periodic IDR loss spikes with fresh-context fallback on unsupported GPUs, direct BGRA/D3D11 input, logged automatic fallback `h264_nvenc → libx264`); `4:2:0` uses `h264_nvenc` → `libx264`. Decoder pre-warms its shared GPU hardware decode device (`CUDA` / `D3D11VA` / `VA-API`) before QUIC handshake (eliminating cold-start frame-1 `P99` spikes), uses persistent 4-stripe AVX2 `YUV444P→BGRA`, `sw_frame` reuse, and a recycled frame buffer pool with logged automatic fallback to single-threaded software decoding, plus 10-second periodic GOP (`fps * 10`) fallback and on-demand IDR.
- **Closed-Loop ABR, Event-Driven Viewer & Congestion Resilience**: Uses CUBIC congestion control with a `64 KiB` initial window by default (`LOCALDESK_QUIC_CC=bbr` opt-in), `send_fairness(false)`, fast ACK thresholds (`max_ack_delay = 2 ms`), and decoupled Host QUIC video send (`write_all_chunks`) with bounded concurrent uni streams (`6`) and flow-control windows.
  - **Viewer**: Up to 4 concurrent video reads and 4 frames waiting for reordering, with a combined limit of 7. `VideoReorderBuffer` preserves reference order, requests an IDR on overflow or a `500 ms` stall, and frees the oldest reader if all slots stay blocked. A newer IDR cancels superseded streams with `STOP_SENDING`. SDL wakeups are event-driven (`ViewerLatest` / `ViewerWakeEvent`), with dedicated `spawn_blocking` decoding.
  - **Host**: QUIC-driven fast-drop / slow-ramp bitrate control every `500 ms` (`AbrController` with sliding-window min-RTT, `bp_streak` debounce, and idle immunity). Deferred increases are rechecked on eligible recovery samples through the same anti-oscillation gate. In-place encoder VBV reconfiguration, `25 ms` send-stall pre-encode non-IDR shedding, and `250 ms` PLI storm throttling (`PliThrottle`). If capture goes idle after a skipped update, the Host retries the newest cached frame once when the same session has queue space, preserving its capture timestamp.
- **Idle Suspension, Borderless Fullscreen, Monitor Hot-Switch & Dynamic Resize**: Suspends capture when idle or minimized (`ControlMsg::SetStreaming { paused }`, keeping `last_raw` cached IDR ready for instant wake); toggles borderless desktop fullscreen via `--fullscreen` or `Ctrl+Shift+F` (`F` in `--no-input`); switches monitors mid-session (`Ctrl+Shift+M` in ungrabbed control mode; `M` in `--no-input` view-only mode) with `[Mon X/N: <name>]` title-bar indicators, live `MonitorList` sync, monotonic frame sequence preservation (`ensure_monotonic_frame_seq`), and zero-stuck-key `InputGuard`/`ReleaseAll`; and handles mid-session resolution/DPI transitions seamlessly without restarting Host or disconnecting Viewer.
- **Encrypted Transport, Unreliable Datagrams (`ALPN localdesk-v2`), Host Aliases & Persistent TOFU**: QUIC (`quinn` + `rustls-ring`) with zero-alloc `[u8; 81]` `VideoFrameHeader` framing, `ALPN localdesk-v2` negotiation for unreliable RFC 9221 QUIC datagrams (`DatagramMsg::{MouseMoveAbs, CursorPos}`, RFC 1982 `DatagramSeqGuard`, `18 ms` settle echo with `CancelSettle` suppression before reliable click/drag/wheel/release events, automatic `localdesk-v1` fallback), persisted Host TLS identity (`host_cert.der`/`host_key.der`/`host_token`, `0700`/`0600` on Unix), and Viewer Trust-On-First-Use (`--tofu`) pinning with friendly `known_hosts` aliases (`localdesk hosts [list|alias|unalias]`, `--alias`, and positional `<TARGET>` lookup).
- **Persistent Multi-Session Host, Classified Auto-Reconnect & Unattended Templates**: Host survives disconnects and invalid pairing tokens, supports authenticated session **Takeover** (`CLOSE_CODE_EVICTED_TAKEOVER=3`), emits cached IDR keyframes on static-desktop reconnects, and guarantees full key/button release via `InputGuard`. Viewer keeps its SDL window persistent across recoverable disconnects (`500 ms..5 s` exponential backoff, `--no-reconnect` opt-out, immediate grab/cursor/held-key release on drop) while stopping cleanly without retrying on `Takeover` eviction or auth/cert rejection; opt-in unattended service templates are provided under `scripts/` (`localdesk-host.service`, `install-linux-user-service.sh`, `install-win11-logon-task.ps1`).
- **Observability, Real-Time OSD & Bidirectional Text + Image Clipboard**: Local rotating logs (`localdesk-*.log`), unified `serde_json`-backed 5s + `session_end` JSONL telemetry (`telemetry-*.jsonl`, `decode_queue` vs `decode_exec` split, `100 ms` active-motion `active_jitter_ms`, 36,000-sample `session_stats` with truncation flags) with `--log-level` / `--log-dir` (default `<config_dir>/logs`, `0700`/`0600` on Unix) and sensitive-field redaction (including live active encoder/decoder backend updates on fallback and live `width`/`height` on resize), low-overhead Viewer real-time OSD overlay (`--osd`, `Ctrl+Shift+I` / `I`, 2s sliding-window metrics plus `+{recent}/{total} (gap {gap})` drop summary), `check-telemetry` & `bench-remote` quantitative checks, NTP-style min-RTT `Ping`/`Pong` clock-offset calibration, `Welcome` capability negotiation, 256 KiB-bounded bidirectional plain-text clipboard sync, and out-of-band `16 MiB`-bounded bidirectional image clipboard (supporting native X11/XWayland `libX11`/`libXfixes` `INCR` + `wl-clipboard` fallback on Linux Viewer, `PNG`/`CF_DIBV5`/`CF_DIB` on Windows, `BMP`/`JPEG`/`WebP` → PNG transcoding, and image-over-URI/path priority when both text and image are present) over dedicated low-priority bidirectional QUIC streams with echo-loop suppression.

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

Optional flags: `--source auto|wayland|dxgi|synthetic`, `--monitor <index|name|primary|reselect>`, `--chroma 444|420`, `--encoder auto|hevc-nvenc|nvenc|x264`, `--fps 60`, `--bitrate 12000`, `--token <6-digit>`, `--ephemeral`, `--no-input`, `--unattended`.

List available monitors (`localdesk monitors`) before selecting `--monitor`, or check Linux Wayland / Windows Host privilege & desktop readiness (`localdesk doctor`).

### 2. Connect Viewer (controlling machine)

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

- **Double-tap Right Ctrl**: Toggle full keyboard grab (forwards solo `Win`/`Super` and `Win+<Key>` system combos while grabbed — using a Viewer-scoped Win32 `WH_KEYBOARD_LL` hook on Windows — while Non-Grab keeps `Win` local; automatically releases held inputs on focus loss).
- **`Ctrl+Shift+F`** (ungrabbed; **`F`** in `--no-input` view-only mode): Toggle borderless desktop fullscreen (`[FS]` indicator).
- **`Ctrl+Shift+M`** (ungrabbed; **`M`** in `--no-input` view-only mode): Cycle active capture monitor on multi-monitor hosts (releases held keys cleanly and emits a fresh IDR).
- **`Ctrl+Shift+1`** (ungrabbed): Toggle `1:1` native pixel size vs aspect-preserving fit.
- **`Ctrl+Shift+I`** (ungrabbed; **`I`** in `--no-input` view-only mode): Toggle the low-overhead OSD real-time diagnostics overlay.
- **`Ctrl+Shift+K`** (ungrabbed): Force IDR keyframe request.

### 5. Automated Verification, Remote Benchmark & Telemetry Gates

```bash
cargo run --release --offline -p localdesk-app -- verify --require-hw
cargo run --release --offline -p localdesk-app -- verify --require-hw --width 2560 --height 1440
localdesk check-telemetry --role viewer
localdesk bench-remote msi --duration-secs 10 --cursor-probes 60 --mtp-probes 30
```

- `verify` runs 10 suites (33 checks; 35 with `--require-hw`): `4:4:4` text/stroke quality, 180-frame `4:2:0`/`4:4:4` latency & inter-frame jitter P95 (`1080p` / `1440p`), `4:2:0` + `4:4:4` packet-loss PLI recovery, static idle zero-encode + out-of-band `Cursor-Only Out-of-Band`, input ordering + RTT + disconnect anti-stuck-key, multi-session lifecycle + Takeover + static TTFF + clipboard anti-loop, mid-session dynamic resolution adaptation (`<= 500 ms`, IDR, `SSIM >= 0.96`, anti-stuck-key, `Welcome` sync), `8. Congestion & ABR` (`PLI Storm Throttling` + `Dynamic Bitrate Reconfig`), `9. Multi-Monitor Switch` (`Same/Cross-Res Switch` `<= 500 ms` + `SSIM >= 0.96` + monotonic `seq` + `Switch Key Release Safety`), and `10. Idle & ImgClip` (`Idle/Paused Suspend & TTFF` + `1080p PNG Sync & Ping RTT`).
- `check-telemetry` audits real-session `telemetry-*.jsonl` logs offline against HW acceleration, latency `P95`/`P99`, SDL `present`, jitter `P95`, dropped frames, codec errors, and QUIC loss thresholds (supporting `--file`, `--role`, `--last-intervals`, and `--allow-sw`).
- `bench-remote` measures live remote Cursor-RTT, Motion-to-Photon latency, and 60 Hz frame pacing (`--headless`, `--json`).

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
- If a host/viewer GPU lacks hardware HEVC `4:4:4` (`RExt`) encode or decode support, LocalDesk logs a `WARN` fallback to H.264 / single-threaded software decoding; pass `--chroma 420` when lower decode/bandwidth cost is preferred.
- X11 fallback, audio streaming, and file transfer are out of scope.
