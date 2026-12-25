#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
source "$ROOT/scripts/lib/check-gates.sh"

usage() {
  echo "Usage: $0 [--no-hw | --hw-full]"
  echo "Default: verify 1080p hardware. --no-hw skips hardware gates."
  echo "--hw-full adds 1440p verification, CUDA-GL scaling quality and async rendering,"
  echo "  native NVENC bitrate, VFR idle-to-burst bounds, resize/CUDA reuse and software fallback without CUDA."
}
if (( $# > 1 )); then usage >&2; exit 2; fi
case "${1:-}" in
  "") hw=default ;;
  --no-hw) hw=skip ;;
  --hw-full) hw=full ;;
  -h|--help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

echo "[check 1/9] git diff --check"
git diff --check
git diff --cached --check

# Always override caller paths, including TMPDIR used by rustc and the linker.
work=$(mktemp -d /var/tmp/localdesk-check.XXXXXXXX)
cleanup_work() {
  if [[ -n ${work:-} && "$work" == /var/tmp/localdesk-check.* && -d "$work" ]]; then
    chmod -R u+w -- "$work" 2>/dev/null || true
    rm -rf -- "$work"
  fi
}
sccache_enabled=0
print_sccache_stats() {
  if (( sccache_enabled )); then
    echo "[sccache stats]"
    SCCACHE_DIR="$SCCACHE_DIR" "$sccache_bin" --show-stats || true
  fi
}
trap 'print_sccache_stats; cleanup_work' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
host_tmpdir=${TMPDIR:-/tmp}
export TMPDIR="$work/tmp"
export CARGO_TARGET_DIR="$work/target"
export LOCALDESK_WIN64_OUT_DIR="$work/win64"
mkdir "$TMPDIR"
echo "Isolated check directory: $work"

# Encoded flags take precedence over RUSTFLAGS. Keep libtest's default concurrency.
unset CARGO_ENCODED_RUSTFLAGS RUST_TEST_THREADS
export CARGO_INCREMENTAL=0
export RUSTFLAGS="${RUSTFLAGS:-} -D warnings"

# Fail before compiling the workspace if the mandatory lint gate is unavailable.
if ! cargo clippy --version; then
  echo "ERROR: cargo clippy is required. Run rustup component add clippy." >&2
  exit 1
fi

if [[ ${LOCALDESK_NO_SCCACHE:-0} != 1 && -z ${RUSTC_WRAPPER+x} ]]; then
  if sccache_bin=$(command -v sccache 2>/dev/null); then
    export SCCACHE_DIR="${SCCACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/localdesk-sccache}"
    export SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-3G}"
    TMPDIR="$host_tmpdir" SCCACHE_DIR="$SCCACHE_DIR" \
      SCCACHE_CACHE_SIZE="$SCCACHE_CACHE_SIZE" "$sccache_bin" --start-server >/dev/null 2>&1 || true
    if TMPDIR="$host_tmpdir" "$sccache_bin" --show-stats >/dev/null 2>&1; then
      export RUSTC_WRAPPER="$sccache_bin"
      sccache_enabled=1
      echo "sccache enabled: $sccache_bin (SCCACHE_DIR=$SCCACHE_DIR, size=$SCCACHE_CACHE_SIZE)"
    else
      echo "WARNING: sccache is unavailable, continuing with rustc" >&2
    fi
  fi
fi

echo "[check 2/9] tracked Markdown links and heading anchors"
python3 "$ROOT/scripts/lib/check-markdown.py"

echo "[check 3/9] cargo test --locked --offline --workspace"
run_checked_tests workspace --locked --offline --workspace

echo "[check 4/9] Linux release"
cargo build --release --locked --offline

echo "[check 5/9] Windows x64 workspace --tests and release bundle"
./scripts/build-win64.sh --check-tests

echo "[check 6/9] Windows driver imports and bundled DLLs"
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

echo "[check 7/9] cargo clippy (Linux and Windows x64)"
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
./scripts/build-win64.sh --clippy-only

echo "[check 8/9] isolated script gates"
./scripts/tests/isolated-gates.sh

run_gpu_test() {
  local test=$1
  shift
  run_checked_tests "${test##*::}" --release --locked --offline "$@" \
    "$test" -- --exact --ignored --nocapture
}

run_cuda_gl_test() {
  # The test binary bypasses main's PRIME selection on hybrid laptops.
  __NV_PRIME_RENDER_OFFLOAD=1 __GLX_VENDOR_LIBRARY_NAME=nvidia \
    run_gpu_test "cuda_gl::tests::$1" -p localdesk-app --bin localdesk
}

echo "[check 9/9] hardware verification ($hw)"
if [[ $hw == skip ]]; then
  echo "SKIP: hardware gates disabled by --no-hw"
else
  if [[ $hw == full ]]; then
    # Measure scaling before any other hardware workloads can boost the GPU clock.
    run_cuda_gl_test cuda_gl_scaling_quality_hardware
  fi
  verify_hw 1920 1080
  if [[ $hw == full ]]; then
    verify_hw 2560 1440
    run_gpu_test tests::native_hardware -p localdesk-media --lib
    run_gpu_test tests::native_vfr_idle_burst_bounded -p localdesk-media --lib
    run_gpu_test native_nvenc::tests::native_resize_reuses_cuda_and_fallback_releases_it \
      -p localdesk-media --lib
    CUDA_VISIBLE_DEVICES=-1 run_gpu_test tests::auto_without_cuda_uses_software -p localdesk-media --lib
    run_cuda_gl_test cuda_gl_async_hardware
  fi
fi
