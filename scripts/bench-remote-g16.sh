#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$ROOT/scripts/lib/g16-stimulus.sh"
BIN="${LOCALDESK_BIN:-${CARGO_TARGET_DIR:-$ROOT/target}/release/localdesk}"
TARGET_ADDR="${1:-10.100.50.102:9443}"
DURATION_SECS="${DURATION_SECS:-10}"
CURSOR_PROBES="${CURSOR_PROBES:-60}"
MTP_PROBES="${MTP_PROBES:-30}"

STIM_TIMEOUT=120
start_stimulus

echo "Running bench-remote in SDL display mode (SDL_VIDEODRIVER=${SDL_VIDEODRIVER:-default})..."
"$BIN" bench-remote "$TARGET_ADDR" \
  --duration-secs "$DURATION_SECS" \
  --cursor-probes "$CURSOR_PROBES" \
  --mtp-probes "$MTP_PROBES"

echo "Running bench-remote in headless isolation mode..."
"$BIN" bench-remote "$TARGET_ADDR" \
  --headless \
  --duration-secs "$DURATION_SECS" \
  --cursor-probes "$CURSOR_PROBES" \
  --mtp-probes "$MTP_PROBES"
