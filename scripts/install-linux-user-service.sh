#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
TEMPLATE_PATH="${SCRIPT_DIR}/localdesk-host.service"
AUTOLOCK_TEMPLATE_PATH="${SCRIPT_DIR}/localdesk-autolock.service"
TARGET_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
TARGET_PATH="${TARGET_DIR}/localdesk-host.service"
AUTOLOCK_TARGET_PATH="${TARGET_DIR}/localdesk-autolock.service"
BIN_PATH="${REPO_ROOT}/target/release/localdesk"
EXTRA_ARGS=""
WITH_AUTOLOCK="false"
MODE="dry-run"

usage() {
  cat <<'EOF'
Usage: install-linux-user-service.sh [--dry-run | --install] [--with-autolock] [--bin PATH] [--args "ARGS"]

Non-destructively renders or installs the systemd user unit(s) for `localdesk host --unattended`.
This script NEVER runs `systemctl --user enable` or `systemctl --user start` automatically.

Options:
  --dry-run        Print rendered unit(s) and target path(s) without modifying files (default)
  --install        Write unit file(s) under ~/.config/systemd/user/
  --with-autolock  Also render/install localdesk-autolock.service (lock screen after auto-login)
  --bin PATH       Path to localdesk binary (default: <repo>/target/release/localdesk)
  --args "ARGS"    Extra arguments appended after `host --unattended` (e.g. "--bind 0.0.0.0:9443")
  -h, --help       Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run)
      MODE="dry-run"
      shift
      ;;
    --install)
      MODE="install"
      shift
      ;;
    --with-autolock)
      WITH_AUTOLOCK="true"
      shift
      ;;
    --bin)
      [[ $# -ge 2 ]] || { echo "error: --bin requires a path" >&2; exit 2; }
      BIN_PATH="$2"
      shift 2
      ;;
    --args)
      [[ $# -ge 2 ]] || { echo "error: --args requires a string" >&2; exit 2; }
      EXTRA_ARGS="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ ! -f "${TEMPLATE_PATH}" ]]; then
  echo "error: service template not found at ${TEMPLATE_PATH}" >&2
  exit 1
fi
if [[ "${WITH_AUTOLOCK}" == "true" && ! -f "${AUTOLOCK_TEMPLATE_PATH}" ]]; then
  echo "error: autolock template not found at ${AUTOLOCK_TEMPLATE_PATH}" >&2
  exit 1
fi

RENDERED="$(python3 - "$TEMPLATE_PATH" "$BIN_PATH" "$EXTRA_ARGS" <<'UNIT'
import shlex, sys, unicodedata
from pathlib import Path

template, binary, args = sys.argv[1:]
if not binary or any(unicodedata.category(c) == "Cc" for c in binary + args):
    raise SystemExit("error: empty --bin or control character in --bin/--args")

def quote(value):
    escaped = value.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%").replace("$", "$$")
    return f'"{escaped}"'

command = [quote(binary), "host", "--unattended", *map(quote, shlex.split(args))]
for line in Path(template).read_text().splitlines():
    print("ExecStart=" + " ".join(command) if line.startswith("ExecStart=") else line)
UNIT
)"

if [[ "${MODE}" == "dry-run" ]]; then
  echo "[dry-run] Target unit path: ${TARGET_PATH}"
  echo "[dry-run] Binary path: ${BIN_PATH}"
  echo "--- rendered localdesk-host.service ---"
  printf '%s\n' "${RENDERED}"
  if [[ "${WITH_AUTOLOCK}" == "true" ]]; then
    echo "[dry-run] Target autolock unit path: ${AUTOLOCK_TARGET_PATH}"
    echo "--- rendered localdesk-autolock.service ---"
    cat "${AUTOLOCK_TEMPLATE_PATH}"
  fi
  echo "--- manual activation (not executed) ---"
  echo "systemctl --user daemon-reload"
  if [[ "${WITH_AUTOLOCK}" == "true" ]]; then
    echo "systemctl --user enable --now localdesk-host.service"
    echo "systemctl --user enable localdesk-autolock.service"
  else
    echo "systemctl --user enable --now localdesk-host.service"
  fi
  exit 0
fi

[[ -f "$BIN_PATH" && -x "$BIN_PATH" ]] || { echo 'error: --bin must be executable' >&2; exit 1; }
mkdir -p "$TARGET_DIR"
tmp=
trap 'if [[ -n $tmp ]]; then rm -f -- "$tmp"; fi' EXIT
install_unit() {
  tmp=$(mktemp "$TARGET_DIR/.unit.XXXXXXXX")
  cat > "$tmp"
  mv -fT -- "$tmp" "$1"
  tmp=
}
if [[ -e "${TARGET_PATH}" ]]; then
  BACKUP_PATH="${TARGET_PATH}.bak.$(date +%Y%m%d%H%M%S)"
  cp -p "${TARGET_PATH}" "${BACKUP_PATH}"
  echo "Backed up existing unit to ${BACKUP_PATH}"
fi

install_unit "$TARGET_PATH" <<< "$RENDERED"
echo "Installed systemd user unit to ${TARGET_PATH}"

if [[ "${WITH_AUTOLOCK}" == "true" ]]; then
  if [[ -e "${AUTOLOCK_TARGET_PATH}" ]]; then
    AUTOLOCK_BACKUP="${AUTOLOCK_TARGET_PATH}.bak.$(date +%Y%m%d%H%M%S)"
    cp -p "${AUTOLOCK_TARGET_PATH}" "${AUTOLOCK_BACKUP}"
    echo "Backed up existing autolock unit to ${AUTOLOCK_BACKUP}"
  fi
  install_unit "$AUTOLOCK_TARGET_PATH" < "$AUTOLOCK_TEMPLATE_PATH"
  echo "Installed systemd user autolock unit to ${AUTOLOCK_TARGET_PATH}"
fi

echo "Run the following manually when ready to enable/start:"
echo "  systemctl --user daemon-reload"
if [[ "${WITH_AUTOLOCK}" == "true" ]]; then
  echo "  systemctl --user enable --now localdesk-host.service"
  echo "  systemctl --user enable localdesk-autolock.service"
else
  echo "  systemctl --user enable --now localdesk-host.service"
fi
