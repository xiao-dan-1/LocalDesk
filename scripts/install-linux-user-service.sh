#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
TEMPLATE_PATH="${SCRIPT_DIR}/localdesk-host.service"
TARGET_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
TARGET_PATH="${TARGET_DIR}/localdesk-host.service"
BIN_PATH="${REPO_ROOT}/target/release/localdesk"
EXTRA_ARGS=""
MODE="dry-run"

usage() {
  cat <<'EOF'
Usage: install-linux-user-service.sh [--dry-run | --install] [--bin PATH] [--args "ARGS"]

Non-destructively renders or installs the systemd user unit for `localdesk host`.
This script NEVER runs `systemctl --user enable` or `systemctl --user start` automatically.

Options:
  --dry-run       Print rendered unit and target path without modifying files (default)
  --install       Write unit file to ~/.config/systemd/user/localdesk-host.service
  --bin PATH      Path to localdesk binary (default: <repo>/target/release/localdesk)
  --args "ARGS"   Extra arguments appended after `host` (e.g. "--monitor 0")
  -h, --help      Show this help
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

EXEC_LINE="${BIN_PATH} host"
if [[ -n "${EXTRA_ARGS}" ]]; then
  EXEC_LINE="${EXEC_LINE} ${EXTRA_ARGS}"
fi

RENDERED="$(sed "s|^ExecStart=.*$|ExecStart=${EXEC_LINE}|" "${TEMPLATE_PATH}")"

if [[ "${MODE}" == "dry-run" ]]; then
  echo "[dry-run] Target unit path: ${TARGET_PATH}"
  echo "[dry-run] Binary path: ${BIN_PATH}"
  echo "--- rendered unit ---"
  printf '%s\n' "${RENDERED}"
  echo "--- manual activation (not executed) ---"
  echo "systemctl --user daemon-reload"
  echo "systemctl --user enable --now localdesk-host.service"
  exit 0
fi

mkdir -p "${TARGET_DIR}"
if [[ -e "${TARGET_PATH}" ]]; then
  BACKUP_PATH="${TARGET_PATH}.bak.$(date +%Y%m%d%H%M%S)"
  cp -p "${TARGET_PATH}" "${BACKUP_PATH}"
  echo "Backed up existing unit to ${BACKUP_PATH}"
fi

printf '%s\n' "${RENDERED}" > "${TARGET_PATH}"
echo "Installed systemd user unit to ${TARGET_PATH}"
echo "Run the following manually when ready to enable/start:"
echo "  systemctl --user daemon-reload"
echo "  systemctl --user enable --now localdesk-host.service"
