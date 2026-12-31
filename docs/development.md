# Development

Run the commands below from the repository root unless a block changes directory.
For a release build, prime the Cargo and Gradle caches first. The check scripts
use locked, offline Rust dependencies. See [benchmarks and telemetry](benchmarks-and-telemetry.md)
for an isolated binary and instructions on measuring changes.

## Workspace map

The [workspace manifest](../Cargo.toml) lists 13 Rust crates. Binary names can
differ from their package names, particularly for automation.

| Crate | Responsibility |
| --- | --- |
| `localdesk-proto` | Wire types, framing, key maps, bitstream and pointer ordering. |
| `localdesk-core` | Frame and device interfaces, timing, quality measurement and bitrate decisions. |
| `localdesk-control` | Host management, authenticated local IPC, discovery, QR codes and shortcut definitions. |
| `localdesk-desktop` | Graphical launcher, local Host controls, Viewer supervision, themes and tray. |
| `localdesk-transport` | QUIC/TLS, identity, saved peers, pairing limits, mDNS and Wake-on-LAN. |
| `localdesk-media` | Native NVENC, FFmpeg encoding and decoding, color conversion and image codecs. |
| `localdesk-capture-linux` | Wayland portals, PipeWire, input, clipboard and GNOME unlock. |
| `localdesk-capture-windows` | DXGI, display modes, input injection, cursor and privilege diagnostics. |
| `localdesk-session` | Client authentication, receive ordering, repair, session state and bounded delivery. |
| `localdesk-cli` | `localdesk-ctl` one-shot commands and JSONL automation. |
| `localdesk-app` | `localdesk` Host, native Viewer, verification, telemetry and benchmarks. |
| `localdesk-web` | `localdesk-web` gateway, browser client, TLS and WebSocket bridge. |
| `localdesk-ffi` | UniFFI session bindings and frame delivery for Android. |

[android/](../android/) contains the Jetpack Compose app and MediaCodec integration.
[scripts/](../scripts/) holds installers, builds, checks and benchmark helpers.
[assets/](../assets/) holds the icon and Windows manifest. [docs/](./) holds the
manuals and [historical investigations](archive/).

## Incremental checks

[dev-check.sh](../scripts/dev-check.sh) keeps its incremental Cargo target outside
the checkout at `/var/tmp/localdesk-dev-inner`. It enforces `-D warnings` and
rejects empty test runs. Choose the scope appropriate to the edit.

```bash
./scripts/dev-check.sh --changed
./scripts/dev-check.sh -p localdesk-app --bin localdesk -- reorder::
./scripts/dev-check.sh -p localdesk-session --lib
./scripts/dev-check.sh --all
./scripts/dev-check.sh --tune-bin
```

- `--changed` is the default. It considers tracked differences from HEAD and
  non-ignored untracked paths. Diff checks run even on a clean tree. Markdown
  changes select the [link checker](../scripts/lib/check-markdown.py) and
  script changes select isolated tests.
  - Changes to `crates/*.rs` (shared sources), `Cargo.toml`, `Cargo.lock`,
    `clippy.toml` or `.cargo/config.toml` select Markdown and workspace checks.
  - Crate changes select the affected packages. Changes under `assets/*` select
    `localdesk-desktop`, `localdesk-app` and the isolated script tests. For both
    routes the script uses `cargo metadata` to include all transitive reverse
    dependencies and runs the `architecture` test before the package checks.
  - Changes under `android/*` require `./scripts/check.sh`. The incremental check
    fails for Android changes or any unmapped path, even in a mixed change set.
- Use `-p <crate> [--bin <bin> | --lib] [--no-clippy] [-- <filter>...]` to
  focus tests. The default package lint covers all targets. `--no-clippy` skips
  that lint for the focused run.
- `--all` runs diff and Markdown checks, workspace Clippy and tests, then the
  isolated script gates. `--tune-bin` builds the incremental `dev-release`
  binary at `/var/tmp/localdesk-dev-inner/dev-release/localdesk` by default.
- `./scripts/dev-check.sh --clean` clears the approved inner-loop target directory.

The Markdown checker resolves inline links against Git-tracked files and validates
local heading anchors. Add new destinations to the index before checking incoming
links. An untracked file on disk cannot satisfy a link. Run
`python3 scripts/lib/check-markdown.py` directly to check a clean checkout.

## Release checks

[check.sh](../scripts/check.sh) runs the isolated outer loop. Use one hardware
mode and add `--no-android` only when deliberately omitting Android coverage.

```bash
./scripts/check.sh
./scripts/check.sh --no-hw
./scripts/check.sh --hw-full
./scripts/check.sh --no-hw --no-android
```

| Stage | Check |
| --- | --- |
| 1/10 | `git diff --check` and `git diff --cached --check` for working and staged changes. |
| 2/10 | Check tracked Markdown destinations and heading anchors and reject unclosed code fences. |
| 3/10 | `cargo test --locked --offline --workspace`, including [syn architecture probes](../crates/localdesk-app/tests/architecture.rs) and [QuickJS browser tests](../crates/localdesk-web/tests/web_js.rs). Each of 22 required suites must report `passed > 0`, with at least 860 passing tests overall. |
| 4/10 | Linux release build, then desktop ELF linkage and missing-library checks. |
| 5/10 | Windows x64 workspace test compilation checks and release bundle. |
| 6/10 | PE imports, dynamic NVIDIA driver loading, desktop GUI subsystem, resources and the exact eight-DLL bundle. |
| 7/10 | Linux and Windows x64 workspace Clippy across all targets with warnings denied. Linux also checks `localdesk-cli --no-default-features` and `localdesk-ffi --features cli --bin uniffi-bindgen`. |
| 8/10 | Run `toolbar_sdl_software_readback` with `SDL_VIDEODRIVER=dummy`, then [isolated-gates.sh](../scripts/tests/isolated-gates.sh) for mocked tools, installers, cleanup and negative cases. |
| 9/10 | Offline Android build with an isolated `LOCALDESK_ANDROID_TARGET_DIR`. Run unit tests, live Host JNA streaming and `lintDebug`. Kotlin and lint warnings fail the build. Check fresh test reports, run `assembleDebug` and [verify-apk-16kb.sh](../android/verify-apk-16kb.sh) for signing and 16 KiB alignment, and check checkout status. |
| 10/10 | Hardware verification at 1920 by 1080 by default, with CPU snapshots around verification. |

`--no-hw` skips stage 10 and passes `-Dlocaldesk.e2e.requireHw=false` in stage 9
to test live Android JNA streaming with `libx264`. The default and `--hw-full`
require `native_h264_nvenc` for that stream.

`--hw-full` adds 2560 by 1440 verification
and six GPU test cases covering CUDA-GL scaling and asynchronous presentation,
native hardware, variable-rate bursts, resize and fallback, and operation with
CUDA hidden. `--no-android` explicitly skips stage 9 and its toolchain preflight.

Each run tries a nonblocking lock on a fixed per-user slot and clears its build
directory before and after the run. The lock file lives outside that directory.
If unavailable, a concurrent or nested run uses a fresh random directory with
managed sccache disabled. The fixed slot can use sccache when installed, with
a default `2G` limit and a separate Unix domain socket per cache directory.
Set `LOCALDESK_NO_SCCACHE=1` to disable automatic setup and use plain rustc
when no wrapper is configured.

### Android prerequisites

Use JDK 17 (`JAVA_HOME`, fallback `~/.local/opt/jdk-17`) and Android SDK API 35
with NDK `27.1.12297006`. The outer loop checks `ANDROID_HOME`, then
`ANDROID_SDK_ROOT`, then `~/Android/Sdk`. Missing tools fail the selected gate.
Stage 9 requires at least 112 tests with zero skipped, failed or errored tests.
Missing or stale JUnit reports fail even if Gradle returned success. The required
live JNA tests use the Linux release Host built by the same run.

## Platform builds

### Windows x64

Prepare the Rust `x86_64-pc-windows-gnu` target, MinGW cross tools and the
FFmpeg and SDL2 SDK trees at `.win-sdk/ffmpeg` and `.win-sdk/sdl2`.
[build-win64.sh](../scripts/build-win64.sh) uses SDL2 under `x86_64-w64-mingw32`
and links FFmpeg dynamically.

```bash
./scripts/build-win64.sh --check-tests
./scripts/build-win64.sh --clippy-only
```

The first command runs `cargo check` for Windows workspace tests, then builds
and packages both release executables. Without flags only the build and packaging
run. The second command stops after Clippy. The default output directory
`dist/localdesk-win64` is replaced during packaging. Keep [the full portable bundle](unattended-host.md#desktop-launchers-and-portable-bundle)
together when copying it to Windows.

### Android arm64-v8a

Export `ANDROID_HOME` for the standalone scripts. Install SDK Build Tools 35.0.0
and the Rust `aarch64-linux-android` target. From the root, run the following
steps for a debug APK and a separate alignment check.

```bash
cd android
./build-rust-ffi.sh
./gradlew :app:testDebugUnitTest :app:lintDebug
./gradlew :app:assembleDebug
./verify-apk-16kb.sh app/build/outputs/apk/debug/app-debug.apk
```

[build-rust-ffi.sh](../android/build-rust-ffi.sh) builds the native library,
host JNA library and generated Kotlin bindings. Gradle also invokes it before
building. Standalone unit tests may skip live Host coverage without the outer
loop's Host settings. [verify-apk-16kb.sh](../android/verify-apk-16kb.sh)
checks native libraries, 16 KiB ZIP alignment and the APK signature.

## Web gateway

`localdesk-web` bridges a paired Host to a WebCodecs browser without transcoding.
It requests H.264 4:2:0 with inline headers. Use a saved alias or an IP and port.
These examples show alternative listeners for the same Host.

```bash
localdesk-web msi
localdesk-web msi --listen 0.0.0.0:8443 --tls-self-signed --tls-dir ./web-tls --allowed-host desk.lan
```

- The default `127.0.0.1:0` chooses a loopback port and serves HTTP/WS with a
  page meta token. Open the URL printed at startup.
- Non-loopback listeners require HTTPS/WSS. Use `--tls-cert` with `--tls-key`,
  or `--tls-self-signed` with optional `--tls-dir` for persistence or
  `--tls-ephemeral` for a temporary identity. A wildcard bind requires at least
  one specific `--allowed-host` IP or DNS name. Verify a self-signed certificate
  fingerprint before trusting it.
- LAN mode authenticates browser access with a token and cookie. On loopback,
  `--require-web-auth` enables that policy and requires TLS. Set
  `LOCALDESK_WEB_ACCESS_TOKEN` or pass `--web-token-fd` on Unix. Otherwise keep
  the generated access token printed at startup private.
- Host credentials are separate. Use `--fingerprint` or `--tofu` for initial
  trust and `--token-stdin`, Unix `--token-fd` or `LOCALDESK_TOKEN` for pairing.
  `--no-intra-refresh` disables intra-refresh negotiation. `--avcc-fallback`
  selects AVCC packaging. `--no-reconnect` disables automatic reconnect.

## Automation CLI

**Every `localdesk-ctl` connection takes the Host's single active session,
including read-only observation.** Use [local Host control](unattended-host.md#local-host-control)
for local administration without opening a remote session.

```bash
localdesk-ctl --json status msi
localdesk-ctl monitors msi
localdesk-ctl clipboard msi get
localdesk-ctl screenshot msi --out frame.png
localdesk-ctl agent msi --mode observe
```

`--json` is accepted for structured output. First-time connections support
`--tofu` or `--fingerprint` and `--token-stdin` or Unix `--token-fd`. An inherited
descriptor keeps stdin free for an agent. The `screenshot` Cargo feature is
enabled by default and is required for PNG capture. Other commands request
control-only video negotiation.

One-shot writes require `--control`. Click coordinates are normalized from 0 to 1.
The following commands send input or replace remote clipboard text.

```bash
localdesk-ctl --control key msi --code KeyA --action tap
localdesk-ctl --control click msi --x 0.5 --y 0.5
localdesk-ctl --control clipboard msi set "sample text"
```

`agent` starts in `observe` mode by default. It emits an `automation/1` hello,
then exchanges one JSON object per line. A request such as
`{"id":1,"cmd":"status"}` returns the same ID. Read-only mode allows `status`,
`monitors` and `clipboard_get`. To authorize writes in the agent, explicitly start
`localdesk-ctl agent msi --mode control`. The one-shot flag does not change agent mode.
