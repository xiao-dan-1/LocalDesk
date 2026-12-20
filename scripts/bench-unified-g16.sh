#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$ROOT/scripts/lib/g16-stimulus.sh"
BIN="${LOCALDESK_BIN:-${CARGO_TARGET_DIR:-$ROOT/target}/release/localdesk}"
TARGET_ADDR="${1:-10.100.50.102:9443}"
ROUNDS="${ROUNDS:-3}"
DURATION_SECS="${DURATION_SECS:-10}"
CURSOR_PROBES="${CURSOR_PROBES:-60}"
MTP_PROBES="${MTP_PROBES:-30}"
STIM_TIMEOUT="$((ROUNDS * (DURATION_SECS + 45) + 60))"

start_stimulus
OUT_JSON="${2:-/var/tmp/localdesk-bench-remote-$RUN_ID.json}"

echo "Running unified bench remote ($ROUNDS rounds x ${DURATION_SECS}s) -> $OUT_JSON..."
"$BIN" bench remote "$TARGET_ADDR" \
  --rounds "$ROUNDS" \
  --duration-secs "$DURATION_SECS" \
  --cursor-probes "$CURSOR_PROBES" \
  --mtp-probes "$MTP_PROBES" \
  --host-ssh g16 \
  --require-hw \
  --out "$OUT_JSON"
