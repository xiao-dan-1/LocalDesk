#!/usr/bin/env bash
# Local-only regression checks. No Windows session, SSH server or GPU is required.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work=$(mktemp -d /var/tmp/localdesk-script-tests.XXXXXXXX)
cleanup_work() {
  if [[ -n ${work:-} && "$work" == /var/tmp/localdesk-script-tests.* && -d "$work" ]]; then
    chmod -R u+w -- "$work" 2>/dev/null || true
    rm -rf -- "$work"
  fi
}
trap cleanup_work EXIT
export TMPDIR="$work/tmp" CARGO_TARGET_DIR="$work/target" MOCK="$work/mock"
mkdir -p "$TMPDIR" "$CARGO_TARGET_DIR/release" "$MOCK/bin" "$MOCK/tasks" "$MOCK/temp"
export LOCALDESK_BIN="$MOCK/bin/localdesk" PATH="$MOCK/bin:$PATH"
export STIMULUS="$ROOT/scripts/win-bench-stimulus.ps1"
export XAUTHORITY="$MOCK/Xauthority"

cat > "$MOCK/bin/ssh" <<'SSH'
#!/usr/bin/env bash
set -euo pipefail
[[ $1 == -o && $2 == BatchMode=yes && $3 == g16 && $4 == *'-EncodedCommand '* ]]
ps=$(printf '%s' "${4##* }" | base64 -d | iconv -f UTF-16LE -t UTF-8)
printf '%s\n' "$ps" >> "$MOCK/commands"
op=$(sed -n "1s/^.*'\\(.*\\)'$/\\1/p" <<<"$ps")
task=$(sed -n "2s/^.*'\\(.*\\)'$/\\1/p" <<<"$ps")
folder=$(sed -n "3s/^.*'\\(.*\\)'$/\\1/p" <<<"$ps")
id=${task#LocalDeskBenchStimulus-}
[[ $id =~ ^[a-f0-9-]{36}$ && $task == LocalDeskBenchStimulus-"$id" ]]
[[ $folder == localdesk-bench-stimulus-"$id" ]]
dir="$MOCK/temp/$folder"
printf '%s %s %s %s\n' "$op" "$id" "$task" "$folder" >> "$MOCK/events"
case "$op" in
  start)
    mkdir "$dir"
    touch "$MOCK/tasks/$task"
    base64 -d > "$dir/stimulus.ps1"
    cmp "$STIMULUS" "$dir/stimulus.ps1"
    if [[ $SCENARIO == ready ]]; then echo 'READY 123 456' > "$dir/ready.txt"; fi
    ;;
  status)
    [[ -e "$MOCK/tasks/$task" && -d $dir ]]
    if [[ -f "$dir/ready.txt" ]]; then
      printf 'READY 123\r\n'
    elif [[ $SCENARIO == delayed ]]; then
      echo 'READY 123 456' > "$dir/ready.txt"
    fi
    ;;
  cleanup)
    rm -f -- "$MOCK/tasks/$task"
    chmod -R u+w -- "$dir" 2>/dev/null || true
    rm -rf -- "$dir"
    ;;
  *) exit 2 ;;
esac
SSH

cat > "$LOCALDESK_BIN" <<'BIN'
#!/usr/bin/env bash
set -euo pipefail
[[ -n $DISPLAY && -n $WAYLAND_DISPLAY && -n $XDG_RUNTIME_DIR ]]
grep -qx 'READY 123 456' "$MOCK"/temp/localdesk-bench-stimulus-*/ready.txt
echo "bench $*" >> "$MOCK/events"
exit "${BENCH_EXIT:-0}"
BIN

cat > "$MOCK/bin/sleep" <<'SLEEP'
#!/usr/bin/env bash
[[ $1 == 0.2 ]] || exit 6
echo poll >> "$MOCK/events"
/bin/sleep "$1"
SLEEP
chmod +x "$MOCK/bin/"*
[[ $(command -v ssh) == "$MOCK/bin/ssh" ]]
touch "$MOCK/tasks/LocalDeskBenchStimulus-unrelated"
mkdir "$MOCK/temp/unrelated"

passed=0
pass_case() {
  ((passed += 1))
  echo "PASS: $1"
}

run_bench_case() {
  local script=$1 scenario=$2 expected=$3 order=$4 rc=0
  : > "$MOCK/events"
  SCENARIO=$scenario LOCALDESK_BENCH_READY_TIMEOUT=2 \
    "$ROOT/scripts/$script" 127.0.0.1:19443 "$work/out.json" > "$work/$scenario.log" 2>&1 || rc=$?
  [[ $rc == "$expected" ]] || { cat "$work/$scenario.log"; return 1; }
  local actions
  actions=$(cut -d' ' -f1 "$MOCK/events" | paste -sd ' ')
  if [[ $scenario == timeout ]]; then
    [[ $actions == 'start status '* && $actions == *' cleanup' && $actions != *bench* ]]
    grep -q 'timed out' "$work/$scenario.log"
  else
    [[ $actions == "$order" ]]
  fi
  [[ $(find "$MOCK/tasks" "$MOCK/temp" -mindepth 1 | wc -l) == 2 ]]
  [[ -e "$MOCK/tasks/LocalDeskBenchStimulus-unrelated" && -d "$MOCK/temp/unrelated" ]]
  head -1 "$MOCK/events" >> "$MOCK/runs"
  pass_case "$scenario rc=$rc [$actions]"
}

run_bench_case bench-remote-g16.sh ready 0 'start status bench bench cleanup'
run_bench_case bench-unified-g16.sh delayed 0 'start status poll status bench cleanup'
run_bench_case bench-remote-g16.sh timeout 1 ''
BENCH_EXIT=17 run_bench_case bench-unified-g16.sh ready 17 'start status bench cleanup'
for field in 2 3 4; do
  [[ $(cut -d' ' -f"$field" "$MOCK/runs" | sort -u | wc -l) == 4 ]]
done
cat "$MOCK/runs"

# Regression test for cleanup of read-only files in the real PTY path. The
# child imports the same cleanup function so rm cannot fall back to a prompt.
export -f cleanup_work
pty_cleanup_case() {
  local readonly_dir="$work/readonly-cleanup" log="$work/pty-cleanup.log" rc=0
  mkdir -p "$readonly_dir/.git/objects/aa"
  printf '%s' mutation > "$readonly_dir/.git/objects/aa/readonly"
  chmod 0444 "$readonly_dir/.git/objects/aa/readonly"
  python3 - "$readonly_dir" "$BASH" > "$log" 2>&1 <<'PY' || rc=$?
import os
import pty
import select
import shlex
import shutil
import signal
import sys
import time

target, bash = sys.argv[1:]
command = f"work={shlex.quote(target)}\ncleanup_work\nprintf 'cleanup-done\\n'\n"
pid, fd = pty.fork()
if pid == 0:
    os.execl(bash, bash, '--noprofile', '--norc', '-c', command)

output = bytearray()
deadline = time.monotonic() + 3
while True:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        sys.stdout.buffer.write(bytes(output))
        shutil.rmtree(target, ignore_errors=True)
        raise SystemExit(124)
    ready, _, _ = select.select([fd], [], [], remaining)
    if not ready:
        continue
    try:
        chunk = os.read(fd, 4096)
    except OSError:
        chunk = b''
    if not chunk:
        break
    output.extend(chunk)

_, status = os.waitpid(pid, 0)
sys.stdout.buffer.write(bytes(output))
shutil.rmtree(target, ignore_errors=True)
raise SystemExit(os.waitstatus_to_exitcode(status))
PY
  if [[ $rc != 0 || -e "$readonly_dir" ]] || ! tr -d '\r' < "$log" | grep -Fxq 'cleanup-done' || grep -Eiq 'remove .*\?' "$log"; then
    cat "$log" >&2
    return 1
  fi
  pass_case 'PTY cleanup removes read-only files without a prompt'
}
pty_cleanup_case

# The mocked SSH cleanup uses the same read-only-file failure mode.
mock_cleanup_case() {
  local id=11111111-1111-1111-1111-111111111111
  local task="LocalDeskBenchStimulus-$id" folder="localdesk-bench-stimulus-$id"
  local dir="$MOCK/temp/$folder" encoded
  mkdir "$dir"
  touch "$MOCK/tasks/$task"
  printf '%s' mutation > "$dir/readonly"
  chmod 0444 "$dir/readonly"
  encoded=$(printf "%s\n" "\$op = 'cleanup'" "\$task = '$task'" "\$folder = '$folder'" |
    iconv -f UTF-8 -t UTF-16LE | base64 -w0)
  "$MOCK/bin/ssh" -o BatchMode=yes g16 "-EncodedCommand $encoded"
  [[ ! -e "$MOCK/tasks/$task" && ! -e "$dir" ]]
  pass_case 'mock SSH cleanup removes read-only files without a prompt'
}
mock_cleanup_case

if grep -Eiq 'localdesk-win64|Win32_Process|Get-Process +(-Name|powershell)|Stop-Process +-Name' "$MOCK/commands"; then
  echo 'Unexpected production path or global process lookup' >&2
  exit 1
fi
grep -Fq 'Join-Path $env:TEMP $folder' "$MOCK/commands"
grep -Fq 'Get-Process -Id ([int]$Matches[1])' "$MOCK/commands"
grep -Fq 'Stop-Process -InputObject $owner' "$MOCK/commands"
grep -Fq 'StartTime.ToUniversalTime().Ticks' "$MOCK/commands"
grep -Fq -- '-ReadyFile "{2}"' "$MOCK/commands"
pass_case 'distinct run IDs, tasks and directories; no production path or broad process lookup'

# Model a missing subcommand. Any attempt to start a build must fail this case.
cat > "$MOCK/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
[[ $* == 'clippy --version' ]] || exit 23
exit 101
CARGO
chmod +x "$MOCK/bin/cargo"
rc=0
"$ROOT/scripts/check.sh" --no-hw > "$work/no-clippy.log" 2>&1 || rc=$?
[[ $rc == 1 ]]
grep -Fq 'ERROR: cargo clippy is required' "$work/no-clippy.log"
if grep -q 'SKIP:' "$work/no-clippy.log"; then exit 1; fi
pass_case 'missing cargo-clippy stops check.sh before builds (rc=1)'

# Run the real CLI, verification and result parser. Stub only build tools, the
# release binary and the recursive script-test step in a throwaway repository.
hw_repo="$work/hardware"
git init -q "$hw_repo"
mkdir -p "$hw_repo/scripts/"{lib,tests}
cp "$ROOT/scripts/check.sh" "$hw_repo/scripts/"
cp "$ROOT/scripts/lib/check-gates.sh" "$hw_repo/scripts/lib/"
touch "$hw_repo/scripts/lib/check-markdown.py"
ln -s /bin/true "$hw_repo/scripts/tests/isolated-gates.sh"
cat > "$hw_repo/scripts/build-win64.sh" <<'WIN'
#!/usr/bin/env bash
set -eu
mkdir -p "$LOCALDESK_WIN64_OUT_DIR"
touch "$LOCALDESK_WIN64_OUT_DIR"/{SDL2,avcodec-62,avdevice-62,avfilter-11,avformat-62,avutil-60,swresample-6,swscale-9}.dll
WIN
cat > "$MOCK/bin/x86_64-w64-mingw32-objdump" <<'PE'
#!/usr/bin/env bash
echo "DLL Name: kernel32.dll"
PE
cat > "$MOCK/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
set -eu
case "$1" in
  clippy) exit 0 ;;
  build)
    mkdir -p "$CARGO_TARGET_DIR/release"
    cat > "$CARGO_TARGET_DIR/release/localdesk" <<'VERIFY'
#!/usr/bin/env bash
echo "${*:3}" >> "$MOCK/hardware"
VERIFY
    chmod +x "$CARGO_TARGET_DIR/release/localdesk"
    ;;
  test)
    if [[ $* == *' --workspace' ]]; then
      echo 'test result: ok. 1 passed; 0 failed;'
      exit 0
    fi
    [[ $* == 'test --release --locked --offline -p '*" -- --exact --ignored --nocapture" ]]
    shift 5
    args="$*"
    target=${args% -- --exact --ignored --nocapture}
    echo "$target cuda=${CUDA_VISIBLE_DEVICES-unset}" >> "$MOCK/hardware"
    passed=1
    if [[ ${target##*::} == "$ZERO_TEST" ]]; then passed=0; fi
    echo "test result: ok. $passed passed; 0 failed; 12 filtered out;"
    ;;
  *) exit 23 ;;
esac
CARGO
chmod +x "$hw_repo/scripts/build-win64.sh" "$MOCK/bin/x86_64-w64-mingw32-objdump"
cat > "$work/expected-hardware" <<'EXPECTED'
localdesk-app --bin localdesk cuda_gl::tests::cuda_gl_scaling_quality_hardware cuda=unset
verify --width 1920 --height 1080 --require-hw
verify --width 2560 --height 1440 --require-hw
localdesk-media --lib tests::native_hardware cuda=unset
localdesk-media --lib tests::native_vfr_idle_burst_bounded cuda=unset
localdesk-media --lib native_nvenc::tests::native_resize_reuses_cuda_and_fallback_releases_it cuda=unset
localdesk-media --lib tests::auto_without_cuda_uses_software cuda=-1
localdesk-app --bin localdesk cuda_gl::tests::cuda_gl_async_hardware cuda=unset
EXPECTED

hw_full_case() {
  local zero=$1 rc=0
  : > "$MOCK/hardware"
  env -u CUDA_VISIBLE_DEVICES ZERO_TEST="$zero" "$hw_repo/scripts/check.sh" --hw-full \
    > "$work/hw.log" 2>&1 || rc=$?
  if [[ -z $zero ]]; then
    [[ $rc == 0 ]] || { cat "$work/hw.log" >&2; return 1; }
    diff -u "$work/expected-hardware" "$MOCK/hardware"
    pass_case '--hw-full runs both resolutions and all six exact GPU tests'
  else
    [[ $rc == 1 ]]
    grep -Fq "ERROR: $zero passed=0" "$work/hw.log"
    pass_case "--hw-full rejects $zero passed=0 rc=$rc"
  fi
}
hw_full_case ''
while read -r scope; do
  hw_full_case "$scope"
done < <(sed -n 's/.*::\([^ ]*\) cuda=.*/\1/p' "$work/expected-hardware")

# A new repository keeps the link tests independent of local files and build outputs.
md_repo="$work/markdown"
git init -q "$md_repo"
mkdir -p "$md_repo/docs/archive"
cat > "$md_repo/README.md" <<'MD'
# Guide
## Getting Started!
## 中文标题：快速入门
## Getting Started!
## [1.10.1] - 2026-12-19

Other Section
-------------
```md
## Missing Anchor
[x](no-such-file.md)
```
MD
printf '%s\n' '[x](no-such-file.md)' > "$md_repo/untracked.md"
md_source="$md_repo/docs/archive/log.md"
touch "$md_source"
git -C "$md_repo" add -- README.md docs/archive/log.md

markdown_case() {
  local name=$1 expected=$2 message=$3 rc=0
  cat > "$md_source"
  (cd "$md_repo" && python3 "$ROOT/scripts/lib/check-markdown.py") > "$work/md.log" 2>&1 || rc=$?
  if [[ $rc != "$expected" ]] || ! grep -Fq "$message" "$work/md.log"; then
    cat "$work/md.log" >&2
    return 1
  fi
  pass_case "Markdown $name rc=$rc"
}

markdown_case 'missing file' 1 'missing.md: missing or untracked target' <<'MD'
[broken](missing.md)
MD
markdown_case 'missing anchor' 1 'README.md#missing-anchor: missing heading anchor' <<'MD'
[broken](../../README.md#missing-anchor)
MD
markdown_case 'untracked target' 1 'untracked.md: missing or untracked target' <<'MD'
[local only](../../untracked.md)
MD
markdown_case 'zero local links' 1 'no local Markdown links checked' <<'MD'
[external](https://example.org) [web](http://example.org) [mail](mailto:test@example.org)
MD
markdown_case 'code examples' 0 'files=2 local_links=1 anchors=0 errors=0' <<'MD'
```md
[x](no-such-file.md)
```
`[x](no-such-file.md)` and ``[x](example.md)`` beside [real](../../README.md#L1)
MD
markdown_case 'cross-directory and bilingual anchors' 0 'files=2 local_links=6 anchors=6 errors=0' <<'MD'
# Local
[English](../../README.md#getting-started) [中文](../../README.md#中文标题快速入门)
[Duplicate](../../README.md#getting-started-1)
[Version](../../README.md#1101---2026-12-19) [`here`](#local)
[Underline](../../README.md#other-section)
MD

source "$ROOT/scripts/lib/check-gates.sh"
for scope in workspace native_hardware; do
  rc=0
  assert_tests_ran "$scope" <<< 'test result: ok. 0 passed; 0 failed;' 2> "$work/zero.log" || rc=$?
  [[ $rc == 1 ]]
  grep -Fq "ERROR: $scope passed=0" "$work/zero.log"
  assert_tests_ran "$scope" <<< 'test result: ok. 1 passed; 0 failed;' > "$work/positive.log"
  grep -Fxq "PASS: $scope passed=1" "$work/positive.log"
  pass_case "$scope zero rc=$rc positive rc=0"
done
filtered='test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 42 filtered out;'
assert_tests_ran native_hardware <<< "$filtered" > /dev/null
if assert_tests_ran workspace <<< "$filtered" 2> "$work/filtered.log"; then exit 1; fi
grep -Fq 'ERROR: workspace passed=0' "$work/filtered.log"
pass_case 'filtered tests count only for native hardware'
if assert_tests_ran workspace </dev/null 2> "$work/empty.log"; then exit 1; fi
grep -Fq 'ERROR: workspace passed=0' "$work/empty.log"
pass_case 'empty workspace output rejected'
cargo() { echo 'test result: ok. 1 passed; 0 failed;'; return 23; }
rc=0
run_checked_tests workspace --workspace > /dev/null || rc=$?
[[ $rc == 23 ]]
pass_case 'cargo failure preserved'

cat > "$CARGO_TARGET_DIR/release/localdesk" <<'BIN'
#!/usr/bin/env bash
exit 19
BIN
chmod +x "$CARGO_TARGET_DIR/release/localdesk"
package_temperature() { echo n/a; }
package_throttle_count() { echo n/a; }
rc=0
verify_hw 1920 1080 > "$work/failed-verify" || rc=$?
[[ $rc == 19 ]]
grep -Fq '[cpu before] package_temp=n/a' "$work/failed-verify"
grep -Fq 'package_throttle_count_delta=n/a' "$work/failed-verify"
pass_case 'missing sensors and failed verification preserve rc=19'
echo "PASS: isolated-gates passed=$passed"
