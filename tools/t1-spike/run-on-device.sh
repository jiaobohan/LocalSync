#!/usr/bin/env bash
# T1 探针的设备侧辅助脚本（一次性）。用法见 README.md。
set -euo pipefail

cd "$(dirname "$0")"

SDK="${ANDROID_HOME:-${LOCALAPPDATA:-$HOME/AppData/Local}/Android/Sdk}"
ADB="${ADB:-$SDK/platform-tools/adb.exe}"
PACKAGE="dev.localsync.t1"
ACTIVITY="$PACKAGE/android.app.NativeActivity"
SHARED="/sdcard/LocalSyncT1"
APP_DIR="/storage/emulated/0/Android/data/$PACKAGE/files/probe"

require_device() {
    if ! "$ADB" devices | tail -n +2 | grep -q "device$"; then
        echo "没有已授权的 adb 设备；先插线并在手机上允许 USB 调试。" >&2
        exit 1
    fi
}

case "${1:-}" in
    install)
        require_device
        "$ADB" install -r -t target/debug/apk/localsync-t1.apk
        "$ADB" shell appops set "$PACKAGE" MANAGE_EXTERNAL_STORAGE allow || true
        "$ADB" shell pm grant "$PACKAGE" android.permission.POST_NOTIFICATIONS || true
        "$ADB" logcat -c || true
        "$ADB" shell am force-stop "$PACKAGE"
        "$ADB" shell am start -n "$ACTIVITY"
        ;;
    start)
        require_device
        "$ADB" shell am start -n "$ACTIVITY"
        ;;
    report)
        require_device
        "$ADB" shell cat "$APP_DIR/probe-report.txt"
        ;;
    external)
        require_device
        "$ADB" shell "mkdir -p $SHARED/adb-sub && echo t1 > $SHARED/adb-a.txt && mv $SHARED/adb-a.txt $SHARED/adb-b.txt && echo t1 > $SHARED/adb-sub/adb-c.txt && rm $SHARED/adb-b.txt"
        echo "已在 $SHARED 制造 create / rename / delete"
        ;;
    screenshot)
        require_device
        mkdir -p target
        "$ADB" exec-out screencap -p > target/t1-screen.png
        echo "已保存 target/t1-screen.png"
        ;;
    log)
        require_device
        "$ADB" logcat -d \
            "AndroidRuntime:E" "libc:F" "DEBUG:F" "Slint:V" "*:S"
        ;;
    *)
        echo "用法：$0 {install|start|report|external|screenshot|log}" >&2
        exit 2
        ;;
esac
