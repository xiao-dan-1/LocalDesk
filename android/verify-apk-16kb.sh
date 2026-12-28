#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
tools="${ANDROID_HOME:?Set ANDROID_HOME}/build-tools/35.0.0"
apk="${1:?Usage: verify-apk-16kb.sh app.apk}"
[[ "$apk" == *.apk && -s "$apk" ]] || { echo 'FAIL: missing APK'; exit 1; }
python3 "$(dirname "$0")/check-native.py" "$apk"
"$tools/zipalign" -c -P 16 4 "$apk"
"$tools/apksigner" verify --verbose "$apk"
echo "PASS: zipalign -P 16, signature and native libraries"
