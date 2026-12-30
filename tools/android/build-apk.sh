#!/usr/bin/env bash
# Android APK 组装（M8）：cargo-ndk 出 .so，build-tools 组包，不走 Gradle。
#
# 用法：tools/android/build-apk.sh [--release] [--offline]
#   - 需要 ANDROID_HOME 与 ANDROID_NDK_HOME；
#   - 调试签名默认用 ~/.android/debug.keystore，可用 ANDROID_DEBUG_KEYSTORE 覆盖；
#   - release 签名必须设置 ANDROID_KEYSTORE、ANDROID_KEY_ALIAS、ANDROID_KEYSTORE_PASS
#     （ANDROID_KEY_PASS 可选，默认与 KeyStore 密码相同）；
#   - 产物 target/apk/localsync.apk（不入库）。
#
# 只用 javac + d8 出 classes.dex、aapt2 编译资源并出清单、zipalign 做 16 KB 页面段对齐，
# 因此 Java 胶水的源码必须在 crates/platform/android/java 下（Kotlin 需要额外编译器）。
set -euo pipefail

cd "$(dirname "$0")/../.."

SDK="${ANDROID_HOME:?请设置 ANDROID_HOME 指向 Android SDK}"
NDK="${ANDROID_NDK_HOME:-${ANDROID_NDK:-}}"
if [ -z "$NDK" ]; then
    echo "请设置 ANDROID_NDK_HOME（skia-bindings 也依赖 ANDROID_NDK）" >&2
    exit 1
fi

BUILD_TOOLS="$SDK/build-tools/35.0.0"
JAR="$SDK/platforms/android-35/android.jar"
D8="$BUILD_TOOLS/d8.bat"; [ -f "$D8" ] || D8="$BUILD_TOOLS/d8"
AAPT2="$BUILD_TOOLS/aapt2.exe"; [ -f "$AAPT2" ] || AAPT2="$BUILD_TOOLS/aapt2"
ZIPALIGN="$BUILD_TOOLS/zipalign.exe"; [ -f "$ZIPALIGN" ] || ZIPALIGN="$BUILD_TOOLS/zipalign"
APKSIGNER="$BUILD_TOOLS/apksigner.bat"; [ -f "$APKSIGNER" ] || APKSIGNER="$BUILD_TOOLS/apksigner"
JAVAC="javac"
if [ -n "${JAVA_HOME:-}" ] && [ -x "$JAVA_HOME/bin/javac" ]; then
    JAVAC="$JAVA_HOME/bin/javac"
fi
PROFILE_ARGS=()
OUT="target/apk"
PROFILE_DIR="debug"
OFFLINE=0
for arg in "$@"; do
    case "$arg" in
        --release|-r) PROFILE_ARGS+=(--release); PROFILE_DIR="release" ;;
        --offline) OFFLINE=1 ;;
        *) echo "未知参数：$arg" >&2; exit 2 ;;
    esac
done
if [ "$OFFLINE" -eq 1 ]; then
    export CARGO_NET_OFFLINE=true
fi

if [ "$PROFILE_DIR" = "release" ]; then
    KEYSTORE="${ANDROID_KEYSTORE:-}"
    if [ -z "$KEYSTORE" ]; then
        echo "release 签名需要设置 ANDROID_KEYSTORE（release 签名库路径，不得使用调试签名库）" >&2
        exit 1
    fi
    KEY_ALIAS="${ANDROID_KEY_ALIAS:-}"
    if [ -z "$KEY_ALIAS" ]; then
        echo "release 签名需要设置 ANDROID_KEY_ALIAS" >&2
        exit 1
    fi
    if [ -z "${ANDROID_KEYSTORE_PASS:-}" ]; then
        echo "release 签名需要设置 ANDROID_KEYSTORE_PASS" >&2
        exit 1
    fi
    if [ -z "${ANDROID_KEY_PASS:-}" ]; then
        ANDROID_KEY_PASS="$ANDROID_KEYSTORE_PASS"
        export ANDROID_KEY_PASS
    fi
    KS_PASS_ARG="env:ANDROID_KEYSTORE_PASS"
    KEY_PASS_ARG="env:ANDROID_KEY_PASS"
    if [ ! -f "$KEYSTORE" ]; then
        echo "缺少 release 签名库：$KEYSTORE（检查 ANDROID_KEYSTORE）" >&2
        exit 1
    fi
else
    KEYSTORE="${ANDROID_DEBUG_KEYSTORE:-$HOME/.android/debug.keystore}"
    KEY_ALIAS="androiddebugkey"
    KS_PASS_ARG="pass:android"
    KEY_PASS_ARG="pass:android"
    if [ ! -f "$KEYSTORE" ]; then
        echo "缺少调试签名库：$KEYSTORE（或用 ANDROID_DEBUG_KEYSTORE 指定）" >&2
        exit 1
    fi
fi

rm -rf "$OUT"
mkdir -p "$OUT/classes" "$OUT/dex" "$OUT/jniLibs" "$OUT/assets/doc"
cp LICENSE "$OUT/assets/LICENSE"
cp THIRD-PARTY-NOTICES.md "$OUT/assets/THIRD-PARTY-NOTICES.md"
cp README.md "$OUT/assets/README.md"
cp README.en.md "$OUT/assets/README.en.md"
cp AGENTS.md "$OUT/assets/AGENTS.md"
cp CHANGELOG.md "$OUT/assets/CHANGELOG.md"
cp -R doc/. "$OUT/assets/doc/"

export ANDROID_NDK_HOME="$NDK"
export ANDROID_NDK="$NDK"
export ANDROID_PLATFORM="android-35"
# android-build 在部分环境找不到 SDK 平台，显式给出 else 会 panic。
export ANDROID_JAR="$JAR"
export ANDROID_D8_JAR="$BUILD_TOOLS/lib/d8.jar"
# NDK r27 默认 4 KB；漏掉这里真机 16 KB 页面会拒绝加载。
# 已有相同标志时不重复追加，避免 RUSTFLAGS 差异让 Cargo 误判 skia-bindings 指纹失效。
PAGE_FLAG="-C link-arg=-Wl,-z,max-page-size=16384"
case " ${RUSTFLAGS:-} " in
    *"max-page-size=16384"*) ;;
    *) export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$PAGE_FLAG" ;;
esac
# 已有本地 Skia 预编译包缓存时可显式指定根目录（<目录>/<tag>/skia-binaries-<key>.tar.gz）：
# skia-bindings 支持 file:// URL，无需另起 HTTP 服务。
if [ -z "${SKIA_BINARIES_URL:-}" ] && [ -n "${LOCALSYNC_SKIA_CACHE_DIR:-}" ]; then
    export SKIA_BINARIES_URL="file://${LOCALSYNC_SKIA_CACHE_DIR%/}/{tag}/skia-binaries-{key}.tar.gz"
fi

echo "==> cargo ndk build"
cargo ndk -t arm64-v8a --platform 30 build -p localsync-ui --lib "${PROFILE_ARGS[@]}"
# cargo-ndk 的 -o 会走 JSON 协议名，这里直接按 target 目录取产物更稳。
mkdir -p "$OUT/jniLibs/arm64-v8a"
cp "target/aarch64-linux-android/$PROFILE_DIR/liblocalsync_ui_app.so" "$OUT/jniLibs/arm64-v8a/"

echo "==> javac + d8"
# shellcheck disable=SC2046
"$JAVAC" -encoding UTF-8 -source 8 -target 8 -Xlint:-options -classpath "$JAR" \
    -d "$OUT/classes" $(find crates/platform/android/java -name '*.java')
# shellcheck disable=SC2046
"$D8" --lib "$JAR" --min-api 30 --output "$OUT/dex" $(find "$OUT/classes" -name '*.class')

echo "==> aapt2 compile + link"
RES_DIR="crates/ui/android/res"
if [ ! -d "$RES_DIR" ]; then
    echo "缺少 Android 资源目录：$RES_DIR" >&2
    exit 1
fi
"$AAPT2" compile --dir "$RES_DIR" -o "$OUT/resources.zip"
AAPT2_LINK=(
    link -o "$OUT/base.apk" -I "$JAR"
    --manifest crates/ui/android/AndroidManifest.xml
    --min-sdk-version 30 --target-sdk-version 35
    -A "$OUT/assets"
)
if [ "$PROFILE_DIR" = "debug" ]; then
    AAPT2_LINK+=(--debug-mode)
fi
AAPT2_LINK+=("$OUT/resources.zip")
"$AAPT2" "${AAPT2_LINK[@]}"

echo "==> 组装 classes.dex 与 jniLibs"
python - "$OUT/base.apk" "$OUT/dex/classes.dex" "$OUT/jniLibs" "$OUT/unsigned.apk" <<'PY'
import os
import sys
import zipfile

base, dex, libs, out = sys.argv[1:5]
with zipfile.ZipFile(base) as src, zipfile.ZipFile(out, "w") as dst:
    for item in src.infolist():
        dst.writestr(item, src.read(item.filename), compress_type=item.compress_type)
    # classes.dex 必须在 APK 根目录；.so 保持未压缩，交给 zipalign 做页面段对齐。
    dst.write(dex, "classes.dex", compress_type=zipfile.ZIP_STORED)
    for abi in sorted(os.listdir(libs)):
        for name in sorted(os.listdir(os.path.join(libs, abi))):
            path = os.path.join(libs, abi, name)
            dst.write(path, "lib/%s/%s" % (abi, name), compress_type=zipfile.ZIP_STORED)
PY

echo "==> zipalign + apksigner"
"$ZIPALIGN" -f -P 16 4 "$OUT/unsigned.apk" "$OUT/aligned.apk"
"$APKSIGNER" sign --ks "$KEYSTORE" --ks-pass "$KS_PASS_ARG" --key-pass "$KEY_PASS_ARG" \
    --ks-key-alias "$KEY_ALIAS" --out "$OUT/localsync.apk" "$OUT/aligned.apk"
"$APKSIGNER" verify "$OUT/localsync.apk"

echo "APK: $OUT/localsync.apk"
