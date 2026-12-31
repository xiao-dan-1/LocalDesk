# Running an unattended Host

Set up the Host in the desktop account you intend to control. First test an interactive
connection, then arrange startup at login. Keep the pairing token and any QR code that
contains it private. For a first connection, see the [project overview](../README.md).

## Start and inspect the Host

```bash
localdesk --version
localdesk monitors
localdesk doctor
localdesk host --bind 0.0.0.0:9443
```

The default bind accepts connections on all IPv4 interfaces. Choose a specific LAN
address to narrow the listener. In another terminal, run `localdesk host-ctl pairing`
to see the otherwise hidden token. Compare the full SHA-256 fingerprint printed at
startup with the one used on the client.

| Host option | Default and use |
| --- | --- |
| `--bind` | `0.0.0.0:9443`, a UDP socket address for QUIC. |
| `--source` | `auto` selects `wayland` on Linux and `dxgi` on Windows. Use `synthetic` for test frames. |
| `--width`, `--height` | Synthetic dimensions, 1280 by 720. Real capture follows the desktop. |
| `--monitor` | Windows accepts an index, name or `primary`. Wayland uses the portal picker. Read the warning below before using `reselect`. |
| `--chroma` | `444` for text by default, `420` for broader decoder support. |
| `--encoder` | `auto`, `hevc-nvenc`, `nvenc` or `x264`. See [codec selection](protocol-and-input.md#video-profiles-and-encoding). |
| `--fps`, `--bitrate` | Target 60 frames/s and 12000 kbit/s by default. |
| `--token` | Override the saved token for this run. Use a nonempty value without whitespace or control characters. |
| `--ephemeral` | Generate a temporary identity and token. Default IPC and mDNS announcements are disabled. With IPC off, startup prints the token. |
| `--no-input` | Disable remote input injection. On Wayland this selects ScreenCast capture. |
| `--no-mdns` | Suppress LAN announcements. Loopback binds already skip announcements. |
| `--control-ipc PATH` | Override the per-user socket or pipe. `--control-ipc off` disables local control. |
| `--unattended` | Bound the Wayland consent wait and preserve saved authorization on failure. |

Global `--log-level` accepts a level such as `error`, `warn`, `info`, `debug` or
`trace`, or a filter directive. Use `--log-dir` to relocate [logs and telemetry](benchmarks-and-telemetry.md#logs-and-live-diagnostics).

## Identity, discovery and pairing

Configuration lives in `$XDG_CONFIG_HOME/localdesk` (normally `~/.config/localdesk`)
or `%APPDATA%\localdesk` on Windows, with `%USERPROFILE%\.config\localdesk` as fallback.
The Host reuses `host_cert.der`, `host_key.der` and `host_token`. On Unix the directory
is private (`0700`). Key and token files use `0600`. The public certificate is created
with mode `0644` subject to the process umask.

```bash
localdesk hosts discover --timeout-ms 1500
localdesk viewer --addr <HOST_IP>:9443 --fingerprint <SHA256_HEX> --token-stdin --alias msi
localdesk viewer msi
localdesk viewer --addr <HOST_IP>:9443 --fullscreen --osd
```

Discovery returns address hints and short fingerprints. Verify the full fingerprint on
the Host. `--fingerprint` pins it explicitly. Alternatively, `--tofu` trusts the first
certificate and saves it after authentication. A conflicting saved pin stops the connection.
Investigate a mismatch before trusting a replacement Host. `--token-stdin` reads the first
line and excludes `--token`, which can expose a secret in shell history or process listings.

The client keeps credentials in `known_hosts`. Version 2 groups addresses by the
64-hex-digit SHA-256 fingerprint, so one Host can retain its alias and MAC across DHCP
changes. For a new address, supply the known full fingerprint to reuse that record.
The listing abbreviates fingerprints and omits tokens. Use an alias of 1–64 ASCII letters, digits, dots, underscores
or hyphens that does not parse as an address.

```bash
localdesk hosts                       # Same listing as localdesk hosts list
localdesk hosts alias <HOST_IP>:9443 msi
localdesk hosts set-mac msi 02:00:00:00:00:01
localdesk hosts wake msi
localdesk hosts unalias msi
```

Substitute the actual NIC address before waking the Host. Wake-on-LAN sends a magic
packet to `255.255.255.255:9`. The machine and LAN must support waking by broadcast.
`localdesk hosts discover` waits 1500 ms by default. `--timeout-ms` accepts 1–30000.

For Android, expand the pairing QR code in `localdesk-desktop`. Scan it with the
phone's scanner and open the link in LocalDesk, or paste the link into the client.
LocalDesk requests no camera permission. The link only fills the connection form.
Check the fingerprint, supply a missing token and confirm the connection.

```text
localdesk://pair?v=1&addr=...&fp=...[&token=...][&name=...]
```

Brackets indicate optional fields. Use a concrete address and nonzero port, percent-encode
the address and optional values, and use the full lowercase hexadecimal fingerprint.
The link is limited to 1024 bytes and the token to 512 bytes.

## Local Host control

`localdesk host-ctl` and the desktop app share an authenticated local endpoint.
Linux sockets use `0600` and verify peer credentials with `SO_PEERCRED`. A Windows
named pipe allows a medium-integrity client to manage an elevated Host in the same
user session. It checks the user SID, session and integrity level.

```bash
localdesk host-ctl status
localdesk host-ctl pairing
localdesk host-ctl switch-monitor <index>
localdesk host-ctl rotate-token
localdesk host-ctl rotate-token --kick
localdesk host-ctl disconnect-viewer
localdesk host-ctl shutdown
```

Choose one action at a time. `pairing` reveals the secret. Rotation changes the token
for future connections. Add `--kick` to disconnect the current session immediately.
`disconnect-viewer` leaves the Host available, while `shutdown` stops it.
For a custom endpoint use `localdesk host-ctl --socket PATH --json status`.
Match `PATH` to the Host's `--control-ipc` value. If another Host already owns the
default endpoint, a second instance may continue with QUIC only.

## GNOME Wayland and systemd user services

1. Sign in to GNOME. Run `localdesk monitors` to list Mutter DisplayConfig outputs.
   Start `localdesk host` interactively and grant the portal request, or run
   `localdesk authorize-monitors` to select multiple outputs and grant RemoteDesktop,
   ScreenCast and clipboard access. Check the reported clipboard grant.
2. A successful grant saves `~/.config/localdesk/wayland_rd_restore_token` atomically
   with mode `0600`. Cancellation preserves the previous token.
   `localdesk authorize-monitors --view-only` uses ScreenCast alone and the separate
   `wayland_restore_token`. **`localdesk host --monitor reselect` clears saved
   Wayland tokens before reopening the picker.** Use the authorization command to keep the
   previous selection if you cancel.
3. Stop the interactive test Host before starting the service. Review the units from
   [install-linux-user-service.sh](../scripts/install-linux-user-service.sh).
   The default `--dry-run` prints paths and contents. `--install` writes the units.
   Use `--bin PATH` for a different executable and `--args "--bind 0.0.0.0:9443"`
   to append options after `host --unattended`.

```bash
localdesk doctor
./scripts/install-linux-user-service.sh --dry-run --with-autolock
./scripts/install-linux-user-service.sh --install --with-autolock
systemctl --user daemon-reload
systemctl --user enable --now localdesk-host.service
systemctl --user enable localdesk-autolock.service
```

The optional `--with-autolock` unit locks the session after GDM `AutomaticLogin`
for standby after a cold boot. Omit that flag and the last command for ordinary login.
After reauthorizing monitors, restart the user Host service to pick up the new grant.
Run `localdesk doctor` again to inspect the portal, tokens, GDM and unit readiness.

Unattended startup limits the portal start wait to 12 seconds. Capture availability
tracks lock and sleep transitions. The Host uses `org.gnome.SessionManager.Inhibit`
and watches logind `PrepareForSleep`. Unix `SIGTERM` initiates clean release.

### Unlock a locked session

```bash
localdesk unlock msi
localdesk unlock --addr <HOST_IP>:9443 --fingerprint <SHA256_HEX> --token-stdin
```

`localdesk unlock <TARGET>` accepts an alias or address, including for a Host started
in locked standby. Use either the positional target or `--addr`. As with Viewer,
saved credentials, `--alias`, `--tofu`, `--fingerprint`, `--token` and `--token-stdin`
are supported. The masked GNOME password prompt is separate from pairing.
GDM reauthentication runs out of band and leaves an active Viewer connected.
A Host launched from a non-graphical logind scope such as SSH automatically tries
`systemd-run --user` to route reauthentication through the user manager.

## Windows 10/11 interactive login

Run `localdesk.exe host` in the interactive logon session (Session 1 in this setup).
A service or SSH process in Session 0 cannot capture that desktop. Allow inbound
**UDP 9443** on the appropriate LAN profile in Windows Defender Firewall.
Run `localdesk.exe doctor` there to inspect the desktop and process integrity level.

Use [install-win11-logon-task.ps1](../scripts/install-win11-logon-task.ps1) once
from an Administrator PowerShell. Adjust the binary path before running these commands.

```powershell
.\scripts\install-win11-logon-task.ps1 -BinaryPath 'C:\LocalDesk\localdesk.exe' -DryRun
.\scripts\install-win11-logon-task.ps1 -BinaryPath 'C:\LocalDesk\localdesk.exe' -RunLevel Highest
Start-ScheduledTask -TaskName 'LocalDeskHost'
```

`-HostArgs` replaces the full argument string (default `host`). `-TaskName` changes
the task name. The default `-RunLevel Highest` provides High IL for an administrator.
With `-RunLevel Limited`, UIPI can block input to elevated apps such as Task Manager.
UAC Secure Desktop (`Winlogon`) and Windows lock screens require a `SYSTEM` service
and remain outside LocalDesk's scope.

## Desktop launchers and portable bundle

`localdesk-desktop` discovers peers, manages the local Host and launches the Viewer.
It can focus or gracefully close an existing Viewer. Use `--start-minimized` with a
working tray, `--ipc PATH` for single-instance activation and `--host-ipc PATH`
for the Host control endpoint. The app follows the system theme and supports HiDPI tray icons.

- [install-linux-desktop-entry.sh](../scripts/install-linux-desktop-entry.sh) supports
  `--dry-run`, `--install` and `--uninstall`. Override paths with `--bin` and `--icon`.
- [install-win11-shortcuts.ps1](../scripts/install-win11-shortcuts.ps1) accepts
  `-DesktopExe 'C:\LocalDesk\localdesk-desktop.exe'`, `-StartMinimized`,
  `-DryRun` and `-Uninstall`. Shortcuts use the embedded Windows icon.

Keep the files produced by [build-win64.sh](../scripts/build-win64.sh) together.
The default bundle is `dist/localdesk-win64`. [check.sh](../scripts/check.sh)
checks exactly eight runtime DLLs for the release build.

| Contents | Files |
| --- | --- |
| Executables | `localdesk.exe`, `localdesk-desktop.exe` |
| Setup | `install-win11-logon-task.ps1`, `install-win11-shortcuts.ps1` |
| SDL2 (zlib license) | `SDL2.dll` |
| FFmpeg (LGPL/GPL depending on build) | `avcodec-62.dll`, `avdevice-62.dll`, `avfilter-11.dll`, `avformat-62.dll`, `avutil-60.dll`, `swresample-6.dll`, `swscale-9.dll` |
