#!/usr/bin/env bash
# LocalSync 打包入口：构建并把可分发产物放进 dist/。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/common.sh
source "$SCRIPT_DIR/common.sh"

usage() {
    cat <<'EOF'
用法：scripts/package.sh [选项]

构建并打包当前主机的桌面端（默认 release）或 Android APK 到 dist/。

选项：
  -r, --release        release 构建（默认）
  -d, --debug          debug 构建，产物文件名带 -debug
  -t, --target <目标>  desktop（默认）| android | all
      --no-build       跳过构建，直接打包已有产物
      --offline        设置 CARGO_NET_OFFLINE=true，禁止 cargo 访问网络
  -h, --help           显示本条帮助

产物：
  - Windows：dist/localsync-<版本>-windows-<arch>.zip（含两个 exe 与 LICENSE）
  - Linux：  dist/localsync-<版本>-linux-<arch>.tar.gz（含两个可执行文件与 LICENSE）
  - Android：dist/localsync-<版本>-android-arm64-v8a.apk

环境变量：
  DIST_DIR             覆盖输出目录（默认 <仓库>/dist）
EOF
}

PROFILE="release"
TARGET="desktop"
DO_BUILD=1
OFFLINE=0
DIST_DIR="${DIST_DIR:-$REPO_ROOT/dist}"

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
        --no-build) DO_BUILD=0 ;;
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
cd "$REPO_ROOT"

if [ "$PROFILE" = "release" ]; then
    PROFILE_DIR="release"
    PROFILE_ARG="--release"
    PROFILE_SUFFIX=""
else
    PROFILE_DIR="debug"
    PROFILE_ARG="--debug"
    PROFILE_SUFFIX="-debug"
fi

VERSION="$(workspace_version)"
[ -n "$VERSION" ] || die "无法从 Cargo.toml 读取 workspace.package.version"

if [ "$DO_BUILD" -eq 1 ]; then
    build_args=(--target "$TARGET" "$PROFILE_ARG")
    if [ "$OFFLINE" -eq 1 ]; then
        build_args+=(--offline)
    fi
    "$SCRIPTS_DIR/build.sh" "${build_args[@]}"
fi

require_file() {
    if [ ! -f "$1" ]; then
        die "缺少构建产物：${1#"$REPO_ROOT"/}（先去掉 --no-build 重新构建）"
    fi
}

package_desktop() {
    local os arch ext stage_root pkg_name stage archive
    os="$(host_os)" || die "桌面打包只支持 Windows 与 Linux 主机"
    arch="$(host_arch)"
    ext=""
    if [ "$os" = "windows" ]; then
        ext=".exe"
    fi

    local ui_bin="$REPO_ROOT/target/$PROFILE_DIR/localsync-ui$ext"
    local cli_bin="$REPO_ROOT/target/$PROFILE_DIR/localsync$ext"
    require_file "$ui_bin"
    require_file "$cli_bin"
    require_file "$REPO_ROOT/LICENSE"

    pkg_name="localsync-${VERSION}-${os}-${arch}${PROFILE_SUFFIX}"
    stage_root="$REPO_ROOT/target/package"
    stage="$stage_root/$pkg_name"
    rm -rf "$stage"
    mkdir -p "$stage"
    cp "$ui_bin" "$stage/localsync-ui$ext"
    cp "$cli_bin" "$stage/localsync$ext"
    chmod +x "$stage/localsync-ui$ext" "$stage/localsync$ext"
    cp "$REPO_ROOT/LICENSE" "$stage/LICENSE"

    mkdir -p "$DIST_DIR"
    if [ "$os" = "windows" ]; then
        archive="$DIST_DIR/$pkg_name.zip"
        local python_bin
        python_bin="$(resolve_python)" || die "打包 Windows zip 需要 Python 3（可用 PYTHON 指定解释器）"
        "$python_bin" - "$stage_root" "$pkg_name" "$archive" <<'PY'
import os
import sys
import zipfile

base, root, archive = sys.argv[1:4]
source = os.path.join(base, root)
with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for dirpath, dirnames, filenames in os.walk(source):
        dirnames.sort()
        for name in sorted(filenames):
            full = os.path.join(dirpath, name)
            rel = os.path.relpath(full, base).replace(os.sep, "/")
            zf.write(full, rel)
PY
    else
        archive="$DIST_DIR/$pkg_name.tar.gz"
        tar -czf "$archive" -C "$stage_root" "$pkg_name"
    fi
    log "已打包：${archive#"$REPO_ROOT"/}"
}

package_android() {
    local apk="$REPO_ROOT/target/apk/localsync.apk"
    require_file "$apk"
    local name="localsync-${VERSION}-android-arm64-v8a${PROFILE_SUFFIX}.apk"
    mkdir -p "$DIST_DIR"
    cp "$apk" "$DIST_DIR/$name"
    log "已打包：${DIST_DIR#"$REPO_ROOT"/}/$name"
}

case "$TARGET" in
    desktop) package_desktop ;;
    android) package_android ;;
    all)
        package_desktop
        package_android
        ;;
esac
