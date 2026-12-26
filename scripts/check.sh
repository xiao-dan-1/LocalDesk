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

default_slot="/var/tmp/localdesk-check-slot-$(id -u)"
slot_dir=${LOCALDESK_CHECK_SLOT_DIR-$default_slot}
slot_lock="${slot_dir}.lock"
is_safe_slot_dir() {
  local parent=${slot_dir%/*}
  [[ -n $slot_dir && $slot_dir != *..* && ! -L $slot_dir && ! -L $slot_lock ]] || return 1
  [[ $slot_dir =~ ^/var/tmp/localdesk-check-slot-[0-9A-Za-z._-]+$ ||
     $slot_dir =~ ^/var/tmp/localdesk-script-tests\.[0-9A-Za-z]+/slot(-[0-9A-Za-z._-]+)?$ ]] || return 1
  [[ ! -L $parent && ( $parent == /var/tmp || -O $parent ) &&
     ( ! -e $slot_dir || ( -d $slot_dir && -O $slot_dir ) ) &&
     ( ! -e $slot_lock || ( -f $slot_lock && -O $slot_lock ) ) ]]
}
refuse_slot() {
  echo "ERROR: refusing unsafe LOCALDESK_CHECK_SLOT_DIR=$slot_dir" >&2
  exit 2
}
is_safe_slot_dir || refuse_slot

# Keep the lock inode outside the disposable tree. Never unlink it on exit.
use_canonical_slot=0
if command -v flock >/dev/null; then
  exec 9>>"$slot_lock"
  [[ ! -L $slot_lock && $slot_lock -ef /proc/self/fd/9 ]] || refuse_slot
  if flock -n 9; then
    use_canonical_slot=1
  else
    exec 9>&-
  fi
fi

wipe_work() {
  if [[ -d $work && ! -L $work ]]; then
    chmod -R u+rwX -- "$work" 2>/dev/null || true
    rm -rf -- "$work"
  fi
}
cleanup_work() {
  if (( use_canonical_slot )); then
    wipe_work
    exec 9>&-
  elif [[ $work == /var/tmp/localdesk-check.* ]]; then
    wipe_work
  fi
}
if (( use_canonical_slot )); then
  work="$slot_dir"
  is_safe_slot_dir || refuse_slot
  wipe_work
  mkdir -m 0700 -- "$work"
  echo "Isolated check directory: $work (canonical slot)"
else
  work=$(mktemp -d /var/tmp/localdesk-check.XXXXXXXX)
  if [[ $(basename -- "${RUSTC_WRAPPER:-}") == sccache || ${LOCALDESK_SCCACHE_MANAGED:-0} == 1 ]]; then
    unset RUSTC_WRAPPER LOCALDESK_SCCACHE_MANAGED
  fi
  echo "Canonical slot busy ($slot_dir); falling back to random isolated directory: $work (sccache disabled)"
fi
sccache_enabled=0
print_sccache_stats() {
  if (( sccache_enabled )); then
    echo "[sccache stats]"
    TMPDIR="$host_tmpdir" "$sccache_bin" --show-stats 9>&- || true
  fi
}
trap 'print_sccache_stats; cleanup_work' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
host_tmpdir=${TMPDIR:-/tmp}
export TMPDIR="$work/tmp"
export CARGO_TARGET_DIR="$work/target"
export LOCALDESK_WIN64_OUT_DIR="$work/win64"
mkdir -p -- "$TMPDIR"

# Encoded flags take precedence over RUSTFLAGS. Keep libtest's default concurrency.
unset CARGO_ENCODED_RUSTFLAGS RUST_TEST_THREADS
export CARGO_INCREMENTAL=0
export RUSTFLAGS="${RUSTFLAGS:-} -D warnings"

# Fail before compiling the workspace if the mandatory lint gate is unavailable.
if ! cargo clippy --version; then
  echo "ERROR: cargo clippy is required. Run rustup component add clippy." >&2
  exit 1
fi

if (( use_canonical_slot )) && [[ ${LOCALDESK_NO_SCCACHE:-0} != 1 && -z ${RUSTC_WRAPPER+x} ]]; then
  if sccache_bin=$(command -v sccache 2>/dev/null); then
    export SCCACHE_DIR="${SCCACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/localdesk-sccache}"
    export SCCACHE_CACHE_SIZE="${SCCACHE_CACHE_SIZE:-2G}"
    if [[ -z ${SCCACHE_SERVER_UDS:-} && -z ${SCCACHE_SERVER_PORT:-} ]]; then
      uds_base=${XDG_RUNTIME_DIR:-/tmp}
      if [[ ! -d $uds_base || ! -w $uds_base || $(printf '%s' "$uds_base" | wc -c) -gt 40 ]]; then
        uds_base=/tmp
      fi
      sccache_dir_hash=$(printf '%s' "$SCCACHE_DIR" | sha256sum | cut -c1-12)
      export SCCACHE_SERVER_UDS="${uds_base%/}/localdesk-sccache-$(id -u)-${sccache_dir_hash}.sock"
    fi
    # The daemon must outlive this TMPDIR without keeping the slot locked.
    uds_listening() {
      local sock=$1
      [[ -S $sock ]] || return 1
      python3 - "$sock" <<'PY'
import socket
import sys

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(1.0)
try:
    sock.connect(sys.argv[1])
except OSError:
    raise SystemExit(1)
finally:
    sock.close()
PY
    }
    sccache_ready=0
    if [[ -n ${SCCACHE_SERVER_UDS:-} ]]; then
      if ! uds_listening "$SCCACHE_SERVER_UDS"; then
        TMPDIR="$host_tmpdir" "$sccache_bin" --start-server 9>&- >/dev/null 2>&1 || true
      fi
      if uds_listening "$SCCACHE_SERVER_UDS" && \
         TMPDIR="$host_tmpdir" "$sccache_bin" --show-stats 9>&- >/dev/null 2>&1; then
        sccache_ready=1
      fi
    else
      TMPDIR="$host_tmpdir" "$sccache_bin" --start-server 9>&- >/dev/null 2>&1 || true
      if TMPDIR="$host_tmpdir" "$sccache_bin" --show-stats 9>&- >/dev/null 2>&1; then
        sccache_ready=1
      fi
    fi
    if (( sccache_ready )); then
      export RUSTC_WRAPPER="$sccache_bin"
      export LOCALDESK_SCCACHE_MANAGED=1
      sccache_enabled=1
      endpoint="port=${SCCACHE_SERVER_PORT:-}"
      if [[ -n ${SCCACHE_SERVER_UDS:-} ]]; then endpoint="uds=$SCCACHE_SERVER_UDS"; fi
      echo "sccache enabled: $sccache_bin (SCCACHE_DIR=$SCCACHE_DIR, size=$SCCACHE_CACHE_SIZE, $endpoint)"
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
