#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
source "$ROOT/scripts/lib/check-gates.sh"

usage() {
  cat <<'USAGE'
Usage:
  ./scripts/dev-check.sh [--changed]
  ./scripts/dev-check.sh -p <crate> [--bin <bin> | --lib] [--no-clippy] [-- <filter>...]
  ./scripts/dev-check.sh --all
  ./scripts/dev-check.sh --tune-bin
  ./scripts/dev-check.sh --clean

The default and --changed modes check files changed from HEAD. The -p mode
runs clippy and tests for one crate. --tune-bin builds the incremental
dev-release profile. --clean removes only the approved inner-loop directory.
USAGE
}

dev_target_dir="${LOCALDESK_DEV_TARGET_DIR:-/var/tmp/localdesk-dev-inner}"
mode=changed
package=
bin=
lib=0
no_clippy=0
filters=()

while (($#)); do
  case $1 in
    --help|-h)
      usage
      exit 0
      ;;
    --changed)
      mode=changed
      ;;
    --all)
      [[ $mode == changed ]] || { echo "ERROR: --all cannot be combined with another mode" >&2; exit 2; }
      mode=all
      ;;
    --tune-bin)
      [[ $mode == changed ]] || { echo "ERROR: --tune-bin cannot be combined with another mode" >&2; exit 2; }
      mode=tune-bin
      ;;
    --clean)
      [[ $mode == changed ]] || { echo "ERROR: --clean cannot be combined with another mode" >&2; exit 2; }
      mode=clean
      ;;
    -p)
      (($# >= 2)) || { echo "ERROR: -p requires a crate" >&2; exit 2; }
      [[ $mode == changed ]] || { echo "ERROR: -p cannot be combined with another mode" >&2; exit 2; }
      package=$2
      mode=package
      shift
      ;;
    --bin)
      (($# >= 2)) || { echo "ERROR: --bin requires a binary name" >&2; exit 2; }
      bin=$2
      shift
      ;;
    --lib)
      lib=1
      ;;
    --no-clippy)
      no_clippy=1
      ;;
    --)
      shift
      filters=("$@")
      break
      ;;
    -* )
      echo "ERROR: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      echo "ERROR: unexpected argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

if [[ -n $bin && $lib == 1 ]]; then
  echo "ERROR: --bin and --lib are mutually exclusive" >&2
  exit 2
fi
if [[ $mode != package && ( -n $package || -n $bin || $lib == 1 || $no_clippy == 1 || ${#filters[@]} > 0 ) ]]; then
  echo "ERROR: package options require -p" >&2
  exit 2
fi

is_safe_clean_target() {
  local target=$1
  [[ $target != *..* ]] || return 1
  [[ $(dirname -- "$target") == /var/tmp ]] || return 1
  [[ $target == /var/tmp/localdesk-dev-inner || $target == /var/tmp/localdesk-dev-inner.* ]]
}

if [[ $mode == clean ]]; then
  if ! is_safe_clean_target "$dev_target_dir"; then
    echo "ERROR: refusing to clean unsafe LOCALDESK_DEV_TARGET_DIR=$dev_target_dir" >&2
    exit 2
  fi
  rm -rf -- "$dev_target_dir"
  echo "Cleaned $dev_target_dir"
  exit 0
fi

work=$(mktemp -d /var/tmp/localdesk-dev-check.XXXXXXXX)
cleanup_work() {
  if [[ -n ${work:-} && "$work" == /var/tmp/localdesk-dev-check.* && -d "$work" ]]; then
    chmod -R u+w -- "$work" 2>/dev/null || true
    rm -rf -- "$work"
  fi
}
trap cleanup_work EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

export CARGO_TARGET_DIR="$dev_target_dir"
export CARGO_INCREMENTAL=1
unset CARGO_ENCODED_RUSTFLAGS RUST_TEST_THREADS RUSTC_WRAPPER
export RUSTFLAGS="${RUSTFLAGS:-} -D warnings"
mkdir -p "$CARGO_TARGET_DIR"

run_diff_checks() {
  git diff --check
  git diff --cached --check
}

run_markdown_check() {
  python3 "$ROOT/scripts/lib/check-markdown.py"
}

run_package_check() {
  local scope=$1
  local pkg=$2
  local test_args=(--locked --offline -p "$pkg")
  if [[ -n $bin ]]; then
    test_args+=(--bin "$bin")
  elif [[ $lib == 1 ]]; then
    test_args+=(--lib)
  fi
  if (( ! no_clippy )); then
    cargo clippy --locked --offline -p "$pkg" --all-targets -- -D warnings
  fi
  if ((${#filters[@]})); then
    test_args+=(-- "${filters[@]}")
  fi
  run_checked_tests "$scope" "${test_args[@]}"
}

run_workspace_check() {
  cargo clippy --workspace --all-targets --locked --offline -- -D warnings
  run_checked_tests workspace --locked --offline --workspace
}

run_changed_check() {
  local -a changed_files=()
  git diff --name-only --no-renames -z HEAD > "$work/paths"
  git ls-files -z --others --exclude-standard >> "$work/paths"
  mapfile -d '' -t changed_files < "$work/paths"
  run_diff_checks
  if ((${#changed_files[@]} == 0)); then
    echo "No changed files found. Diff checks passed, no Rust tests were selected."
    return 0
  fi

  local need_markdown=0 need_scripts=0 need_all=0 need_android=0
  local -a unmapped=()
  declare -A packages=()
  local path pkg
  for path in "${changed_files[@]}"; do
    if [[ $path == *.md ]]; then need_markdown=1; fi
    case $path in
      scripts/*) need_scripts=1 ;;
      android/*)
        echo "ERROR: $path requires Android gates. Run ./scripts/check.sh" >&2
        need_android=1 ;;
      third_party/iced_tiny_skia/*) packages[localdesk-desktop]=1; packages[localdesk-app]=1 ;;
      assets/*) packages[localdesk-desktop]=1; packages[localdesk-app]=1; need_scripts=1 ;;
      Cargo.toml|Cargo.lock|clippy.toml|.cargo/config.toml) need_all=1 ;;
      crates/*/*)
        pkg=${path#crates/}
        pkg=${pkg%%/*}
        packages["$pkg"]=1
        ;;
      crates/*.rs) need_all=1 ;;
      *.md) ;; # Handled above, including Markdown inside other routes.
      *) unmapped+=("$path") ;;
    esac
  done
  if (( ${#unmapped[@]} )); then
    printf 'ERROR: no gate mapped to %s\n' "${unmapped[@]}" >&2
    return 1
  fi
  if (( need_android )); then return 1; fi
  if (( need_all )); then
    run_markdown_check
    run_workspace_check
  elif (( need_markdown )); then
    run_markdown_check
  fi
  if (( need_scripts )); then
    "$ROOT/scripts/tests/isolated-gates.sh"
  fi
  if (( ! need_all && ${#packages[@]} )); then
    cargo metadata --no-deps --offline --format-version=1 > "$work/metadata.json"
    python3 - "$work/metadata.json" "${!packages[@]}" > "$work/affected" <<'PYDEPS'
import json, sys
from pathlib import Path

packages = json.loads(Path(sys.argv[1]).read_text())["packages"]
deps = {p["name"]: {d["name"] for d in p["dependencies"]} for p in packages}
affected = set(sys.argv[2:])
if unknown := affected - deps.keys():
    raise SystemExit(f"unmapped crate paths: {sorted(unknown)}")
while extra := {name for name, uses in deps.items() if uses & affected} - affected:
    affected.update(extra)
print(*sorted(affected), sep="\n")
PYDEPS
    run_checked_tests architecture --locked --offline -p localdesk-app --test architecture
    while read -r pkg; do
      run_package_check "$pkg" "$pkg"
    done < "$work/affected"
  fi
  echo "PASS: changed-file checks completed"
}

case $mode in
  changed)
    run_changed_check
    ;;
  package)
    run_diff_checks
    run_package_check "$package" "$package"
    ;;
  all)
    run_diff_checks
    run_markdown_check
    run_workspace_check
    "$ROOT/scripts/tests/isolated-gates.sh"
    ;;
  tune-bin)
    run_diff_checks
    started=$SECONDS
    cargo build --profile dev-release --locked --offline --bin localdesk
    elapsed=$((SECONDS - started))
    binary="$(cd "$CARGO_TARGET_DIR" && pwd)/dev-release/localdesk"
    [[ -x $binary ]] || { echo "ERROR: expected tuning binary missing: $binary" >&2; exit 1; }
    echo "PASS: dev-release build ${elapsed}s"
    echo "TUNING_BINARY: $binary"
    ;;
  *)
    echo "ERROR: unsupported mode $mode" >&2
    exit 2
    ;;
esac
