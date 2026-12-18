#!/usr/bin/env bash
# LocalSync 构建入口：桌面端走 Cargo，Android 复用 tools/android/build-apk.sh。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/common.sh
source "$SCRIPT_DIR/common.sh"

usage() {
    cat <<'EOF'
用法：scripts/build.sh [选项]

构建当前主机的桌面端或 Android 包（默认桌面 debug）。

选项：
  -r, --release        release 构建
  -d, --debug          debug 构建（默认）
  -t, --target <目标>  desktop（默认）| android | all
      --offline        设置 CARGO_NET_OFFLINE=true，禁止 cargo 访问网络
  -h, --help           显示本条帮助

说明：
  - desktop：构建 localsync-ui 与 localsync-cli，产物在 target/<profile>/；
  - android：调用 tools/android/build-apk.sh 组装 APK，产物在 target/apk/localsync.apk，
    需要 ANDROID_HOME、ANDROID_NDK_HOME、Android build-tools 35.0.0 与 JDK 17；
  - 桌面端只支持当前主机平台（Windows / Linux）。
EOF
}

PROFILE="debug"
TARGET="desktop"
OFFLINE=0

while [ $# -gt 0 ]; do
    case "$1" in
        -r|--release) PROFILE="release" ;;
        -d|--debug) PROFILE="debug" ;;
        -t|--target)
            [ $# -ge 2 ] || die "--target 需要参数"
            TARGET="$2"
            shift
            ;;
        --target=*) TARGET="${1#*=}" ;;
        --offline) OFFLINE=1 ;;
        -h|--help) usage; exit 0 ;;
        *)
            printf '未知参数：%s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

validate_target "$TARGET"
if [ "$OFFLINE" -eq 1 ]; then
    export CARGO_NET_OFFLINE=true
fi

build_desktop() {
    local args=(build --package localsync-ui --package localsync-cli --bins)
    if [ "$PROFILE" = "release" ]; then
        args+=(--release)
    fi
    log "构建桌面端（$PROFILE）"
    (cd "$REPO_ROOT" && cargo "${args[@]}")
}

build_android() {
    local args=()
    if [ "$PROFILE" = "release" ]; then
        args+=(--release)
    fi
    log "构建 Android APK（$PROFILE）"
    (cd "$REPO_ROOT" && bash tools/android/build-apk.sh "${args[@]}")
}

case "$TARGET" in
    desktop) build_desktop ;;
    android) build_android ;;
    all)
        build_desktop
        build_android
        ;;
esac
