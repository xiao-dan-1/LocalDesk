#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
source "$ROOT/scripts/lib/check-gates.sh"

usage() {
  echo "Usage: $0 [--no-hw | --hw-full] [--no-android]"
  echo "Default: verify 1080p hardware. --no-hw skips hardware gates."
  echo "--hw-full adds 1440p verification, CUDA-GL scaling quality and async rendering,"
  echo "  native NVENC bitrate, VFR idle-to-burst bounds, resize/CUDA reuse and software fallback without CUDA."
  echo "--no-android skips Android unit, lint and E2E gates."
}
hw=default
android=run
for arg in "$@"; do
  case "$arg" in
    --no-hw) [[ $hw == default ]] || { usage >&2; exit 2; }; hw=skip ;;
    --hw-full) [[ $hw == default ]] || { usage >&2; exit 2; }; hw=full ;;
    --no-android) android=skip ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

if [[ $android == run ]]; then
  jdk=${JAVA_HOME:-$HOME/.local/opt/jdk-17}
  sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Android/Sdk}}
  if [[ ! -x "$jdk/bin/java" || ! -x "$jdk/bin/javac" ]] ||
     ! "$jdk/bin/javac" -version 2>&1 | grep -Eq '^javac 17([.]|$)'; then
    echo "ERROR: JDK 17 is required. Set JAVA_HOME." >&2
    exit 1
  fi
  if [[ ! -d "$sdk/platforms/android-35" || ! -d "$sdk/ndk/27.1.12297006" ]]; then
    echo "ERROR: Android SDK is required (API 35, NDK 27.1.12297006). Set ANDROID_HOME or ANDROID_SDK_ROOT." >&2
    exit 1
  fi
fi

echo "[check 1/10] git diff --check"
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

echo "[check 2/10] tracked Markdown links and heading anchors"
python3 "$ROOT/scripts/lib/check-markdown.py"

echo "[check 3/10] cargo test --locked --offline --workspace"
run_checked_tests workspace --locked --offline --workspace

echo "[check 4/10] Linux release"
cargo build --release --locked --offline
desktop="$CARGO_TARGET_DIR/release/localdesk-desktop"
if [[ ! -x "$desktop" ]] || ! LC_ALL=C ldd "$desktop" > "$work/desktop.ldd" || [[ ! -s "$work/desktop.ldd" ]]; then
  echo "ERROR: missing desktop executable or ldd output" >&2
  exit 1
fi
if grep -Ei 'lib(SDL2|gtk|webkit|GLX_nvidia|cuda)|not found' "$work/desktop.ldd" >&2; then
  echo "ERROR: forbidden desktop linkage or unresolved library" >&2
  exit 1
fi
echo "PASS: desktop ELF dependencies"

echo "[check 5/10] Windows x64 workspace --tests and release bundle"
./scripts/build-win64.sh --check-tests

echo "[check 6/10] Windows driver imports and bundled DLLs"
bundle="$LOCALDESK_WIN64_OUT_DIR"
for exe in localdesk localdesk-desktop; do
  LC_ALL=C x86_64-w64-mingw32-objdump -p "$bundle/$exe.exe" > "$work/$exe.pe"
  awk '/DLL Name:/ { print tolower($3) }' "$work/$exe.pe" > "$work/$exe.imports"
  if [[ ! -s "$work/$exe.imports" ]]; then
    echo "ERROR: No PE imports found for $exe" >&2
    exit 1
  fi
  if grep -Ex 'nvcuda\.dll|nvencodeapi64\.dll' "$work/$exe.imports" >&2; then
    echo "ERROR: NVIDIA driver DLLs must be loaded dynamically ($exe)" >&2
    exit 1
  fi
done
if ! grep -Eq '^Subsystem[[:space:]]+00000002([[:space:]]|$)' "$work/localdesk-desktop.pe"; then
  echo "ERROR: expected Windows GUI subsystem for localdesk-desktop" >&2
  exit 1
fi
cat "$work"/localdesk{,-desktop}.imports > "$work/imports"
echo "PASS: desktop Windows GUI subsystem 00000002"
python3 "$ROOT/scripts/lib/check-win64-rsrc.py" "$bundle/localdesk-desktop.exe"

# Compare the actual bundle, including extra runtime DLLs pulled in by MinGW.
printf '%s\n' SDL2.dll avcodec-62.dll avdevice-62.dll avfilter-11.dll \
  avformat-62.dll avutil-60.dll swresample-6.dll swscale-9.dll > "$work/expected"
find "$bundle" -iname '*.dll' -printf '%P\n' | LC_ALL=C sort > "$work/actual"
diff -u "$work/expected" "$work/actual"
echo "PASS: $(sort -u "$work/imports" | wc -l) distinct imports, no static NVIDIA drivers, 8/8 bundled DLLs"

echo "[check 7/10] cargo clippy (Linux and Windows x64)"
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo clippy --locked --offline -p localdesk-cli --no-default-features --all-targets -- -D warnings
cargo clippy --locked --offline -p localdesk-ffi --features cli --bin uniffi-bindgen -- -D warnings
./scripts/build-win64.sh --clippy-only

echo "[check 8/10] isolated script gates"
SDL_VIDEODRIVER=dummy run_checked_tests toolbar_sdl_software_readback --locked --offline \
  -p localdesk-app --bin localdesk viewer::display::toolbar_sdl_software_readback -- --exact --ignored --nocapture
./scripts/tests/isolated-gates.sh

echo "[check 9/10] Android gates"
status_before_android=$(git status --porcelain)
if [[ $android == skip ]]; then
  echo "SKIP: android gates disabled by --no-android"
else
  export JAVA_HOME="$jdk" ANDROID_HOME="$sdk" ANDROID_SDK_ROOT="$sdk"
  # Both rustFfi and Test opt out of up-to-date reuse. Require fresh reports
  # even if a wrapper exits successfully without running the test task.
  touch "$work/android-start"
  export LOCALDESK_ANDROID_TARGET_DIR="$work/android-target"
  require_hw=true
  if [[ $hw == skip ]]; then require_hw=false; fi
  android_start=$SECONDS
  (cd android && ./gradlew --offline --no-daemon :app:testDebugUnitTest :app:lintDebug :app:assembleDebug \
    -Dlocaldesk.e2e.requireHw="$require_hw" \
    -Dlocaldesk.e2e.required=true \
    -Dlocaldesk.e2e.hostBin="$CARGO_TARGET_DIR/release/localdesk")
  echo "Android elapsed=$((SECONDS - android_start))s"
  python3 - "$ROOT/android/app/build/test-results/testDebugUnitTest" "$work/android-start" <<'PYXML'
import glob
import os
import sys
import xml.etree.ElementTree as ET
paths = glob.glob(os.path.join(sys.argv[1], "TEST-*.xml"))
if not paths:
    raise SystemExit("ERROR: Android JUnit XML is missing")
tests = failures = errors = skipped = 0
live = False
for path in paths:
    if os.stat(path).st_mtime_ns < os.stat(sys.argv[2]).st_mtime_ns:
        raise SystemExit(f"ERROR: stale Android JUnit XML {path}")
    root = ET.parse(path).getroot()
    cases = root.findall("testcase")
    if not cases or len(cases) != int(root.attrib["tests"]):
        raise SystemExit(f"ERROR: Android JUnit tests={root.attrib['tests']} invalid case count {path}")
    if any(case.find(tag) is not None for case in cases for tag in ("skipped", "failure", "error")):
        raise SystemExit(f"ERROR: skipped or failed Android testcase {path}")
    live |= root.get("name", "").endswith(".LiveHostJnaE2eTest") and any(
        case.get("name") == "liveNvenc" for case in cases)
    tests += int(root.attrib["tests"])
    failures += int(root.attrib.get("failures", 0))
    errors += int(root.attrib.get("errors", 0))
    skipped += int(root.attrib.get("skipped", 0))
if tests < 112 or failures or errors or skipped:
    raise SystemExit(f"ERROR: Android JUnit tests={tests} failures={failures} errors={errors} skipped={skipped}")
if not live:
    raise SystemExit("ERROR: Android live Host JNA E2E missing")
print(f"PASS: android passed={tests} skipped={skipped} failures={failures} errors={errors}")
PYXML
  PATH="$JAVA_HOME/bin:$PATH" ./android/verify-apk-16kb.sh android/app/build/outputs/apk/debug/app-debug.apk
  [[ "$(git status --porcelain)" == "$status_before_android" ]] || {
    echo "ERROR: Android gates left tracked or untracked changes" >&2
    git status --short >&2
    exit 1
  }
fi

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

echo "[check 10/10] hardware verification ($hw)"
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
