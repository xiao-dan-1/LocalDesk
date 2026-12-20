#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

usage() {
  echo "Usage: $0 [--no-hw | --hw-full]"
  echo "Default: verify 1080p hardware. --no-hw skips hardware gates."
  echo "--hw-full adds 1440p verification and native NVENC bitrate tests."
}
if (( $# > 1 )); then usage >&2; exit 2; fi
case "${1:-}" in
  "") hw=default ;;
  --no-hw) hw=skip ;;
  --hw-full) hw=full ;;
  -h|--help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

echo "[check 1/7] git diff --check"
git diff --check
git diff --cached --check

# Always override caller paths, including TMPDIR used by rustc and the linker.
work=$(mktemp -d /var/tmp/localdesk-check.XXXXXXXX)
trap 'rm -r -- "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export TMPDIR="$work/tmp"
export CARGO_TARGET_DIR="$work/target"
export LOCALDESK_WIN64_OUT_DIR="$work/win64"
mkdir "$TMPDIR"
echo "Isolated check directory: $work"

# Encoded flags take precedence over RUSTFLAGS. Keep libtest's default concurrency.
unset CARGO_ENCODED_RUSTFLAGS RUST_TEST_THREADS
export RUSTFLAGS="${RUSTFLAGS:-} -D warnings"

echo "[check 2/7] cargo test --locked --offline --workspace"
cargo test --locked --offline --workspace

echo "[check 3/7] Linux release"
cargo build --release --locked --offline

echo "[check 4/7] Windows x64 workspace --tests and release bundle"
./scripts/build-win64.sh --check-tests

echo "[check 5/7] Windows driver imports and bundled DLLs"
bundle="$LOCALDESK_WIN64_OUT_DIR"
LC_ALL=C x86_64-w64-mingw32-objdump -p "$bundle/localdesk.exe" > "$work/pe.txt"
awk '/DLL Name:/ { print tolower($3) }' "$work/pe.txt" > "$work/imports"
if [[ ! -s "$work/imports" ]]; then
  echo "ERROR: No PE imports found" >&2
  exit 1
fi
if grep -Ex 'nvcuda\.dll|nvencodeapi64\.dll' "$work/imports" >&2; then
  echo "ERROR: NVIDIA driver DLLs must be loaded dynamically" >&2
  exit 1
fi

# Compare the actual bundle, including extra runtime DLLs pulled in by MinGW.
printf '%s\n' SDL2.dll avcodec-62.dll avdevice-62.dll avfilter-11.dll \
  avformat-62.dll avutil-60.dll swresample-6.dll swscale-9.dll > "$work/expected"
find "$bundle" -iname '*.dll' -printf '%P\n' | LC_ALL=C sort > "$work/actual"
diff -u "$work/expected" "$work/actual"
echo "PASS: $(sort -u "$work/imports" | wc -l) distinct imports, no static NVIDIA drivers, 8/8 bundled DLLs"

echo "[check 6/7] cargo clippy (if installed)"
if cargo clippy --version >/dev/null 2>&1; then
  cargo clippy --workspace --all-targets --locked --offline -- -D warnings
else
  echo "SKIP: cargo-clippy is not installed in the active Rust toolchain"
fi

echo "[check 7/7] hardware verification ($hw)"
verify_hw() {
  echo "verify ${1}x${2} --require-hw"
  XDG_CONFIG_HOME="$work/config" "$CARGO_TARGET_DIR/release/localdesk" \
    --log-dir "$work/verify-$2" verify --width "$1" --height "$2" --require-hw
}
if [[ $hw == skip ]]; then
  echo "SKIP: hardware gates disabled by --no-hw"
else
  verify_hw 1920 1080
  if [[ $hw == full ]]; then
    verify_hw 2560 1440
    cargo test --release --locked --offline -p localdesk-media --lib \
      tests::native_hardware -- --exact --ignored --nocapture
  fi
fi
