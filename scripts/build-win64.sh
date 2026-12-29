#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SDK_DIR="$ROOT/.win-sdk"
FFMPEG_DIR="$SDK_DIR/ffmpeg"
SDL2_DIR="$SDK_DIR/sdl2/x86_64-w64-mingw32"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
OUT_DIR="${LOCALDESK_WIN64_OUT_DIR:-$ROOT/dist/localdesk-win64}"
TARGET=x86_64-pc-windows-gnu

if [[ ! -d "$FFMPEG_DIR/include" || ! -d "$SDL2_DIR/lib" ]]; then
  echo "ERROR: Missing .win-sdk/ffmpeg or .win-sdk/sdl2. Run SDK setup first." >&2
  exit 1
fi

export PATH="$HOME/.cargo/bin:$PATH"
export FFMPEG_INCLUDE_DIR="$FFMPEG_DIR/include"
export FFMPEG_LIBS_DIR="$FFMPEG_DIR/lib"
export FFMPEG_LINK_MODE="dynamic"
export BINDGEN_EXTRA_CLANG_ARGS_x86_64_pc_windows_gnu="--target=x86_64-pc-windows-gnu -isystem /usr/x86_64-w64-mingw32/include"
export RUSTFLAGS="-L $SDL2_DIR/lib ${RUSTFLAGS:-}"

# Keep Clippy, tests and the release build on the same Windows SDK and linker settings.
if [[ ${1:-} == --clippy-only ]]; then
  exec cargo clippy --target "$TARGET" --workspace --all-targets --locked --offline \
    --manifest-path "$ROOT/Cargo.toml" -- -D warnings
fi

if [[ ${1:-} == --check-tests ]]; then
  cargo check --target "$TARGET" --locked --offline --workspace --tests \
    --manifest-path "$ROOT/Cargo.toml"
fi

cargo build \
  --locked \
  --offline \
  --release \
  --manifest-path "$ROOT/Cargo.toml" \
  --target "$TARGET" \
  --bin localdesk --bin localdesk-desktop

EXE="$CARGO_TARGET_DIR/$TARGET/release/localdesk.exe"
# Only the original bundle directory is disposable. Never recursively clear
# an arbitrary path supplied by the caller.
if [[ "$OUT_DIR" == "$ROOT/dist/localdesk-win64" ]]; then
  rm -rf -- "$OUT_DIR"
fi
mkdir -p "$OUT_DIR"
DESKTOP="$CARGO_TARGET_DIR/$TARGET/release/localdesk-desktop.exe"
cp "$EXE" "$DESKTOP" "$OUT_DIR/"
cp "$ROOT/scripts/"install-win11-{logon-task,shortcuts}.ps1 "$OUT_DIR/"
cp "$SDL2_DIR/bin/SDL2.dll" "$OUT_DIR/SDL2.dll"
cp "$FFMPEG_DIR"/bin/*.dll "$OUT_DIR/"

# Copy any non-system MinGW runtime DLLs referenced by either executable (e.g., libgcc_s_seh-1.dll).
while IFS= read -r dll; do
  if [[ -n "$dll" && ! -f "$OUT_DIR/$dll" ]]; then
    src="$(x86_64-w64-mingw32-gcc -print-file-name="$dll" || true)"
    if [[ -n "$src" && -f "$src" ]]; then
      cp "$src" "$OUT_DIR/$dll"
    else
      found="$(find /usr/lib/gcc/x86_64-w64-mingw32 /usr/x86_64-w64-mingw32 -name "$dll" 2>/dev/null | head -n 1 || true)"
      if [[ -n "$found" ]]; then
        cp "$found" "$OUT_DIR/$dll"
      fi
    fi
  fi
done < <(x86_64-w64-mingw32-objdump -p "$EXE" "$DESKTOP" | awk '/DLL Name:/ { print $3 }')

ls -lh "$OUT_DIR"
echo "WIN64_BUNDLE_READY: $OUT_DIR"
