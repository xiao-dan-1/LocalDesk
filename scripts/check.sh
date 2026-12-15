#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

export RUSTFLAGS="-D warnings ${RUSTFLAGS:-}"

echo "[check 1/5] cargo test --locked --offline --workspace"
cargo test --locked --offline --workspace

echo "[check 2/5] cargo build --release --locked --offline"
cargo build --release --locked --offline

echo "[check 3/5] ./scripts/build-win64.sh"
./scripts/build-win64.sh

echo "[check 4/5] cargo clippy (if installed)"
if cargo clippy --version >/dev/null 2>&1; then
  cargo clippy --workspace --all-targets --locked --offline -- -D warnings
else
  echo "NOTE: cargo-clippy is not installed in the active Rust toolchain; skipping clippy check."
fi

echo "[check 5/5] verify --require-hw"
VERIFY_LOG_DIR="${TMPDIR:-/tmp}/ld-check-verify"
mkdir -p "$VERIFY_LOG_DIR"
./target/release/localdesk --log-dir "$VERIFY_LOG_DIR" verify --require-hw
