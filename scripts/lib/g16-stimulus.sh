#!/usr/bin/env bash

prepare_bench_display() {
  export DISPLAY="${DISPLAY:-:0}"
  export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-0}"
  export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
  if [[ -z ${XAUTHORITY:-} ]]; then
    local file newest=
    for file in "/run/user/$(id -u)"/.mutter-Xwaylandauth.*; do
      if [[ -f $file && ( -z $newest || $file -nt $newest ) ]]; then newest=$file; fi
    done
    if [[ -n $newest ]]; then export XAUTHORITY="$newest"; fi
  fi
}

# g16 is a WSL SSH endpoint. Let Windows resolve its own TEMP, including spaces.
stimulus_command() {
  local operation=$1 limit=$2 encoded
  encoded=$({
    printf "\$operation = '%s'\n\$taskName = 'LocalDeskBenchStimulus-%s'\n" "$operation" "$RUN_ID"
    printf "\$folder = 'localdesk-bench-stimulus-%s'\n\$timeoutSecs = %s\n" "$RUN_ID" "$STIM_TIMEOUT"
    cat "$ROOT/scripts/lib/g16-stimulus.ps1"
  } | iconv -f UTF-8 -t UTF-16LE | base64 -w0)
  timeout "${limit}s" ssh -o BatchMode=yes g16 \
    "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe -NoProfile -NonInteractive -EncodedCommand $encoded"
}

cleanup_stimulus() {
  local rc=$?
  trap - EXIT
  if ! stimulus_command cleanup 30 </dev/null; then
    echo "ERROR: stimulus cleanup failed for RUN_ID=$RUN_ID" >&2
    if (( rc == 0 )); then rc=1; fi
  fi
  exit "$rc"
}

start_stimulus() {
  local wait_secs=${LOCALDESK_BENCH_READY_TIMEOUT:-30} remaining reply deadline
  if [[ ! -x $BIN ]]; then
    echo "ERROR: $BIN not found or not executable. Build release binary first." >&2
    return 1
  fi
  if [[ ! $STIM_TIMEOUT =~ ^[1-9][0-9]*$ || ! $wait_secs =~ ^[1-9][0-9]*$ ]]; then
    echo "ERROR: invalid stimulus timeout" >&2
    return 1
  fi
  prepare_bench_display
  read -r RUN_ID < /proc/sys/kernel/random/uuid
  readonly RUN_ID
  trap cleanup_stimulus EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  echo "Starting g16 Session 1 stimulus RUN_ID=$RUN_ID"
  base64 -w0 "$ROOT/scripts/win-bench-stimulus.ps1" | stimulus_command start 30

  deadline=$((SECONDS + wait_secs))
  while (( (remaining = deadline - SECONDS) > 0 )); do
    reply=$(stimulus_command status "$remaining" </dev/null) || break
    if [[ ${reply%$'\r'} =~ ^READY[[:space:]]([1-9][0-9]*)$ ]]; then
      echo "Stimulus ready PID=${BASH_REMATCH[1]} RUN_ID=$RUN_ID"
      return 0
    fi
    sleep 0.2
  done
  echo "ERROR: stimulus readiness failed or timed out after ${wait_secs}s (RUN_ID=$RUN_ID)" >&2
  return 1
}
