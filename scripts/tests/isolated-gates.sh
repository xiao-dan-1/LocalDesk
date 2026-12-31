#!/usr/bin/env bash
# Local-only regression checks. No Windows session, SSH server or GPU is required.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
work=$(mktemp -d /var/tmp/localdesk-script-tests.XXXXXXXX)
unset runtime_dir host_runtime_dir
host_runtime_dir=${XDG_RUNTIME_DIR-}

# A listener started by mock sccache is not our child. wait alone cannot
# synchronize with its exit, and kill -0 can still see an unreaped zombie.
mock_running() {
  local state
  kill -0 "$1" 2>/dev/null || return 1
  read -r _ _ state _ 2>/dev/null < "/proc/$1/stat" && [[ $state != Z ]]
}

stop_mock() {
  local pid=$1 sig i
  [[ $pid =~ ^[1-9][0-9]*$ ]] || return 1
  for sig in TERM KILL; do
    mock_running "$pid" || break
    kill -s "$sig" "$pid" 2>/dev/null || break
    for ((i=0; i<100; i++)); do
      mock_running "$pid" || break
      /bin/sleep 0.01
    done
  done
  wait "$pid" 2>/dev/null || true
  if mock_running "$pid"; then
    echo "ERROR: mock PID $pid survived cleanup" >&2
    return 1
  fi
}

cleanup_work() {
  local file pid sock rc=0
  # Only the owner has runtime_dir. The PTY cleanup test imports this
  # function but must never stop the parent shell's mocks.
  if [[ ${runtime_dir:-} =~ ^/tmp/localdesk-ig\.[[:alnum:]]{8}$ ]]; then
    for file in "$MOCK/listener.pids" "$MOCK/daemon.pid"; do
      [[ -f $file ]] || continue
      while read -r pid; do
        stop_mock "$pid" || rc=1
      done < "$file"
    done
    if [[ -f $MOCK/listener.sockets ]]; then
      while read -r sock; do
        if [[ ${sock%/*} == "$runtime_dir" && $sock == *.sock && -S $sock ]]; then
          rm -f -- "$sock"
        fi
      done < "$MOCK/listener.sockets"
    fi
    chmod -R u+w -- "$runtime_dir" 2>/dev/null || true
    rm -rf -- "$runtime_dir"
  fi
  if [[ -n ${work:-} && "$work" == /var/tmp/localdesk-script-tests.* && -d "$work" ]]; then
    chmod -R u+w -- "$work" 2>/dev/null || true
    rm -rf -- "$work"
  fi
  return "$rc"
}
trap cleanup_work EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
export TMPDIR="$work/tmp" CARGO_TARGET_DIR="$work/target" MOCK="$work/mock"
mkdir -p "$TMPDIR" "$CARGO_TARGET_DIR/release" "$MOCK/bin" "$MOCK/tasks" "$MOCK/temp"

snapshot_host_sockets() {
  local dir sock
  for dir in "$host_runtime_dir" "/run/user/$(id -u)" /tmp; do
    [[ -d $dir ]] || continue
    for sock in "${dir%/}"/localdesk-sccache-*.sock; do
      [[ -S $sock ]] || continue
      stat -c '%i %n' -- "$sock"
    done
  done | sort -u > "$work/host-inodes.$1"
  cut -d' ' -f2- "$work/host-inodes.$1" | sort -u > "$work/host-sockets.$1"
}
snapshot_host_sockets before
# check.sh falls back to bare /tmp if the base exceeds 40 bytes.
runtime_dir=$(mktemp -d /tmp/localdesk-ig.XXXXXXXX)
chmod 0700 "$runtime_dir"
[[ ${#runtime_dir} -le 40 ]] || { echo "ERROR: UDS base too long: $runtime_dir" >&2; exit 1; }
export XDG_RUNTIME_DIR="$runtime_dir"
export MOCK_UDS_SANDBOX="$runtime_dir"
export XDG_CACHE_HOME="$work/xdg-cache"
export SCCACHE_DIR="$work/cache-default"
export LOCALDESK_CHECK_SLOT_DIR="$work/slot-default"
unset SCCACHE_SERVER_UDS SCCACHE_SERVER_PORT
mkdir -p "$XDG_CACHE_HOME" "$SCCACHE_DIR"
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

# Keep all XDG destinations private even if an installer ignores its overrides.
(
  export XDG_DATA_HOME="$work/xdg"
  base="$work/install dir"
  mkdir "$base"
  bin="$base/Local Desk"
  cp /bin/true "$bin"
  install_entry=("$ROOT/scripts/install-linux-desktop-entry.sh" --applications-dir "$base/apps" --icons-dir "$base/icons" --bin "$bin")
  "${install_entry[@]}" > "$work/dry"
  "${install_entry[@]}" --dry-run > "$work/dry"
  [[ ! -e $base/apps && ! -e $base/icons && ! -e $XDG_DATA_HOME ]]
  "${install_entry[@]}" --install
  entry="$base/apps/localdesk-desktop.desktop"
  image="$base/icons/hicolor/scalable/apps/localdesk.svg"
  grep -Fx "Exec=\"$bin\"" "$entry"
  cmp "$ROOT/assets/localdesk.svg" "$image"
  if command -v desktop-file-validate >/dev/null; then desktop-file-validate "$entry"; fi
  "${install_entry[@]}" --dry-run --bin "$base/"'a%"b\$' > "$work/quoted"
  grep -F 'a%%\\"b\\\\\\$' "$work/quoted"
  for flag in --bin --icon; do
    if "${install_entry[@]}" --install "$flag" $'bad\nname' > "$work/control" 2>&1; then exit 1; fi
    grep -F 'control character' "$work/control"
  done
  grep -Fx "Exec=\"$bin\"" "$entry"
  "${install_entry[@]}" --uninstall
  "${install_entry[@]}" --uninstall
  [[ ! -e $entry && ! -e $image ]]
)
pass_case 'Linux desktop dry-run, escaped Exec, validator, control paths, idempotent uninstall'
python3 - "$ROOT/scripts" <<'PY'
from pathlib import Path
import sys
root = Path(sys.argv[1])
for name, required in (
    ('shortcuts', ['$DesktopExe', '$StartMenu', '$Desktop', '$StartMinimized', '$StartMenuDir',
                   '$DesktopDir', '$DryRun', '$Uninstall', 'Test-Path -LiteralPath $DesktopExe',
                   'WScript.Shell', '$shortcut.TargetPath = $DesktopExe', '--start-minimized',
                   'IconLocation = "$DesktopExe,0"', 'Remove-Item -LiteralPath $link']),
    ('logon-task', ['$BinaryPath', '$HostArgs', '$TaskName', '$RunLevel', '$DryRun',
                    '-LogonType Interactive', '-RestartCount 3', '-RestartInterval (New-TimeSpan -Minutes 1)',
                    '$Settings.Priority = 3', 'Test-Path -LiteralPath $BinaryPath'])):
    script = (root / f'install-win11-{name}.ps1').read_text()
    for marker in required:
        if marker not in script:
            sys.exit(f'{name}: missing {marker}')
    if not script.startswith('param(') or any(x in script.lower() for x in (
            'invoke-expression', ' -recurse', 'start-process', ' -encodedcommand')):
        sys.exit(f'{name}: unsafe installer')
    for left, right in [('(', ')'), ('{', '}'), ('[', ']')]:
        if script.count(left) != script.count(right):
            sys.exit(f'{name}: unbalanced {left}')
    write = '$shortcut.Save()' if name == 'shortcuts' else 'Register-ScheduledTask'
    if script.index('if ($DryRun)') > script.index(write):
        sys.exit(f'{name}: unguarded write')
PY
(
  cd "$ROOT"
  shopt -s globstar nullglob
  for script in scripts/**/*.sh android/*.sh; do bash -n "$script"; done
  PYTHONPYCACHEPREFIX="$work/pycache" python3 -m py_compile scripts/**/*.py android/*.py
)
pass_case 'Bash and Python syntax'
ps_files=("$ROOT"/scripts/{,lib/}*.ps1)
(( ${#ps_files[@]} >= 4 ))
if grep -Ei 'C:\\Users\\' "${ps_files[@]}"; then exit 1; fi
if command -v pwsh >/dev/null; then
  for ps in "${ps_files[@]}"; do
    PS_FILE="$ps" pwsh -NoProfile -NonInteractive -Command \
      '$errors=$null; [void][System.Management.Automation.Language.Parser]::ParseFile($env:PS_FILE,[ref]$null,[ref]$errors); if ($errors.Count) { throw $errors[0] }'
  done
elif [[ -x /usr/share/code/code ]]; then
  ELECTRON_RUN_AS_NODE=1 /usr/share/code/code - "${ps_files[@]}" <<'JS'
const root="/usr/share/code/resources/app/node_modules.asar/@vscode/tree-sitter-wasm";
const fs=require("fs"),{Parser,Language}=require(root);
(async()=>{
 await Parser.init({wasmBinary:fs.readFileSync(root+"/wasm/tree-sitter.wasm")});
 const parser=new Parser();
 parser.setLanguage(await Language.load(fs.readFileSync(root+"/wasm/tree-sitter-powershell.wasm")));
 for(const file of process.argv.slice(2)){
   const node=parser.parse(fs.readFileSync(file,"utf8")).rootNode;
   if(node.hasError){
     function report(n){
       if(n.isMissing || n.isError)console.error(file,n.startPosition,n.type,n.text.substring(0,80));
       else for(const child of n.children)if(child.hasError)report(child);
     }
     report(node);process.exitCode=1;
   }
 }
})().catch(e=>{console.error(e);process.exitCode=1});
JS
else
  echo 'PowerShell syntax check requires pwsh or VS Code with tree-sitter-powershell' >&2
  exit 1
fi
pass_case 'Windows shortcut and logon task parameters, syntax and write boundaries'

(
  export XDG_CONFIG_HOME="$work/units"
  service="$ROOT/scripts/install-linux-user-service.sh"
  binary="$work/bin & | space"
  cp /bin/true "$binary"
  "$service" --install --bin "$binary" --args '--name "a & b|c%$"' --with-autolock
  unit="$XDG_CONFIG_HOME/systemd/user/localdesk-host.service"
  grep -Fxq "ExecStart=\"$binary\" host --unattended \"--name\" \"a & b|c%%\$\$\"" "$unit"
  if "$service" --install --bin "$work/nonexistent"; then exit 1; fi
  if "$service" --bin $'unsafe\nExecStart=other'; then exit 1; fi
  if "$service" --args $'unsafe\rmore'; then exit 1; fi
) > "$work/service.log" 2>&1
pass_case 'systemd installer quotes special paths and rejects invalid inputs'

mkdir "$work/native"
cat > "$work/native/readelf" <<'SH'
#!/usr/bin/env bash
case $1 in
  -h) echo AArch64 ;;
  -lW) echo "LOAD 0 ${ALIGN:-0x4000}" ;;
  -dW) echo "NEEDED [libdl.so] NEEDED [${LIB:-libc.so}]" ;;
esac
SH
printf '#!/bin/sh\necho uniffi_export\n' > "$work/native/nm"
chmod +x "$work/native/"*
so="$work/liblocaldesk_ffi.so"
touch "$so"
native() { PATH="$work/native:$PATH" python3 "$ROOT/android/check-native.py" "$1"; }
native "$so" > "$work/native-ok"
if ALIGN=0x1000 native "$so" > "$work/align" 2>&1; then exit 1; fi
grep -q 'LOAD alignment' "$work/align"
pass_case 'native rejects unaligned LOAD'
if LIB=bad.so native "$so" > "$work/needed" 2>&1; then exit 1; fi
grep -q 'unexpected NEEDED' "$work/needed"
pass_case 'native rejects unexpected NEEDED'
python3 - "$work/bad.apk" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as apk:
    apk.writestr("lib/arm64-v8a/liblocaldesk_ffi.so", b"data")
PY
if native "$work/bad.apk" > "$work/zip" 2>&1; then exit 1; fi
grep -q 'ZIP offset' "$work/zip"
pass_case 'native rejects unaligned STORED offset'

for suite in localdesk-app architecture display_watchdog viewer_control localdesk-capture-linux localdesk-capture-windows localdesk-cli observe localdesk-control localdesk-core localdesk-desktop localdesk-ffi ffi_lifecycle localdesk-media localdesk-proto localdesk-session localdesk-transport loopback localdesk-web gateway tls_lan web_js; do
  case "$suite" in
    localdesk-app) echo 'Running unittests src/main.rs (target/debug/localdesk-abc)' ;;
    localdesk-cli) echo 'Running unittests src/main.rs (target/debug/localdesk_ctl-abc)' ;;
    localdesk-*) echo "Running unittests src/lib.rs (target/debug/${suite//-/_}-abc)" ;;
    *) echo "Running tests/$suite.rs (target/debug/$suite-abc)" ;;
  esac
  echo 'test result: ok. 42 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;'
done > "$MOCK/workspace"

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
export -f cleanup_work stop_mock mock_running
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
"$ROOT/scripts/check.sh" --no-hw --no-android > "$work/no-clippy.log" 2>&1 || rc=$?
[[ $rc == 1 ]]
grep -Fq 'ERROR: cargo clippy is required' "$work/no-clippy.log"
if grep -q 'SKIP:' "$work/no-clippy.log"; then exit 1; fi
pass_case 'missing cargo-clippy stops check.sh before builds (rc=1)'

# The sccache daemon must outlive the hermetic check directory. Exercise both
# automatic setup and the explicit no-cache fallback with a small cargo mock.
cat > "$MOCK/bin/sccache" <<'SCCACHE'
#!/usr/bin/env bash
set -eu
printf '%s TMPDIR=%s CARGO_TARGET_DIR=%s RUSTC_WRAPPER=%s\n' "$1" "${TMPDIR-}" \
  "${CARGO_TARGET_DIR-}" "${RUSTC_WRAPPER-}" >> "$MOCK/sccache.log"
printf '%s %s %s %s\n' "$1" "${SCCACHE_CACHE_SIZE-}" "${SCCACHE_SERVER_UDS-}" "$TMPDIR" >> "$MOCK/endpoints"
case $1 in
  --start-server)
    if [[ -z ${MOCK_UDS_SANDBOX:-} || -z ${SCCACHE_SERVER_UDS:-} ||
          ${SCCACHE_SERVER_UDS%/*} != "$MOCK_UDS_SANDBOX" || $SCCACHE_SERVER_UDS != *.sock ]]; then
      echo "ERROR: refusing mock UDS outside sandbox: ${SCCACHE_SERVER_UDS:-}" >&2
      exit 99
    fi
    if [[ ${SPAWN_DAEMON:-0} == 1 ]]; then
      /bin/sleep 30 </dev/null >/dev/null 2>&1 &
      echo "$!" > "$MOCK/daemon.pid"
    fi
    if [[ ${MOCK_UDS_FAIL:-0} != 1 && -n ${SCCACHE_SERVER_UDS:-} ]]; then
      echo "$SCCACHE_SERVER_UDS" >> "$MOCK/listener.sockets"
      python3 "$MOCK/bin/uds-listener.py" "$SCCACHE_SERVER_UDS" \
        </dev/null >/dev/null 2>&1 &
      echo "$!" >> "$MOCK/listener.pids"
      for _ in {1..100}; do
        if python3 - "$SCCACHE_SERVER_UDS" <<'PY'
import socket
import sys

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(0.1)
try:
    sock.connect(sys.argv[1])
except OSError:
    raise SystemExit(1)
finally:
    sock.close()
PY
        then
          break
        fi
        /bin/sleep 0.01
      done
    fi
    if [[ -e "$MOCK/sccache-server" ]]; then exit 2; fi
    touch "$MOCK/sccache-server"
    ;;
  --show-stats) exit 0 ;;
  *) exit 2 ;;
esac
SCCACHE
cat > "$MOCK/bin/uds-listener.py" <<'PY'
import os
import signal
import socket
import sys

def stop(signum, frame):
    raise SystemExit(0)

def identity(path):
    st = os.lstat(path)
    return st.st_dev, st.st_ino

signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)
path = sys.argv[1]
try:
    os.unlink(path)
except FileNotFoundError:
    pass
server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
bound_id = None
try:
    server.bind(path)
    bound_id = identity(path)
    server.listen(8)
    while True:
        connection, _ = server.accept()
        connection.close()
finally:
    server.close()
    try:
        if bound_id is not None and identity(path) == bound_id:
            os.unlink(path)
    except FileNotFoundError:
        pass
PY
cat > "$MOCK/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
set -eu
printf 'cargo %s CARGO_INCREMENTAL=%s RUSTFLAGS=%s CARGO_TARGET_DIR=%s RUSTC_WRAPPER=%s\n' "$*" \
  "${CARGO_INCREMENTAL-}" "${RUSTFLAGS-}" "${CARGO_TARGET_DIR-}" "${RUSTC_WRAPPER-}" >> "$MOCK/cargo.log"
case "$*" in
  'clippy --version') exit 0 ;;
  'test '*) cat "$MOCK/workspace" ;;
  *) exit 23 ;;
esac
CARGO
chmod +x "$MOCK/bin/sccache" "$MOCK/bin/cargo"
cache_env=(env -u RUSTC_WRAPPER -u LOCALDESK_SCCACHE_MANAGED -u SCCACHE_CACHE_SIZE
  -u SCCACHE_SERVER_UDS -u SCCACHE_SERVER_PORT LOCALDESK_NO_SCCACHE=0)
cache_case=("${cache_env[@]}" LOCALDESK_CHECK_SLOT_DIR="$work/slot-sccache" SCCACHE_DIR="$work/cache-a")
: > "$MOCK/sccache.log"; : > "$MOCK/cargo.log"; : > "$MOCK/endpoints"
rc=0
"${cache_case[@]}" "$ROOT/scripts/check.sh" --no-hw --no-android > "$work/sccache-enabled.log" 2>&1 || rc=$?
[[ $rc == 23 ]]
grep -Fq -- '--start-server' "$MOCK/sccache.log"
start_tmp=$(awk '$1 == "--start-server" {print $2}' "$MOCK/sccache.log")
check_tmp=$(sed -n 's/.*CARGO_TARGET_DIR=\([^ ]*\).*/\1/p' "$MOCK/cargo.log" | head -1)
[[ -n $check_tmp && $start_tmp != "TMPDIR=${check_tmp%/target}/tmp" ]]
[[ $check_tmp == "$work/slot-sccache/target" && ! -e "$work/slot-sccache" ]]
grep -q '^cargo test .* CARGO_INCREMENTAL=0 ' "$MOCK/cargo.log"
grep '^cargo test ' "$MOCK/cargo.log" | grep -Fq " RUSTC_WRAPPER=$MOCK/bin/sccache"
read -r _ _ uds_a _ < "$MOCK/endpoints"
[[ -S $uds_a ]]
inode_a=$(stat -c '%i' "$uds_a")
rc=0
"${cache_case[@]}" "$ROOT/scripts/check.sh" --no-hw --no-android > "$work/sccache-existing.log" 2>&1 || rc=$?
[[ $rc == 23 ]]
[[ $(grep -c -- '--start-server' "$MOCK/sccache.log") == 1 ]]
grep -Fq 'sccache enabled:' "$work/sccache-existing.log"
[[ $(stat -c '%i' "$uds_a") == "$inode_a" ]]
pass_case 'check.sh reuses one live UDS daemon and socket inode'
listener_pid=$(head -1 "$MOCK/listener.pids")
kill -9 "$listener_pid"
[[ -S $uds_a ]]
rc=0
"${cache_case[@]}" "$ROOT/scripts/check.sh" --no-hw --no-android > "$work/sccache-stale.log" 2>&1 || rc=$?
[[ $rc == 23 ]]
[[ $(grep -c -- '--start-server' "$MOCK/sccache.log") == 2 ]]
inode_recovered=$(stat -c '%i' "$uds_a")
[[ $inode_recovered != "$inode_a" && -S $uds_a ]]
grep -Fq 'sccache enabled:' "$work/sccache-stale.log"
pass_case 'check.sh rebuilds a dead UDS socket'
rm -f "$MOCK/sccache-server"
rc=0
"${cache_env[@]}" MOCK_UDS_FAIL=1 LOCALDESK_CHECK_SLOT_DIR="$work/slot-uds-fail" \
  SCCACHE_DIR="$work/cache-fail" "$ROOT/scripts/check.sh" --no-hw --no-android > "$work/sccache-fail.log" 2>&1 || rc=$?
[[ $rc == 23 ]]
grep -Fq 'WARNING: sccache is unavailable' "$work/sccache-fail.log"
grep -q '^cargo test .* RUSTC_WRAPPER=$' "$MOCK/cargo.log"
pass_case 'UDS bind failure rejects show-stats false green'
rm -f "$MOCK/sccache.log" "$MOCK/cargo.log"
rc=0
"${cache_case[@]}" LOCALDESK_NO_SCCACHE=1 "$ROOT/scripts/check.sh" --no-hw --no-android > "$work/sccache-disabled.log" 2>&1 || rc=$?
[[ $rc == 23 ]]
[[ ! -s "$MOCK/sccache.log" ]]
grep -q '^cargo test .* RUSTC_WRAPPER=$' "$MOCK/cargo.log"
pass_case 'check.sh sccache lifecycle and no-cache fallback are isolated'

# Startup, probe and exit stats must all use the persistent temp directory.
read -r action size uds_a tmp < "$MOCK/endpoints"
[[ $action == --start-server && $size == 2G && $tmp == "$TMPDIR" ]]
[[ $uds_a == "$runtime_dir"/localdesk-sccache-$(id -u)-*.sock && ${#uds_a} -lt 100 && $uds_a != "$work/"* ]]
[[ $(wc -l < "$MOCK/endpoints") == 9 ]]
while read -r action size uds tmp; do
  [[ $size == 2G && $uds == "$uds_a" && $tmp == "$TMPDIR" ]]
done < <(head -n 8 "$MOCK/endpoints")
read -r action size uds tmp < <(tail -n 1 "$MOCK/endpoints")
[[ $action == --start-server && $size == 2G && $uds != "$uds_a" && $tmp == "$TMPDIR" ]]
pass_case 'managed sccache uses 2G and persistent temp and socket paths'

escape="$work/localdesk-sccache-escape-$$.sock"
rc=0
SCCACHE_SERVER_UDS="$escape" "$MOCK/bin/sccache" --start-server > "$work/escape.log" 2>&1 || rc=$?
[[ $rc == 99 && ! -e $escape ]]
grep -Fq 'refusing mock UDS outside sandbox' "$work/escape.log"
pass_case 'mock sccache rejects sockets outside the runtime sandbox'

# Start direct children for signal tests. A replacement is ready only when
# the path points to a different inode, not just when the socket exists.
start_listener() {
  local script=$1 path=$2 previous=${3:-} i
  echo "$path" >> "$MOCK/listener.sockets"
  python3 "$script" "$path" &
  listener_pid=$!
  echo "$listener_pid" >> "$MOCK/listener.pids"
  for ((i=0; i<100; i++)); do
    if [[ -S $path && $(stat -c '%i' "$path" 2>/dev/null) != "$previous" ]]; then
      return 0
    fi
    /bin/sleep 0.01
  done
  echo "ERROR: listener did not bind $path" >&2
  return 1
}

listener_script="$MOCK/bin/uds-listener.py"
test_sock="$runtime_dir/signal.sock"
start_listener "$listener_script" "$test_sock"
kill -TERM "$listener_pid"
wait "$listener_pid"
[[ ! -e $test_sock ]]
pass_case 'listener removes its socket on SIGTERM'

start_listener "$listener_script" "$test_sock"
first_pid=$listener_pid
first_inode=$(stat -c '%i' "$test_sock")
start_listener "$listener_script" "$test_sock" "$first_inode"
new_inode=$(stat -c '%i' "$test_sock")
[[ $new_inode != "$first_inode" ]]
kill -TERM "$first_pid"
wait "$first_pid"
[[ -S $test_sock && $(stat -c '%i' "$test_sock") == "$new_inode" ]]
python3 - "$test_sock" <<'PY'
import socket
import sys

with socket.socket(socket.AF_UNIX) as client:
    client.settimeout(1)
    client.connect(sys.argv[1])
PY
kill -TERM "$listener_pid"
wait "$listener_pid"
[[ ! -e $test_sock ]]
pass_case 'exiting listener preserves the live replacement inode'

export -f start_listener
mkdir "$MOCK/cleanup-test"
MOCK="$MOCK/cleanup-test" "$BASH" -euo pipefail -s -- "$listener_script" <<'CLEANUP'
unset work
runtime_dir=$(mktemp -d /tmp/localdesk-ig.XXXXXXXX)
trap cleanup_work EXIT
start_listener "$1" "$runtime_dir/dead.sock"
kill -KILL "$listener_pid"
wait "$listener_pid" 2>/dev/null || true
[[ -S $runtime_dir/dead.sock ]]
start_listener "$1" "$runtime_dir/live.sock"
cleanup_work
trap - EXIT
if kill -0 "$listener_pid" 2>/dev/null; then exit 1; fi
[[ ! -e $runtime_dir/dead.sock && ! -e $runtime_dir ]]
CLEANUP
pass_case 'cleanup stops a live listener and removes stale sockets and the runtime directory'

# The inner loop must reject an empty test selection and preserve clippy/test
# failures. The temporary repository keeps these checks independent of Cargo.
# Never let a mock Cargo build overwrite a developer's tuning binary.
export LOCALDESK_DEV_TARGET_DIR="$MOCK/dev-target"
dev_repo="$work/dev-check"
mkdir -p "$dev_repo/scripts/lib" "$dev_repo/scripts/tests" "$dev_repo/crates/localdesk-app/src"
cp "$ROOT/scripts/dev-check.sh" "$dev_repo/scripts/dev-check.sh"
cp "$ROOT/scripts/lib/check-gates.sh" "$dev_repo/scripts/lib/check-gates.sh"
cat > "$dev_repo/scripts/lib/check-markdown.py" <<'PY'
from pathlib import Path
Path('markdown-called').write_text('called')
PY
cat > "$dev_repo/scripts/tests/isolated-gates.sh" <<'GATES'
#!/usr/bin/env bash
set -eu
printf '%s\n' called > isolated-called
GATES
chmod +x "$dev_repo/scripts/dev-check.sh" "$dev_repo/scripts/tests/isolated-gates.sh"
# Keep mock outputs out of subsequent --changed inputs.
printf '%s\n' /markdown-called /isolated-called > "$dev_repo/.gitignore"
git -C "$dev_repo" init -q
git -C "$dev_repo" add .
git -C "$dev_repo" -c user.name=test -c user.email=test@example.invalid commit -qm init

cat > "$MOCK/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
set -eu
[[ $CARGO_TARGET_DIR == "$MOCK/dev-target" && -z ${RUSTC_WRAPPER-} ]] || exit 42
printf 'cargo %s CARGO_INCREMENTAL=%s RUSTFLAGS=%s RUSTC_WRAPPER=%s\n' "$*" \
  "${CARGO_INCREMENTAL-}" "${RUSTFLAGS-}" "${RUSTC_WRAPPER-}" >> "$MOCK/dev-cargo.log"
case ${DEV_CARGO_MODE:-ok}:$1 in
  zero:test)
    echo 'test result: ok. 0 passed; 0 failed;'
    ;;
  clippy-fail:clippy) exit 101 ;;
  test-fail:test)
    echo 'test result: ok. 1 passed; 0 failed;'
    exit 17
    ;;
  tune:build)
    mkdir -p "$CARGO_TARGET_DIR/dev-release"
    printf '#!/usr/bin/env bash\n' > "$CARGO_TARGET_DIR/dev-release/localdesk"
    chmod +x "$CARGO_TARGET_DIR/dev-release/localdesk"
    ;;
  *)
    case $1 in
      clippy) ;;
      metadata) echo '{"packages":[{"name":"localdesk-app","dependencies":[{"name":"localdesk-mid"}]},{"name":"localdesk-mid","dependencies":[{"name":"localdesk-base"}]},{"name":"localdesk-base","dependencies":[]},{"name":"localdesk-desktop","dependencies":[]}]}' ;;
      test) cat "$MOCK/workspace" ;;
      *) exit 23 ;;
    esac
    ;;
esac
CARGO
chmod +x "$MOCK/bin/cargo"
: > "$MOCK/dev-cargo.log"
rc=0
(cd "$dev_repo" && DEV_CARGO_MODE=zero env PATH="$MOCK/bin:$PATH" MOCK="$MOCK" \
  ./scripts/dev-check.sh -p localdesk-app --bin localdesk -- abr) > "$work/dev-zero.log" 2>&1 || rc=$?
[[ $rc == 1 ]]
grep -Fq 'ERROR: localdesk-app passed=0' "$work/dev-zero.log"
pass_case 'dev-check rejects zero passed tests'

: > "$MOCK/dev-cargo.log"
rc=0
(cd "$dev_repo" && DEV_CARGO_MODE=clippy-fail env PATH="$MOCK/bin:$PATH" MOCK="$MOCK" \
  ./scripts/dev-check.sh -p localdesk-app -- abr) > "$work/dev-clippy-fail.log" 2>&1 || rc=$?
[[ $rc == 101 ]]
[[ $(grep -c '^cargo test ' "$MOCK/dev-cargo.log") == 0 ]]
pass_case 'dev-check clippy failure blocks tests'

: > "$MOCK/dev-cargo.log"
rc=0
(cd "$dev_repo" && DEV_CARGO_MODE=test-fail env PATH="$MOCK/bin:$PATH" MOCK="$MOCK" \
  ./scripts/dev-check.sh -p localdesk-app -- abr) > "$work/dev-test-fail.log" 2>&1 || rc=$?
[[ $rc == 17 ]]
grep -q ' test ' "$MOCK/dev-cargo.log"
pass_case 'dev-check test failure is returned'

: > "$MOCK/dev-cargo.log"
(cd "$dev_repo" && DEV_CARGO_MODE=ok env RUSTC_WRAPPER=unexpected PATH="$MOCK/bin:$PATH" MOCK="$MOCK" \
  ./scripts/dev-check.sh -p localdesk-app --lib -- abr) > "$work/dev-flags.log" 2>&1
for action in clippy test; do
  grep -q "^cargo $action --locked --offline .* CARGO_INCREMENTAL=1 RUSTFLAGS=.*-D warnings RUSTC_WRAPPER=$" "$MOCK/dev-cargo.log"
done
pass_case 'dev-check applies locked offline incremental lint flags'

: > "$MOCK/dev-cargo.log"
(cd "$dev_repo" && DEV_CARGO_MODE=tune env PATH="$MOCK/bin:$PATH" MOCK="$MOCK" \
  ./scripts/dev-check.sh --tune-bin) > "$work/dev-tune.log" 2>&1
grep -Fq -- 'build --profile dev-release --locked --offline --bin localdesk' "$MOCK/dev-cargo.log"
grep -Fq 'TUNING_BINARY:' "$work/dev-tune.log"
pass_case 'dev-check tune-bin selects dev-release'

safe_clean_target=$(mktemp -d /var/tmp/localdesk-dev-inner.XXXXXXXX)
LOCALDESK_DEV_TARGET_DIR="$safe_clean_target" "$dev_repo/scripts/dev-check.sh" --clean > "$work/clean.log" 2>&1
[[ ! -e $safe_clean_target ]]
for bad in "$HOME" /var/tmp/other /var/tmp/localdesk-dev-target /var/tmp/localdesk-dev-inner/../bad; do
  rc=0
  LOCALDESK_DEV_TARGET_DIR="$bad" "$dev_repo/scripts/dev-check.sh" --clean > "$work/clean-bad.log" 2>&1 || rc=$?
  [[ $rc == 2 ]]
done
pass_case 'dev-check clean path guard rejects unsafe paths'

# Changed-file routing must invoke the matching Markdown, script and Rust
# checks in a repository that has no real build artifacts.
changed_repo="$work/changed-repo"
cp -a "$dev_repo" "$changed_repo"
git -C "$changed_repo" config user.name test
git -C "$changed_repo" config user.email test@example.invalid
printf '%s\n' changed >> "$changed_repo/README.md"
(cd "$changed_repo" && env PATH="$MOCK/bin:$PATH" MOCK="$MOCK" ./scripts/dev-check.sh --changed) > "$work/changed-md.log" 2>&1
[[ -e "$changed_repo/markdown-called" ]]
printf '%s\n' changed >> "$changed_repo/scripts/notes.md"
(cd "$changed_repo" && env PATH="$MOCK/bin:$PATH" MOCK="$MOCK" ./scripts/dev-check.sh --changed) > "$work/changed-script.log" 2>&1
[[ -e "$changed_repo/isolated-called" ]]
printf '%s\n' changed >> "$changed_repo/crates/localdesk-app/src/lib.rs"
: > "$MOCK/dev-cargo.log"
(cd "$changed_repo" && DEV_CARGO_MODE=ok env PATH="$MOCK/bin:$PATH" MOCK="$MOCK" \
  ./scripts/dev-check.sh --changed) > "$work/changed-rust.log" 2>&1
grep -q 'clippy' "$MOCK/dev-cargo.log"
grep -q ' test ' "$MOCK/dev-cargo.log"
pass_case 'dev-check changed mode maps Markdown scripts and Rust'

printf '%s\n' changed >> "$changed_repo/crates/localdesk-app/src/中文.rs"
git -C "$changed_repo" add crates/localdesk-app/src/lib.rs
git -C "$changed_repo" -c user.name=test -c user.email=test@example.invalid commit -qm tracked
: > "$MOCK/dev-cargo.log"
"$changed_repo/scripts/dev-check.sh" --changed > "$work/changed-untracked.log" 2>&1
grep -q '^cargo test .* -p localdesk-app ' "$MOCK/dev-cargo.log"
pass_case 'dev-check detects untracked non-ASCII Rust paths'

route_case() {
  local path=$1 expected=$2 rc=0
  local repo="$work/route-${path//\//-}"
  cp -a "$dev_repo" "$repo"
  mkdir -p "$repo/$(dirname "$path")"
  echo changed > "$repo/$path"
  : > "$MOCK/dev-cargo.log"
  echo "Testing dev-check route $path"
  "$repo/scripts/dev-check.sh" --changed > "$work/route.log" 2>&1 || rc=$?
  if [[ $rc != "$expected" ]]; then cat "$work/route.log" >&2; return 1; fi
  case $path in
    crates/*/*)
      for pkg in localdesk-base localdesk-mid localdesk-app; do
        grep -q "^cargo test .* -p $pkg " "$MOCK/dev-cargo.log"
      done
      grep -q -- '--test architecture' "$MOCK/dev-cargo.log" ;;
    crates/*.rs|clippy.toml) grep -q '^cargo test .* --workspace ' "$MOCK/dev-cargo.log" ;;
    third_party/iced_tiny_skia/*)
      grep -q '^cargo test .* -p localdesk-desktop ' "$MOCK/dev-cargo.log"
      grep -q '^cargo test .* -p localdesk-app ' "$MOCK/dev-cargo.log"
      grep -q -- '--test architecture' "$MOCK/dev-cargo.log" ;;
    assets/*) [[ -e $repo/isolated-called ]]; grep -q ' -p localdesk-desktop ' "$MOCK/dev-cargo.log" ;;
    *) grep -Fq "$path" "$work/route.log" ;;
  esac
  pass_case "dev-check route $path rc=$rc"
}
route_case crates/pbt.rs 0
route_case clippy.toml 0
route_case crates/localdesk-base/src/lib.rs 0
route_case assets/icon.png 0
route_case third_party/iced_tiny_skia/src/lib.rs 0
route_case android/change.kt 1
route_case unknown.bin 1

mixed_repo="$work/route-mixed"
cp -a "$dev_repo" "$mixed_repo"
echo changed >> "$mixed_repo/README.md"
echo changed > "$mixed_repo/unknown.bin"
rc=0
"$mixed_repo/scripts/dev-check.sh" --changed > "$work/mixed.log" 2>&1 || rc=$?
if [[ $rc != 1 ]] || ! grep -Fxq 'ERROR: no gate mapped to unknown.bin' "$work/mixed.log"; then
  echo "ERROR: mixed README.md and unknown.bin must fail closed (rc=$rc)" >&2
  cat "$work/mixed.log" >&2
  exit 1
fi
pass_case 'dev-check rejects unknown.bin alongside README.md'

# Run the real CLI, verification and result parser. Stub only build tools, the
# release binary and the recursive script-test step in a throwaway repository.
hw_repo="$work/hardware"
git init -q "$hw_repo"
mkdir -p "$hw_repo/scripts/"{lib,tests}
cp "$ROOT/scripts/check.sh" "$hw_repo/scripts/"
cp "$ROOT/scripts/lib/"{check-gates.sh,check-win64-rsrc.py} "$hw_repo/scripts/lib/"
touch "$hw_repo/scripts/lib/check-markdown.py"
ln -s /bin/true "$hw_repo/scripts/tests/isolated-gates.sh"
cat > "$hw_repo/scripts/build-win64.sh" <<'WIN'
#!/usr/bin/env bash
set -eu
[[ ! -e "$LOCALDESK_WIN64_OUT_DIR/fake-poison.dll" ]]
mkdir -p "$LOCALDESK_WIN64_OUT_DIR"
touch "$LOCALDESK_WIN64_OUT_DIR/localdesk.exe"
python3 - "$LOCALDESK_WIN64_OUT_DIR/localdesk-desktop.exe" <<'PY'
# Synthetic PE32+, with real PNGs and a three-level resource tree.
import os, struct, sys, zlib
from pathlib import Path

fault = os.getenv('MOCK_RSRC')
def chunk(tag, data):
    return struct.pack('>I', len(data))+tag+data+struct.pack('>I', zlib.crc32(tag+data))

def png(n):
    ihdr = struct.pack('>IIBBBBB', n, n, 8, 6, 0, 0, 0)
    return (b'\x89PNG\r\n\x1a\n'+chunk(b'IHDR', ihdr)
            +chunk(b'IDAT', zlib.compress(bytes((4*n+1)*n)))+chunk(b'IEND', b''))

icons = {}
group = struct.pack('<HHH', 0, 1, 4)
for i, size in enumerate([16, 24, 32, 48], 1):
    frame = png(size)
    icons[i] = {1033: frame}
    group += struct.pack('<BBBBHHIH', size, size, 0, 0, 1, 32, len(frame), i)
level = 'requireAdministrator' if fault == 'admin' else 'asInvoker'
dpi = 'System' if fault == 'dpi' else 'PerMonitorV2'
manifest = f"""<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
<trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges>
<requestedExecutionLevel level="{level}" uiAccess="false"/>
</requestedPrivileges></security></trustInfo>
<application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings>
<dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">{dpi}</dpiAwareness>
</windowsSettings></application></assembly>"""
tree = {3: icons, 14: {1: {1033: group}}, 24: {1: {1033: manifest.encode()}}}
if fault in ('3', '14', '24'):
    del tree[int(fault)]
rsrc = bytearray()
def write(node):
    pos = len(rsrc)
    if isinstance(node, bytes):
        rsrc.extend(struct.pack('<IIII', 4096+pos+16, len(node), 0, 0)+node)
        rsrc.extend(bytes(-len(rsrc) % 4))
        return pos
    rsrc.extend(struct.pack('<14xH', len(node))+bytes(8*len(node)))
    for index, (key, child) in enumerate(node.items()):
        pointer = write(child)
        struct.pack_into('<II', rsrc, pos+16+index*8, key, pointer)
    return pos | (1 << 31)

write(tree)
header = bytearray(512)
header[:2] = b'MZ'
struct.pack_into('<I', header, 60, 128)
struct.pack_into('<4sHH12xHH', header, 128, b'PE\0\0', 0x8664, 1, 240, 0x22)
struct.pack_into('<H', header, 152, 0x20b)
struct.pack_into('<QII', header, 176, 0x140000000, 4096, 512)
struct.pack_into('<II4xH', header, 208, 8192, 512, 2)
struct.pack_into('<I16xII', header, 260, 16, 4096, len(rsrc))
size = (len(rsrc)+511) & ~511
struct.pack_into('<8sIIII12xI', header, 392, b'.rsrc', len(rsrc), 4096, size, 512, 0x40000040)
Path(sys.argv[1]).write_bytes(header+rsrc+bytes(size-len(rsrc)))
PY

touch "$LOCALDESK_WIN64_OUT_DIR"/{SDL2,avcodec-62,avdevice-62,avfilter-11,avformat-62,avutil-60,swresample-6,swscale-9}.dll
WIN
cat > "$MOCK/bin/x86_64-w64-mingw32-objdump" <<'PE'
#!/usr/bin/env bash
echo "DLL Name: kernel32.dll"
echo "Subsystem ${MOCK_SUBSYSTEM:-00000002}"
PE
cat > "$MOCK/bin/ldd" <<'LDD'
#!/usr/bin/env bash
[[ $1 == */release/localdesk-desktop ]] || exit 1
echo "libc.so.6 => /lib/libc.so.6"
echo "${MOCK_GUI_LINK-}"
LDD
chmod +x "$MOCK/bin/ldd"
cat > "$MOCK/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
set -eu
[[ ! -e "$CARGO_TARGET_DIR/stale.rlib" && ! -e "$TMPDIR/readonly" ]]
[[ ! -e "$LOCALDESK_WIN64_OUT_DIR/fake-poison.dll" ]]
printf '%s|%s|%s\n' "$CARGO_TARGET_DIR" "${RUSTC_WRAPPER-}" "${LOCALDESK_SCCACHE_MANAGED-}" >> "$MOCK/targets"
case "$1" in
  clippy) exit 0 ;;
  build)
    mkdir -p "$CARGO_TARGET_DIR/release"
    cat > "$CARGO_TARGET_DIR/release/localdesk" <<'VERIFY'
#!/usr/bin/env bash
echo "${*:3}" >> "$MOCK/hardware"
VERIFY
    chmod +x "$CARGO_TARGET_DIR/release/localdesk"
    cp "$CARGO_TARGET_DIR/release/localdesk" "$CARGO_TARGET_DIR/release/localdesk-desktop"
    ;;
  test)
    if [[ $* == *' --workspace' ]]; then
      cat "$MOCK/workspace"
      exit 0
    fi
    if [[ $* == 'test --locked --offline -p localdesk-app --bin localdesk viewer::display::toolbar_sdl_software_readback -- --exact --ignored --nocapture' ]]; then
      [[ $SDL_VIDEODRIVER == dummy ]]
      echo 'test result: ok. 1 passed; 0 failed;'
      exit 0
    fi
    if [[ $* == *toolbar_sdl_software_readback* ]]; then
      echo "ERROR: unexpected SDL readback command: $*" >&2
      exit 1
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

check=("$hw_repo/scripts/check.sh" --no-hw --no-android)
run_check_in_pty() {
  local slot=$1 log=$2 rc=0
  python3 - "$slot" "${check[@]}" > "$log" 2>&1 <<'PY' || rc=$?
import os
import pty
import select
import signal
import sys
import time

slot = sys.argv[1]
command = sys.argv[2:]
pid, fd = pty.fork()
if pid == 0:
    env = os.environ.copy()
    env['LOCALDESK_CHECK_SLOT_DIR'] = slot
    os.execvpe(command[0], command, env)

output = bytearray()
deadline = time.monotonic() + 10
while True:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        try:
            os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)
        sys.stdout.buffer.write(bytes(output))
        raise SystemExit(124)
    ready, _, _ = select.select([fd], [], [], min(remaining, 0.25))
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
raise SystemExit(os.waitstatus_to_exitcode(status))
PY
  return "$rc"
}
# Shield real paths from destructive commands even if validation regresses.
mkdir "$work/protected" "$work/shield"
echo intact > "$work/protected/sentinel"
ln -s "$work/protected" "$work/slot-link"
ln -s "$work/protected/sentinel" "$work/slot-linked.lock"
for tool in rm chmod mkdir; do
  ln -s /bin/false "$work/shield/$tool"
done
for bad in '' "$HOME" /var/tmp/localdesk-dev-inner /var/tmp/other \
    /var/tmp/localdesk-check-slot-1000/../bad "$work/slot-a..b" "$work/slot-link" "$work/slot-linked"; do
  rc=0
  PATH="$work/shield:$PATH" LOCALDESK_CHECK_SLOT_DIR="$bad" "${check[@]}" > "$work/unsafe.log" 2>&1 || rc=$?
  [[ $rc == 2 ]]
  grep -Fq "ERROR: refusing unsafe LOCALDESK_CHECK_SLOT_DIR=$bad" "$work/unsafe.log"
  [[ $(cat "$work/protected/sentinel") == intact && -L "$work/slot-link" && -L "$work/slot-linked.lock" ]]
done
pass_case 'unsafe paths and symlinked slots or locks fail closed'

reject_desktop() {
  local reason=$1 rc=0
  shift
  env "$@" LOCALDESK_CHECK_SLOT_DIR="$work/slot-desktop" "${check[@]}" > "$work/desktop.log" 2>&1 || rc=$?
  echo "desktop guard $* rc=$rc"
  if [[ $rc == 0 ]] || ! grep -F "$reason" "$work/desktop.log"; then
    cat "$work/desktop.log" >&2
    echo "FAILED to reject $*" >&2
    exit 1
  fi
}
reject_desktop 'expected Windows GUI' MOCK_SUBSYSTEM=00000003
pass_case 'desktop console subsystem rejected'
for defect in '3:missing RT_ICON' '14:missing RT_GROUP_ICON' '24:missing RT_MANIFEST' 'dpi:missing PerMonitorV2' 'admin:forbidden requireAdministrator'; do
  reject_desktop "PE resources: ${defect#*:}" "MOCK_RSRC=${defect%%:*}"
  pass_case "Windows resource defect rejected: ${defect#*:}"
done
for lib in libgtk-3.so.0 libSDL2-2.0.so.0; do
  reject_desktop 'forbidden desktop linkage' MOCK_GUI_LINK="$lib"
done
pass_case 'desktop GTK and SDL2 linkage rejected'

dirty="$work/slot-dirty"
mkdir -p "$dirty"/{tmp/readonly,target,win64}
touch "$dirty"/{tmp/readonly/stale,target/stale.rlib,win64/fake-poison.dll}
chmod 0444 "$dirty"/{tmp/readonly/stale,target/stale.rlib,win64/fake-poison.dll}
chmod 0555 "$dirty"/{tmp/readonly,target,win64}
: > "$MOCK/targets"
run_check_in_pty "$dirty" "$work/dirty.log" || { cat "$work/dirty.log" >&2; exit 1; }
grep -Fq '8/8 bundled DLLs' "$work/dirty.log"
grep -Fq "$dirty/target|" "$MOCK/targets"
[[ ! -e $dirty && -f $dirty.lock && ! -s $dirty.lock ]]
pass_case 'PTY check wipes read-only artifacts and poison DLLs before building and on exit'

busy="$work/slot-busy"
mkdir "$busy"
echo intact > "$busy/sentinel.txt"
exec 8>"$busy.lock"
flock -n 8
for mode in concurrent nested; do
  wrapper=()
  if [[ $mode == nested ]]; then
    wrapper=(RUSTC_WRAPPER="$MOCK/bin/sccache" LOCALDESK_SCCACHE_MANAGED=1)
  fi
  : > "$MOCK/targets"; : > "$MOCK/sccache.log"
  timeout 10 "${cache_env[@]}" "${wrapper[@]}" LOCALDESK_CHECK_SLOT_DIR="$busy" \
    "${check[@]}" 8>&- > "$work/busy.log" 2>&1
  random=$(sed -n 's/.*random isolated directory: \([^ ]*\) (sccache disabled)$/\1/p' "$work/busy.log")
  [[ $random =~ ^/var/tmp/localdesk-check\.[[:alnum:]]{8}$ && ! -e $random ]]
  [[ $(sort -u "$MOCK/targets") == "$random/target||" && ! -s "$MOCK/sccache.log" ]]
  [[ $(cat "$busy/sentinel.txt") == intact && ! -e $busy/target ]]
  pass_case "$mode check falls back without blocking, wrapping cargo or leaving artifacts"
done
exec 8>&-

: > "$MOCK/endpoints"
"${cache_env[@]}" LOCALDESK_CHECK_SLOT_DIR="$work/slot-fd" SCCACHE_DIR="$work/cache-b" \
  SPAWN_DAEMON=1 "${check[@]}" > "$work/fd.log" 2>&1
daemon=$(cat "$MOCK/daemon.pid")
kill -0 "$daemon"
rc=0
flock -n "$work/slot-fd.lock" true || rc=$?
kill "$daemon"
wait "$daemon" 2>/dev/null || true
[[ $rc == 0 && ! -e "$work/slot-fd" ]]
pass_case 'live sccache daemon does not retain the slot lock'
read -r action size uds_b tmp < "$MOCK/endpoints"
[[ $action == --start-server && $size == 2G && $uds_b != "$uds_a" ]]
[[ $uds_b == "$runtime_dir"/localdesk-sccache-$(id -u)-*.sock && ${#uds_b} -lt 100 && $uds_b != "$work/"* ]]
pass_case 'distinct cache directories select distinct short sockets'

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
  env -u CUDA_VISIBLE_DEVICES ZERO_TEST="$zero" "$hw_repo/scripts/check.sh" --hw-full --no-android \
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

# Android gates are explicit and fail closed when the toolchain is absent.
missing_home="$work/no-android-home"
mkdir -p "$missing_home"
rc=0
HOME="$missing_home" env -u JAVA_HOME -u ANDROID_HOME -u ANDROID_SDK_ROOT \
  "$hw_repo/scripts/check.sh" --no-hw > "$work/android-missing.log" 2>&1 || rc=$?
[[ $rc != 0 ]]
grep -Fq 'ERROR: JDK 17 is required' "$work/android-missing.log"
if grep -Fq 'SKIP:' "$work/android-missing.log"; then exit 1; fi
pass_case 'missing Android toolchain fails without a skip'
HOME="$missing_home" env -u JAVA_HOME -u ANDROID_HOME -u ANDROID_SDK_ROOT \
  "$hw_repo/scripts/check.sh" --no-hw --no-android > "$work/android-skip.log" 2>&1
grep -Fq 'SKIP: android gates disabled by --no-android' "$work/android-skip.log"
pass_case '--no-android is an explicit visible skip'

mkdir -p "$hw_repo/android/app/build/test-results/testDebugUnitTest" "$work/fake-jdk/bin" "$work/fake-sdk"/{platforms/android-35,ndk/27.1.12297006}
ln -sf /bin/true "$work/fake-jdk/bin/java"
printf '%s\n' '#!/bin/sh' 'echo javac 17.0.1' > "$work/fake-jdk/bin/javac"
chmod +x "$work/fake-jdk/bin/javac"
rc=0
JAVA_HOME="$work/fake-jdk" ANDROID_HOME="$work/missing" \
  "$hw_repo/scripts/check.sh" --no-hw > "$work/sdk-missing.log" 2>&1 || rc=$?
[[ $rc == 1 ]]
grep -Fq 'ERROR: Android SDK is required' "$work/sdk-missing.log"
if grep -Fq 'SKIP:' "$work/sdk-missing.log"; then exit 1; fi
pass_case 'missing SDK with working JDK fails before builds'
cat > "$hw_repo/android/gradlew" <<'GRADLE'
#!/usr/bin/env bash
set -eu
[[ $* == *--offline* && $* == *:app:testDebugUnitTest* && $* == *:app:lintDebug* ]]
[[ $* == *-Dlocaldesk.e2e.required=true* && $* == *"-Dlocaldesk.e2e.hostBin=$CARGO_TARGET_DIR/release/localdesk"* ]]
[[ $* == *:app:assembleDebug* && $* == *-Dlocaldesk.e2e.requireHw=false* ]]
[[ $LOCALDESK_ANDROID_TARGET_DIR == */android-target ]]
mkdir -p app/build/test-results/testDebugUnitTest app/build/outputs/apk/debug
echo apk > app/build/outputs/apk/debug/app-debug.apk
count=${MOCK_COUNT:-112}
{
  printf '<testsuite name="mock.LiveHostJnaE2eTest" tests="%s" failures="0" errors="0" skipped="%s">\n' "$count" "${MOCK_SKIP:-0}"
  for ((i=0; i<count; i++)); do
    if ((i == 0)); then echo '<testcase name="liveNvenc"/>'; else echo "<testcase name=\"test$i\"/>"; fi
  done
  echo '</testsuite>'
} > app/build/test-results/testDebugUnitTest/TEST-mock.xml
exit "${MOCK_GRADLE_EXIT:-0}"
GRADLE
cat > "$hw_repo/android/verify-apk-16kb.sh" <<'APK'
#!/usr/bin/env bash
set -eu
[[ $1 == android/app/build/outputs/apk/debug/app-debug.apk && -s $1 ]]
exit "${MOCK_APK_EXIT:-0}"
APK
chmod +x "$hw_repo/android/gradlew" "$hw_repo/android/verify-apk-16kb.sh"
printf '%s\n' 'android/app/build/' > "$hw_repo/.gitignore"
rc=0
MOCK_GRADLE_EXIT=17 JAVA_HOME="$work/fake-jdk" ANDROID_HOME="$work/fake-sdk" \
  "$hw_repo/scripts/check.sh" --no-hw > "$work/android-gradle-fail.log" 2>&1 || rc=$?
[[ $rc == 17 ]]
pass_case 'Android Gradle failure is propagated'
rc=0
MOCK_COUNT=0 JAVA_HOME="$work/fake-jdk" ANDROID_HOME="$work/fake-sdk" \
  "$hw_repo/scripts/check.sh" --no-hw > "$work/android-junit-bad.log" 2>&1 || rc=$?
[[ $rc != 0 ]]
grep -Fq 'ERROR: Android JUnit tests=0' "$work/android-junit-bad.log"
pass_case 'empty Android JUnit is rejected'
rc=0
MOCK_SKIP=1 JAVA_HOME="$work/fake-jdk" ANDROID_HOME="$work/fake-sdk" \
  "$hw_repo/scripts/check.sh" --no-hw > "$work/android-skipped.log" 2>&1 || rc=$?
[[ $rc != 0 ]]
grep -Fq 'ERROR: Android JUnit tests=112 failures=0 errors=0 skipped=1' "$work/android-skipped.log"
pass_case 'skipped Android JUnit is rejected'
JAVA_HOME="$work/fake-jdk" ANDROID_HOME="$work/fake-sdk" \
  "$hw_repo/scripts/check.sh" --no-hw > "$work/android-good.log" 2>&1
grep -Fq 'PASS: android passed=112 skipped=0' "$work/android-good.log"
pass_case 'Android JUnit success is counted and visible'

rc=0
MOCK_APK_EXIT=33 JAVA_HOME="$work/fake-jdk" ANDROID_HOME="$work/fake-sdk" \
  "$hw_repo/scripts/check.sh" --no-hw > "$work/android-apk.log" 2>&1 || rc=$?
[[ $rc == 33 ]]
pass_case 'Android APK failure is propagated'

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

markdown_case 'unclosed fence' 1 'unclosed Markdown fence' <<'MD'
~~~md
[broken](missing.md)
MD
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
  if [[ $scope == workspace ]]; then
    assert_tests_ran workspace < "$MOCK/workspace" > "$work/positive.log"
    grep -Fxq 'PASS: workspace passed=924' "$work/positive.log"
  else
    assert_tests_ran "$scope" <<< 'test result: ok. 1 passed; 0 failed;' > "$work/positive.log"
    grep -Fxq "PASS: $scope passed=1" "$work/positive.log"
  fi
  pass_case "$scope zero rc=$rc positive rc=0"
done
for fault in missing zero; do
  if [[ $fault == missing ]]; then
    head -n -2 "$MOCK/workspace" > "$work/incomplete"
  else
    sed '$s/42 passed/0 passed/' "$MOCK/workspace" > "$work/incomplete"
  fi
  if assert_tests_ran workspace < "$work/incomplete" 2> "$work/incomplete.log"; then exit 1; fi
  grep -q 'web_js passed=0' "$work/incomplete.log"
  pass_case "workspace rejects $fault web_js"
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
[[ -d $runtime_dir ]]
snapshot_host_sockets after
comm -13 "$work/host-sockets.before" "$work/host-sockets.after" > "$work/new-sockets"
if [[ -s $work/new-sockets ]]; then
  echo 'ERROR: new host sockets:' >&2
  cat "$work/new-sockets" >&2
  exit 1
fi
while read -r inode path; do
  if [[ -e $path && $(stat -c '%i' -- "$path") != "$inode" ]]; then
    echo "ERROR: replaced host socket: $path" >&2
    exit 1
  fi
done < "$work/host-inodes.before"
pass_case 'runtime sandbox survives nested cleanup without new or replaced host sockets'
echo "PASS: isolated-gates passed=$passed"
