#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
cd "$(dirname "$0")/.."
: "${ANDROID_HOME:?Set ANDROID_HOME to your Android SDK}"
tc="$ANDROID_HOME/ndk/27.1.12297006/toolchains/llvm/prebuilt/linux-x86_64/bin"
export CC_aarch64_linux_android="$tc/aarch64-linux-android26-clang"
export AR_aarch64_linux_android="$tc/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
export CARGO_TARGET_DIR="${LOCALDESK_ANDROID_TARGET_DIR:-$PWD/target/android-shell}"
out="$PWD/android/app/build"
jni="$out/rustJniLibs/arm64-v8a"
mkdir -p "$jni" "$out/hostJniLib"
lib=liblocaldesk_ffi.so
# Inherited flags override the Android 16 KiB linker settings in .cargo/config.toml.
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
# Cargo appends arrays from --config to the target's existing linker options.
build=(cargo build --locked --offline --release -p localdesk-ffi
  --config 'target.aarch64-linux-android.rustflags=["-D","warnings"]'
  --config 'build.rustflags=["-D","warnings"]')
"${build[@]}" --lib --target aarch64-linux-android
cp "$CARGO_TARGET_DIR/aarch64-linux-android/release/$lib" "$jni/"
python3 android/check-native.py "$jni/$lib"
"${build[@]}" --lib
cp "$CARGO_TARGET_DIR/release/$lib" "$out/hostJniLib/"
"${build[@]}" --features cli --bin uniffi-bindgen
dest="$out/generated/source/uniffi/main/kotlin"
binding="$dest/uniffi/localdesk_ffi/localdesk_ffi.kt"
"$CARGO_TARGET_DIR/release/uniffi-bindgen" generate --library "$jni/$lib" \
  --language kotlin --config android/uniffi.toml --no-format --out-dir "$dest" 2>&1 | tee "$out/bindgen.log"
if grep -Eiq 'warning|old-style|ignor(ed|ing).*config' "$out/bindgen.log" || grep -Fq JavaLangRefCleaner "$binding"; then
  echo 'FAIL: invalid UniFFI Android configuration' >&2
  exit 1
fi
for marker in AndroidSystemCleaner android.system.SystemCleaner Build.VERSION_CODES.UPSIDE_DOWN_CAKE @RequiresApi UniffiJnaCleaner; do
  grep -Fq "$marker" "$binding" || { echo "FAIL: missing $marker" >&2; exit 1; }
done
echo 'PASS: AndroidSystemCleaner and JNA fallback'
