#!/usr/bin/env bash
# T1 通知 / 前台服务探针的构建脚本：javac + d8 + aapt2 + zipalign + apksigner，
# 不依赖 Gradle（本机 Gradle 8.2 / AGP 组合对 SDK 35 不友好）。
set -euo pipefail
cd "$(dirname "$0")"

SDK="${ANDROID_HOME:-${LOCALAPPDATA:-$HOME/AppData/Local}/Android/Sdk}"
BT="$SDK/build-tools/35.0.0"
JAR="$SDK/platforms/android-35/android.jar"
JAVAC="${JAVA_HOME:-}"; JAVAC="${JAVAC:+$JAVAC/bin/}javac"
D8="$BT/d8.bat"; [ -f "$D8" ] || D8="$BT/d8"
AAPT2="$BT/aapt2.exe"; [ -f "$AAPT2" ] || AAPT2="$BT/aapt2"
ZIPALIGN="$BT/zipalign.exe"; [ -f "$ZIPALIGN" ] || ZIPALIGN="$BT/zipalign"
APKSIGNER="$BT/apksigner.bat"; [ -f "$APKSIGNER" ] || APKSIGNER="$BT/apksigner"
KEYSTORE="${ANDROID_DEBUG_KEYSTORE:-$HOME/.android/debug.keystore}"

OUT=out
rm -rf "$OUT"
mkdir -p "$OUT/classes" "$OUT/dex"

# shellcheck disable=SC2046
"$JAVAC" -encoding UTF-8 -source 8 -target 8 -Xlint:-options -classpath "$JAR" -d "$OUT/classes" \
    $(find src -name '*.java')

# shellcheck disable=SC2046
"$D8" --lib "$JAR" --min-api 30 --output "$OUT/dex" \
    $(find "$OUT/classes" -name '*.class')

"$AAPT2" link -o "$OUT/base.apk" -I "$JAR" --manifest AndroidManifest.xml \
    --min-sdk-version 30 --target-sdk-version 35

cp "$OUT/base.apk" "$OUT/unsigned.apk"
# 没有 zip 命令：用 Python 的 zipfile 把 classes.dex 放进 APK 根目录。
python - "$OUT/unsigned.apk" "$OUT/dex/classes.dex" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "a") as archive:
    archive.write(sys.argv[2], "classes.dex")
PY
"$ZIPALIGN" -f -p 4 "$OUT/unsigned.apk" "$OUT/aligned.apk"

if [ ! -f "$KEYSTORE" ]; then
    echo "缺少 debug keystore：$KEYSTORE" >&2
    exit 1
fi
"$APKSIGNER" sign --ks "$KEYSTORE" --ks-pass pass:android --key-pass pass:android \
    --ks-key-alias androiddebugkey --out "$OUT/t1notify.apk" "$OUT/aligned.apk"

echo "APK: $OUT/t1notify.apk"
