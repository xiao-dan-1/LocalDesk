# Protocol, video and input

A session carries control, video, pointer updates and clipboard data over QUIC.
The Host captures one selected display. The client decodes the negotiated stream
and draws the remote cursor independently when the platform supplies its shape.

## Pointer input and compatibility

TLS 1.3 ALPN selects the highest common protocol. The current offer, in order,
is v5, v4, v3 and v1. The [transport implementation](../crates/localdesk-transport/src/lib.rs)
also checks that each message belongs to the negotiated version.

| Peers | ALPN | Behavior |
| --- | --- | --- |
| Both support v5 | `localdesk-v5` | Inherits v4. Negotiates codec and chroma profiles, intra-refresh, inline header requirements and control-only sessions (`video_disabled`). |
| Highest common version is v4 | `localdesk-v4` | Inherits v3 pointer ordering and reliable fallback. Adds optional Windows resolution matching. |
| v3 with QUIC datagrams | `localdesk-v3` | Motion and cursor positions can use datagrams. Buttons and wheels travel reliably with target coordinates when available. |
| v3 without datagrams | `localdesk-v3` | Motion and cursor updates use the reliable control stream. |
| Older peer offering v1, including v1.9.0 | `localdesk-v1` | All pointer updates travel reliably. A lost packet can delay subsequent moves. |
| Peer offering only `localdesk-v2` | None | Handshake fails. v2 cannot order motion against a click. |

For v5, v4 and v3, the Host discards stale motion and can buffer the latest move
for an upcoming command. The Viewer can resend the latest move once after 18 ms.
The Host can do the same for a cursor position. If the initial motion datagram
cannot be sent, the Viewer sends that move reliably.

The Viewer control writer and Wayland portal worker can coalesce free motion
while retaining drag, button and key order. Earlier motion samples can still be
combined or lost. The Viewer sends the final pending move with a drag release,
even when the pointer leaves the viewport and the release itself has no target.

Windows maps input through the selected monitor's bounds with Per-Monitor DPI v2
coordinates. It prevents move coalescing during a drag. A positioning failure
blocks new presses and wheel events until a move succeeds. Releases are still
attempted. `SendInput` uses scan codes from a compile-time key map.

Focus loss, monitor switches and disconnects trigger held-key and button cleanup.
Failed releases remain pending for another attempt. Windows can keep rejecting
input on a locked desktop or over an elevated window. Edge-triggered
`ControlMsg::InputBlockStatus` updates drive the `[INPUT BLOCKED]` title,
`[UIPI BLOCK]` overlay or standalone three-line warning. Run `localdesk doctor`
in the interactive session and check [Host privileges](unattended-host.md#windows-1011-interactive-login).

### Viewer controls and display changes

The [shortcut registry](../crates/localdesk-control/src/shortcuts.rs) supplies
the bindings for both the Viewer and desktop settings. Double-tap Right Ctrl
within 400 ms to toggle keyboard grab while connected with input enabled.
While grabbed on Windows, a Viewer-scoped `WH_KEYBOARD_LL` hook forwards
Win/Super alone and Win combinations. Otherwise Win stays local.

`--fullscreen` starts borderless fullscreen (`[FS]` in the title). The title
also identifies the active monitor. Switching monitors releases held input
and requests a keyframe. Fullscreen, scaling and monitor changes need no reconnect.

`--match-resolution` is off by default. With v4 or v5 the Viewer can ask a
Windows Host to match the Viewer's physical display resolution. Disconnecting
restores the previous mode unless someone independently changed it. A separate
watchdog handles restoration after a Host crash. For local pixel mapping alone,
use the 1:1 toggle without requesting a remote mode change.

## Capture and cursor separation

### Wayland

The Host uses xdg-desktop-portal RemoteDesktop, ScreenCast and Clipboard with
persistent restore tokens and PipeWire. One node is active among the authorized
streams. `PwCommand::SwitchNode` changes it while `frame_seq` stays monotonic.
Pointer routing follows the live `active_node_id`. A minimized Viewer can suspend
the stream via `StreamRc::set_active`. See [authorization and standby](unattended-host.md#gnome-wayland-and-systemd-user-services).

The capture loop retains the latest valid damage frame and recycles buffers.
For linear DMA-BUF (modifier 0), it caches `mmap` mappings, brackets access with
`DMA_BUF_IOCTL_SYNC` and uses AVX2 for write-combining copies when available.
Buffer and `SPA_META_Header` checks filter invalid or corrupted video. Cursor-only
updates wake the consumer through `cursor_pending` without waiting for new pixels.

The PipeWire maximum frame rate normally equals the target. For a 60 fps target
a compositor using an integer divisor can produce 48 Hz on a 144 Hz display and
60 Hz on a 60 or 120 Hz display. The Host also paces its capture loop.

`CursorMode::Metadata` separates the pointer with `Meta::Cursor` and
`Meta::VideoDamage`. Zero-damage pointer updates need no video frame.
An unsupported metadata request can fall back to an embedded cursor.

### Windows

DXGI Desktop Duplication extracts shape and position through `GetFramePointerShape`
and `PointerPosition`. Pointer-only motion can generate zero video frames, avoiding
per-frame CPU cursor cloning and compositing. `capture_us` is stamped early at
`AcquireNextFrame`. On an initially static desktop, GDI `BitBlt` can seed the image.

The Host recycles frame buffers, rebuilds the DXGI pipeline and staging resources
on access loss (`DXGI_ERROR_ACCESS_LOST`) or mode changes, and updates shared
monitor bounds for pointer mapping. A failed monitor switch can roll back.
`SetThreadExecutionState` inhibits display sleep during capture. Console setup
guards against QuickEdit pauses and detects VT support for ANSI output.

### Cursor presentation

During control the Viewer uses the remote shape as the native pointer when possible.
Leaving the viewport or losing focus restores the local pointer. The overlay prefers
the local position during control and falls back to the Host's reported position.
SDL and OpenGL round pixel coordinates and hotspots consistently.

## Video profiles and encoding

`--chroma 444` preserves full color detail at text edges. `--chroma 420` subsamples
color in both dimensions for wider compatibility. These are the startup choices.

| Host preference | Selection |
| --- | --- |
| `--encoder auto --chroma 444` (default) | HEVC NVENC, then H.264 NVENC, then software H.264 (`libx264`). |
| `--encoder auto --chroma 420` | H.264 NVENC, then `libx264`. |
| `--encoder hevc-nvenc` | Request HEVC NVENC. |
| `--encoder nvenc` | Request H.264 NVENC. |
| `--encoder x264` | Use software H.264. |

For v5 the Host selects the first client-preferred profile it supports. The
native Viewer prefers HEVC 4:4:4, H.264 4:4:4, H.264 4:2:0, then HEVC 4:2:0.
A Host restricted to 4:2:0 excludes 4:4:4 profiles. Web requests H.264 4:2:0.
The client advertises whether it accepts intra-refresh and requires inline
Annex B parameter sets. Control-only negotiation skips video.

`LOCALDESK_NVENC_BACKEND=auto` prefers native NVENC on 64-bit Linux and Windows
with driver API 12.0 or later. `native` also allows FFmpeg fallback on device or
initialization failure. `ffmpeg` bypasses the native path. Native paths handle
HEVC 4:4:4 and H.264 4:2:0. Windows can register DXGI D3D11 textures directly
with NVENC. Linux uploads BGRA from host memory and reuses CUDA resources on resize.

### Rate control

Native NVENC keeps `frameRateNum` fixed at the configured rate through bitrate
changes. For variable frame rates, `AbrController` scales the utilization budget
to observed cadence within 40–100% of nominal bitrate.

| Configuration | Peak relative to target | Nominal VBV |
| --- | --- | --- |
| Intra-refresh with CQ18 | 1.00x | 150 ms |
| Plain VBR at ceiling | 1.35x | 200 ms |
| Plain VBR below ceiling | 1.05x | 125 ms |

Average bitrate follows the target. CQ18 keeps average and peak monotonic.
The buffer has a 100,000-bit floor capped at 300 ms of bitrate. A rejected
intra-refresh initialization can retry plain VBR on a fresh session.

### Decode and presentation

The native Viewer prewarms the hardware device and tries hardware decode.
A failure can fall back to single-threaded software decode of the same codec.
The stream's chroma stays unchanged. For difficulty decoding HEVC 4:4:4, try
`--chroma 420 --encoder auto` on the Host and reconnect.

Compatible NVIDIA systems on Linux and Windows default to CUDA-GL presentation
of 8-bit YUV444P or NV12 surfaces without CPU readback. Scaled video uses
Lanczos2 with anti-ringing by default. 1:1 pixels pass through unchanged.
Interop failure falls back to SDL. Force this path with `LOCALDESK_VIEWER_RENDER=sdl`.
The CPU path reuses decoded buffers and can convert YUV444P to BGRA with AVX2.

## Transport, congestion and recovery

QUIC uses `quinn` with `rustls-ring`. Each framed `VideoFrameHeader` occupies
81 bytes including its four-byte length. `Welcome` communicates session parameters.
NTP-style Ping/Pong samples estimate the clock offset using the minimum RTT.

CUBIC starts with a 64 KiB window. `LOCALDESK_QUIC_CC=bbr` opts into BBR.
The transport sets `send_fairness(false)` to finish equal-priority frames in order
and requests a maximum ACK delay of 2 ms. Keyframes can preempt delta frames.
The Host decouples encoding from `write_all_chunks` sends. Limits include six
concurrent unidirectional streams, a 1 MiB send window, a 2 MiB receive window
and 1 MiB per receive stream. Video counts use actual QUIC stream indexes.

### Viewer repair

- Up to four video reads can run concurrently. Up to eight frames can wait in
  `VideoReorderBuffer`, with 11 total across readers and queued frames.
  The queue preserves reference order. Repair generations connect the capture,
  QUIC write and reorder stages.
- An incomplete read can finish during an idle desktop interval. If every slot
  stays blocked for 500 ms the oldest reader is released. A confirmed failure,
  including premature EOF without a later frame, or queue overflow requests an IDR.
- An accepted repair cancels expired blocked deltas. Decoding resumes from an
  independent keyframe. An early newer IDR cancels superseded streams with
  `STOP_SENDING`. Web and FFI clients use a shared bounded mailbox.
- Native decoding runs in `spawn_blocking`. `ViewerLatest` and `ViewerWakeEvent`
  drive SDL wakeups when work arrives.

### Host feedback and idle recovery

Every 500 ms the Host evaluates QUIC feedback, sliding minimum RTT and encoder
backpressure. It cuts bitrate quickly and raises it gradually. A pressure streak
debounces transient samples. Idle periods do not drive the usual adjustments.
Deferred increases pass the same anti-oscillation checks on eligible recovery
samples. Native NVENC cuts preserve references without forcing an IDR.
Only FFmpeg HEVC NVENC keeps the two-second cut cooldown.

Before encoding a delta, the Host reserves a queue slot and considers send pressure,
RTT growth and recent frame size alongside a 25 ms stall guard. If capture goes
idle after a skipped update, it retries the newest cached frame once when the
same session has space, preserving the original capture timestamp.

Picture loss indications (PLI) are throttled to 250 ms. The Host coalesces
confirmed failures in that interval and skips deferred requests already covered
by a newer IDR. On Wayland an accepted request wakes the current capture wait.
Minimizing pauses capture. A cached keyframe can restore a static desktop on
resume or reconnect. Native Linux NVENC can reuse resident pixels of the same
immutable pinned frame. FFmpeg can reuse pinned Linux BGRA buffers.

## Session lifetime and clipboard

The Host limits concurrent handshakes to 16. Pairing failures have per-source
and Host-wide budgets with escalating cooldowns. Invalid tokens leave the Host
available for later authenticated connections. A new authenticated Viewer or
automation client (including observe mode) takes the single active session.
[GNOME unlock](unattended-host.md#unlock-a-locked-session) runs out of band.

On a recoverable disconnect the native Viewer keeps the window open and retries
with exponential backoff from 500 ms to 5 s. `--no-reconnect` disables retries.
Takeover, authentication failure and certificate rejection stop reconnection.

Clipboard sync works in both directions. Plain text is limited to 256 KiB.
Images use dedicated low-priority bidirectional QUIC streams with a 16 MiB PNG
limit. Echo suppression prevents loops. Images take priority over accompanying
URI or path text. BMP, JPEG and WebP inputs can be converted to PNG.

The Linux Viewer uses X11/XWayland via `libX11`, `libXfixes` and `INCR` with
a `wl-clipboard` fallback. Windows handles `PNG`, `CF_DIBV5` and `CF_DIB`.
Wayland Host clipboard access depends on the portal grant.

## Environment reference

Set these in the environment of the named process before starting it.

| Variable | Effect |
| --- | --- |
| `LOCALDESK_VIEWER_RENDER` | `auto` tries CUDA-GL, `cuda_gl` selects that preference, `sdl` forces SDL. |
| `LOCALDESK_VIEWER_SCALE_FILTER` | CUDA-GL uses `auto` for Lanczos2 when scaled or `linear` for bilinear filtering. |
| `LOCALDESK_NVENC_BACKEND` | Host backend preference, `auto`, `native` or `ffmpeg`. |
| `LOCALDESK_QUIC_CC` | `bbr` opts into BBR. The default is CUBIC. |
| `LOCALDESK_PW_MAX_FPS` | Positive PipeWire ceiling, clamped to at least the target fps. |
| `LOCALDESK_PW_EXACT_FPS` | `1` uses the target ceiling even if a larger override is set. |
| `LOCALDESK_PW_DMABUF` | `0` disables the PipeWire DMA-BUF path. |
| `LOCALDESK_WIN_D3D11_ZEROCOPY` | `0`, `off`, `false` or `no` disables the Windows GPU path. |
| `LOCALDESK_DECODE_PROFILE` | Writable [per-frame JSONL path](benchmarks-and-telemetry.md#logs-and-live-diagnostics) for Viewer or verify. Empty disables it. |
| `LOCALDESK_NO_MDNS` | `1` disables Host announcements. |
| `LOCALDESK_NO_SCCACHE` | `1` disables automatic sccache setup in the [outer loop](development.md#release-checks). |
| `LOCALDESK_BIN` | Override the executable for the desktop launcher or remote benchmark wrappers. |
| `LOCALDESK_TOKEN` | Host pairing credential for the Web gateway and automation CLI. |
| `LOCALDESK_WEB_ACCESS_TOKEN` | Browser access credential for the Web gateway's authenticated cookie mode. |
