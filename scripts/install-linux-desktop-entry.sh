#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
mode=--dry-run
bin="$root/target/release/localdesk-desktop"
if [[ -x "$HOME/.local/bin/localdesk-desktop" ]]; then bin="$HOME/.local/bin/localdesk-desktop"; fi
icon="$root/assets/localdesk.svg"
data=${XDG_DATA_HOME:-$HOME/.local/share}
apps="$data/applications"
icons="$data/icons"
while (($#)); do
  case $1 in
    --dry-run|--install|--uninstall) mode=$1 ;;
    --bin|--icon|--applications-dir|--icons-dir)
      if [[ -z ${2-} || $2 =~ [[:cntrl:]] ]]; then
        echo "ERROR: empty path or control character for $1" >&2
        exit 2
      fi
      case $1 in
        --bin) bin=$2 ;;
        --icon) icon=$2 ;;
        --applications-dir) apps=$2 ;;
        --icons-dir) icons=$2 ;;
      esac
      shift ;;
    *) echo 'Usage: install-linux-desktop-entry.sh [--dry-run|--install|--uninstall] [--bin PATH] [--icon PATH] [--applications-dir DIR] [--icons-dir DIR]' >&2; exit 2 ;;
  esac
  shift
done
for path in "$bin" "$icon" "$apps" "$icons"; do
  if [[ $path =~ [[:cntrl:]] ]]; then echo 'ERROR: control character in path' >&2; exit 2; fi
done
entry="$apps/localdesk-desktop.desktop"
images="$icons/hicolor/scalable/apps"
image="$images/localdesk.svg"
if [[ $mode == --uninstall ]]; then
  rm -f -- "$entry" "$image"
  exit 0
fi
tmp=$(mktemp -d)
new_entry='' new_icon=''
cleanup() {
  if [[ -n $new_entry ]]; then rm -f -- "$new_entry"; fi
  if [[ -n $new_icon ]]; then rm -f -- "$new_icon"; fi
  rm -rf -- "$tmp"
}
trap cleanup EXIT
file="$tmp/localdesk-desktop.desktop"
python3 - "$root/scripts/localdesk-desktop.desktop" "$bin" > "$file" <<'PY'
import os, pathlib, sys
template, path = sys.argv[1:]
path = os.path.abspath(path)
# Escape Exec quoting first, then the Desktop Entry string layer.
bs = chr(92)
quoted = ''.join(bs+c if c in (bs, '"', '$', chr(96)) else c for c in path)
value = quoted.replace(bs, bs*2).replace('%', '%%')
print(pathlib.Path(template).read_text(encoding='utf-8').replace(
    'Exec=localdesk-desktop', 'Exec="'+value+'"'), end='')
PY
if command -v desktop-file-validate >/dev/null; then desktop-file-validate "$file"; fi
if [[ $mode == --dry-run ]]; then
  printf 'Dry run: %s\nIcon: %s -> %s\n' "$entry" "$icon" "$image"
  cat "$file"
  exit 0
fi
if [[ ! -f $bin || ! -x $bin || ! -f $icon || ! -r $icon ]]; then
  echo 'ERROR: executable or SVG icon missing' >&2
  exit 1
fi
mkdir -p -- "$apps" "$images"
new_entry=$(mktemp -- "$apps/.localdesk.XXXXXXXX")
new_icon=$(mktemp -- "$images/.localdesk.XXXXXXXX")
install -m 0644 -- "$file" "$new_entry"
install -m 0644 -- "$icon" "$new_icon"
mv -fT -- "$new_icon" "$image"
mv -fT -- "$new_entry" "$entry"
