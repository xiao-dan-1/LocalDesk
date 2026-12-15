#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${LOCALDESK_BIN:-$ROOT/target/release/localdesk}"
TARGET_ADDR="${1:-10.100.50.102:9443}"
OUT_JSON="${2:-$ROOT/dist/bench-remote-g16.json}"
ROUNDS="${ROUNDS:-3}"
DURATION_SECS="${DURATION_SECS:-10}"
CURSOR_PROBES="${CURSOR_PROBES:-60}"
MTP_PROBES="${MTP_PROBES:-30}"
STIM_TIMEOUT="$((ROUNDS * (DURATION_SECS + 45) + 60))"

if [[ ! -x "$BIN" ]]; then
  echo "ERROR: $BIN not found or not executable. Build release binary first." >&2
  exit 1
fi

export DISPLAY="${DISPLAY:-:0}"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-0}"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
if [[ -z "${XAUTHORITY:-}" ]]; then
  XAUTH_CANDIDATE="$(ls -1t "/run/user/$(id -u)"/.mutter-Xwaylandauth.* 2>/dev/null | head -n 1 || true)"
  if [[ -n "$XAUTH_CANDIDATE" ]]; then
    export XAUTHORITY="$XAUTH_CANDIDATE"
  fi
fi

TASK_NAME="LocalDeskBenchStimulus"

cleanup() {
  local clean_b64
  clean_b64="$(printf '%s' "
Stop-ScheduledTask -TaskName '$TASK_NAME' -EA SilentlyContinue
Unregister-ScheduledTask -TaskName '$TASK_NAME' -Confirm:\$false -EA SilentlyContinue
Get-CimInstance Win32_Process -Filter \"Name='powershell.exe'\" -EA SilentlyContinue | Where-Object { \$_.CommandLine -match 'win-bench-stimulus\.ps1' } | ForEach-Object { Stop-Process -Id \$_.ProcessId -Force -EA SilentlyContinue }
" | iconv -f UTF-8 -t UTF-16LE | base64 -w0)"
  ssh -o BatchMode=yes g16 "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe -NoProfile -EncodedCommand $clean_b64" >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "[1/3] Staging Windows Session 1 stimulus script on g16_win..."
ssh -o BatchMode=yes g16 'cat > /mnt/c/Users/xiaodan/localdesk-win64/win-bench-stimulus.ps1' < "$ROOT/scripts/win-bench-stimulus.ps1"

START_B64="$(printf '%s' "
\$UserId = \"\$env:USERDOMAIN\\\$env:USERNAME\"
\$Action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File C:\Users\xiaodan\localdesk-win64\win-bench-stimulus.ps1 -TimeoutSecs $STIM_TIMEOUT'
\$Principal = New-ScheduledTaskPrincipal -UserId \$UserId -LogonType Interactive -RunLevel Limited
\$Settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
Register-ScheduledTask -TaskName '$TASK_NAME' -Action \$Action -Principal \$Principal -Settings \$Settings -Force | Out-Null
Start-ScheduledTask -TaskName '$TASK_NAME'
" | iconv -f UTF-8 -t UTF-16LE | base64 -w0)"

echo "[2/3] Starting stimulus window in g16_win Session 1 (timeout=${STIM_TIMEOUT}s)..."
ssh -o BatchMode=yes g16 "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe -NoProfile -EncodedCommand $START_B64" >/dev/null
sleep 2

echo "[3/3] Running unified bench remote ($ROUNDS rounds x ${DURATION_SECS}s) -> $OUT_JSON..."
"$BIN" bench remote "$TARGET_ADDR" \
  --rounds "$ROUNDS" \
  --duration-secs "$DURATION_SECS" \
  --cursor-probes "$CURSOR_PROBES" \
  --mtp-probes "$MTP_PROBES" \
  --host-ssh g16 \
  --require-hw \
  --out "$OUT_JSON"
