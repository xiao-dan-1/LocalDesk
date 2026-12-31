# Benchmarks and telemetry

Use loopback verification to check a build, session telemetry to investigate a
specific connection, and unified benchmarks to compare repeatable runs.

## Verify an isolated build

Build from the repository root in a separate target directory. This leaves the
installed Host binary untouched. The PATH change selects this build in the current shell.

```bash
cargo build --release --locked -p localdesk-app --target-dir target/bench-dev
export PATH="$PWD/target/bench-dev/release:$PATH"
localdesk verify
localdesk verify --require-hw
localdesk verify --require-hw --width 2560 --height 1440
```

`localdesk verify` defaults to 1920 by 1080. Override `--width`, `--height` or
`--encoder` (`auto`, `hevc-nvenc`, `nvenc`, `x264`). The ten QUIC loopback
suites run 35 checks by default and 37 with `--require-hw`. The two additional
checks require sustained hardware encoding and decoding for both chroma modes.
Suites 7 and 9 also report a `Switch codec trace` during resizes and monitor
switches. With `--require-hw`, either switch fails if encoding or decoding
falls back to software.

| Suite | What to investigate on failure |
| --- | --- |
| 1. Quality | Text and color fidelity in 4:4:4 and the comparison with 4:2:0. |
| 2. Latency | Timing, jitter and codec paths for both chroma formats. |
| 3. Recovery | Keyframe requests and recovery after missing references. |
| 4. Static idle | Unwanted new video frames or missing cursor updates after freeze. |
| 5. Input and safety | Event ordering and release of held inputs after a hard disconnect. |
| 6. Session lifecycle | Invalid credentials, reconnects, takeover, static replay and clipboard limits. |
| 7. Dynamic resolution | Resize handling, input cleanup and reconnect dimensions. |
| 8. Congestion and ABR | PLI throttling and dynamic bitrate changes. |
| 9. Monitor switch | Live switching, new geometry and recovery. |
| 10. Idle and images | Capture suspension, resume, image clipboard delivery and echo suppression. |

Suite 10 feeds the received image back through the Host clipboard notification
path and checks the live stream for echoes. The final summary lists the scope
of the run. It uses synthetic capture, injected input and an in-memory clipboard.
Physical display switching, input devices, the OS clipboard and external networks
remain untested.

The idle observation starts when the synthetic desktop freezes. Each outstanding
warmup frame may arrive once without counting as fresh video. Cursor-only updates
must still arrive during the 550 ms observation window.

The input check compares the full recording **after Host shutdown** against
200 moves and 50 key, button and wheel events. Extra, missing, reordered or
mistargeted events fail the check. This uses reliable input and a recording
injector. Test real desktop injection and datagram reordering separately.

## Logs and live diagnostics

The global `--log-level` and `--log-dir` options control logging. The default
`<config_dir>/logs` holds rotating `localdesk-*.log` files and `telemetry-*.jsonl`.
Unix permissions are `0700` for the directory and `0600` for log files.
Credentials are redacted in diagnostics. Check for identifiable peers and paths
before sharing a log.

Start the Viewer with `--osd` or toggle the overlay with `Ctrl+Shift+I`
(`I` in view-only mode). It shows a two-second sliding window and a drop summary
of the form `+{recent}/{total} (gap {gap})`. A burst can be visible here even
when session percentiles are low.

Telemetry records arrive at five-second intervals and at `session_end`.
Check the session ID and role before joining records. Encoder and decoder
names follow active backends through fallback. Width and height follow resizes.
The `session_stats` buffer holds up to 36,000 samples. Check `stats_samples`
and `stats_truncated` before treating the summary as a whole-session distribution.

- Compare `decode_queue` with `decode_exec` to distinguish time waiting for a
  decoder from time spent decoding. Check presentation separately.
- `active_jitter_ms` measures variation between successive frame intervals
  during motion using a 100 ms activity gap threshold. Long idle gaps break
  the sequence. By default, `check-telemetry` checks the worst active five-second
  window to catch bursts that a session P95 can hide.
- Trace consecutive capture, send, receive and presentation intervals to locate
  the first stage that stalls. Jitter alone cannot identify the cause. Clock
  offset uses minimum-RTT Ping/Pong samples across peers.

For per-frame detail, set `LOCALDESK_DECODE_PROFILE` to a fresh writable JSONL
path before running `viewer` or `verify`. The profiler appends microsecond timings.
Viewer also measures texture updates, drawing (`draw_surface_us` and
`fence_create_us`), receive-to-present time and overwritten frames.
Exit normally to flush buffered output. Leave the variable empty or unset to disable it.

```bash
LOCALDESK_DECODE_PROFILE="$PWD/decode-run-01.jsonl" localdesk viewer msi --osd
```

## Check a real session

```bash
localdesk check-telemetry --role viewer
localdesk check-telemetry --file run.jsonl --role host --last-intervals 3
localdesk check-telemetry --file run.jsonl --session-id 42 --peer 192.168.1.5
```

The checker uses the newest nonempty telemetry file unless given `--file`.
Filter by `--role` (`host` or `viewer`), numeric `--session-id` or `--peer`
substring. It selects the latest matching session. Malformed JSONL lines fail
the check unless you pass `--allow-malformed`.

For a completed session, the default latency and jitter checks include both
`session_end` and the worst active five-second window. The checker also inspects
active intervals for hardware fallback and missing samples. It rejects a window
that reports zero active jitter samples when its frame count and duration imply
at least one gap of 100 ms or less. `--allow-sw` permits software codecs.

`--last-intervals N` limits evaluation to the last N five-second windows and
reports worst active-window latency and jitter. If there are no interval records,
the checker can fall back to a session summary. Idle windows alone establish
neither a hardware failure nor a jitter failure. A selection with no frames
cannot pass. Older records without activity metrics use raw inter-frame jitter.

| Option | Default | Meaning |
| --- | --- | --- |
| `--min-frames` | 30 | Minimum active frames |
| `--min-duration-secs` | 0 | Minimum evaluated duration in seconds |
| `--max-encode-p95-ms` | 12 | Encode P95 in ms |
| `--max-total-p95-ms` | 25 | Viewer total P95 in ms |
| `--max-total-p99-ms` | 40 | Viewer total P99 in ms |
| `--max-present-p95-ms` | 8 | SDL Viewer presentation P95 in ms |
| `--max-jitter-p95-ms` | 15 | Jitter P95 in ms |
| `--max-dropped-frames` | 0 | Dropped frames |
| `--max-loss-rate-pct` | 0.5 | QUIC packet loss in percent |

Also inspect codec errors and the reported hardware paths. A passing average
can hide a brief software fallback in an active interval.

## Attribute a bottleneck

```bash
localdesk analyze-telemetry --file run.jsonl --role viewer --session-id 42
localdesk analyze-telemetry --file candidate.jsonl --compare baseline.jsonl --fail-on-regression
localdesk analyze-telemetry --file run.jsonl --role viewer --json
```

`analyze-telemetry` reports median encode, network, decode, present and total
latencies, jitter, bitrate, RTT and loss. It reports the first matching
bottleneck with evidence. Read `network_queue` and `bitrate_abuse` as Viewer
diagnostics, then check `decode`, `encode`, `render` or `mixed` against the
affected windows.

In comparison mode `--file` is the candidate and `--compare` is the baseline.
The noise threshold uses the larger of 1.4826 times the baseline median absolute
deviation (MAD) and 5% of the absolute baseline. Without a usable positive MAD
it uses 5% of the larger of one and the absolute baseline. Small differences
are `within_noise`. `--fail-on-regression` fails the comparison on regressions
beyond the noise floor. `--json` writes a single JSON document to stdout.

## Unified benchmarks

Use the isolated build above for `bench local`, `bench remote` and `bench compare`.
Record the **Git revision and binary SHA-256 for both Host and Viewer** per run.
Some historical test builds share a version string. Retain the display mode,
driver versions, encoder choice and workload with each report.

### Local A/B test

Run the baseline command with the baseline build. Switch to the candidate binary
on the same machine and repeat with identical settings. The suite repeats QUIC
loopback tests of quality, latency, jitter and recovery. It excludes real desktop
capture and physical display response.

```bash
# Baseline build
localdesk bench local --width 2560 --height 1440 --rounds 3 --require-hw --out baseline.json
# Candidate build
localdesk bench local --width 2560 --height 1440 --rounds 3 --require-hw --out candidate.json
localdesk bench compare baseline.json candidate.json --fail-on-regression --json > comparison.json
```

### Live remote test

**This test moves the remote pointer and takes over an active Host session.**
Use a paired alias such as `msi` or a Host IP and port. For color response and
60 Hz animation, run [win-bench-stimulus.ps1](../scripts/win-bench-stimulus.ps1)
on the Windows interactive desktop. It covers the primary display. Capture that
display and press Esc to exit the stimulus.

Both `bench remote` and `bench-remote` accept `--token-stdin` to read a pairing
token from standard input. This option is mutually exclusive with `--token`.

```bash
localdesk bench remote msi --rounds 3 --duration-secs 10 --cursor-probes 60 --mtp-probes 30 --out remote.json
# Alternative single-session measurement
localdesk bench-remote msi --duration-secs 10 --cursor-probes 60 --mtp-probes 30 --json
```

Each round measures cursor round trips, then color response, then frame pacing.
`--duration-secs` controls only pacing. `--headless` skips SDL presentation.
The color probe measures software response to a pointer move. It cannot measure
physical panel latency. The pacing phase still moves the pointer with both probes
disabled and does not sample the center pixel.

### Remote sample coverage

Every enabled probe in `bench remote` needs at least one valid sample and
P50, P95 and P99 for **each requested round**. Partial timeouts are recorded.
A missing round or zero valid samples in any round fails coverage.

| Probe | Valid sample | Disable with | Gate |
| --- | --- | --- | --- |
| Cursor round trip | A new position report matches both target coordinates within tolerance. | `--cursor-probes 0` | `cursor_rtt.coverage` |
| Color response | The expected color appears on a frame captured after the move, beyond clock uncertainty. | `--mtp-probes 0` | `mtp.coverage` |

Under `rounds[].report` inspect `cursor_rtt.count` and `motion_to_photon.count`.
A summary with no samples is `null`. Check `cursor_timeouts`, `mtp_timeouts`
and `mtp_skipped_reason`. If the center patch was missing, verify the stimulus
is visible on the captured monitor.

The color probe pairs clock offset with half the RTT of the same ping. It skips
measurement without a clock sample. A failed pixel read raises an error.
The probe waits up to 600 ms for a hit and checks subsequent frames until
120 ms **from the request**, so late hits can leave no follow-up time.

| `mtp_observations` field | Interpretation |
| --- | --- |
| `unchanged` | A later capture confirmed the expected color without an unexpected change. |
| `changed` | A later capture had an unexpected color, even if the target color returned. |
| `no_followup` | The initial hit had no newer capture to confirm stability. |
| `uncertain_timeouts` | A matching frame had ambiguous capture timing and the probe timed out. |

`mtp.followup` runs only when at least one later observation exists and fails on
any unexpected change. A static desktop can send a single frame that establishes
response time without establishing continued color stability.

A replayed cached keyframe gets a fresh sequence number but keeps its original
`capture_us`. It cannot demonstrate a new capture. After resume, its capture-to-encode
and total latency include time in cache. Older Hosts can refresh that timestamp,
so use current peers for this check.

### Reports and automation

- Both unified suites store build metadata, round results, CPU, memory and available
  GPU metrics. Optional `bench remote --host-ssh <alias>` sampling uses a separate
  SSH alias with a non-interactive Linux or WSL shell. The LocalDesk alias is independent.
  When sampling is enabled, a missing Host sample in any round fails `host_ssh.coverage`.
- `--json` emits one JSON document on stdout. Console diagnostics go to stderr.
  `--out FILE` also saves a unified local or remote report. Used alone it keeps the
  text summary. Check exit status even when a report exists.
- Compare unified reports from the same suite. Single-session `bench-remote` JSON
  is ineligible. `bench compare` rechecks probe coverage in both reports, including
  schema 1 reports. For `quality.ssim_luma`, a drop of at least 0.002 in absolute
  value counts as a regression.
- Incompatible display modes, resolutions, chroma formats, codecs or probe settings
  set `comparison_complete` to `false` and cause `--fail-on-regression` to fail.
- `candidate_gates_passed` describes the candidate's checks. `comparison_complete`
  can be false for missing rounds or absent candidate metrics needed to evaluate
  the baseline. Inspect both even with `regressed_count` equal to zero.
  `--fail-on-regression` fails on regression, failed candidate checks or incomplete comparison.

The [1440p frame pacing investigation](archive/FRAME_PACING_1_10.md) covers local
GPU load, Windows desktop timing and Wi-Fi scans. It leaves intermittent stalls
and the two-hour color stability check open. See also the [archive notes](archive/LOCALDESK_NATIVE_RESULT.md).
