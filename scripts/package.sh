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
  - Windows：dist/localsync-<版本>-windows-<arch>.zip（含两个 exe、setup-firewall.ps1、LICENSE、
             THIRD-PARTY-NOTICES.md、README.md / README.en.md、AGENTS.md、CHANGELOG.md 与 doc/ 全部文档）
  - Linux：  dist/localsync-<版本>-linux-<arch>.tar.gz（含两个可执行文件、LICENSE、
             THIRD-PARTY-NOTICES.md、README.md / README.en.md、AGENTS.md、CHANGELOG.md 与 doc/ 全部文档）
             dist/localsync_<版本>_<deb 架构>.deb（需要 dpkg-deb；同一组文档装入
             /usr/share/doc/localsync）
  - Android：dist/localsync-<版本>-android-arm64-v8a.apk

环境变量：
  DIST_DIR              覆盖输出目录（默认 <仓库>/dist）
  LOCALSYNC_MAINTAINER  deb 包的 Maintainer 字段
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
    require_file "$REPO_ROOT/THIRD-PARTY-NOTICES.md"
    require_file "$REPO_ROOT/README.md"
    require_file "$REPO_ROOT/README.en.md"
    require_file "$REPO_ROOT/AGENTS.md"
    require_file "$REPO_ROOT/CHANGELOG.md"
    require_file "$REPO_ROOT/doc/UserGuide.md"

    pkg_name="localsync-${VERSION}-${os}-${arch}${PROFILE_SUFFIX}"
    stage_root="$REPO_ROOT/target/package"
    stage="$stage_root/$pkg_name"
    rm -rf "$stage"
    mkdir -p "$stage"
    cp "$ui_bin" "$stage/localsync-ui$ext"
    cp "$cli_bin" "$stage/localsync$ext"
    chmod +x "$stage/localsync-ui$ext" "$stage/localsync$ext"
    cp "$REPO_ROOT/LICENSE" "$stage/LICENSE"
    cp "$REPO_ROOT/THIRD-PARTY-NOTICES.md" "$stage/THIRD-PARTY-NOTICES.md"
    cp "$REPO_ROOT/README.md" "$stage/README.md"
    cp "$REPO_ROOT/README.en.md" "$stage/README.en.md"
    cp "$REPO_ROOT/AGENTS.md" "$stage/AGENTS.md"
    cp "$REPO_ROOT/CHANGELOG.md" "$stage/CHANGELOG.md"
    mkdir -p "$stage/doc"
    cp -R "$REPO_ROOT/doc/." "$stage/doc/"
    if [ "$os" = "windows" ]; then
        require_file "$REPO_ROOT/scripts/windows/setup-firewall.ps1"
        cp "$REPO_ROOT/scripts/windows/setup-firewall.ps1" "$stage/setup-firewall.ps1"
    fi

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
        log "已打包：${archive#"$REPO_ROOT"/}"
        package_linux_deb "$arch" "$pkg_name"
        return
    fi
    log "已打包：${archive#"$REPO_ROOT"/}"
}

package_linux_deb() {
    local arch="$1" pkg_name="$2"
    local deb_arch
    case "$arch" in
        x86_64) deb_arch="amd64" ;;
        aarch64) deb_arch="arm64" ;;
        *) die "不支持的 Debian 架构：$arch（仅支持 x86_64 / aarch64）" ;;
    esac
    command -v dpkg-deb >/dev/null 2>&1 || die "缺少 dpkg-deb（Linux deb 打包需要 dpkg-deb）"
    local desktop="$REPO_ROOT/crates/ui/assets/localsync.desktop"
    local icon="$REPO_ROOT/crates/ui/assets/icon.svg"
    require_file "$desktop"
    require_file "$icon"

    local deb_version="$VERSION"
    if [ "$PROFILE" = "debug" ]; then
        deb_version="${VERSION}~debug"
    fi
    local deb_root="$REPO_ROOT/target/package/${pkg_name}-deb"
    rm -rf "$deb_root"
    mkdir -p "$deb_root/DEBIAN" \
        "$deb_root/usr/bin" \
        "$deb_root/usr/share/applications" \
        "$deb_root/usr/share/icons/hicolor/scalable/apps" \
        "$deb_root/usr/share/doc/localsync/doc"
    install -m 0755 "$REPO_ROOT/target/$PROFILE_DIR/localsync-ui" "$deb_root/usr/bin/localsync-ui"
    install -m 0755 "$REPO_ROOT/target/$PROFILE_DIR/localsync" "$deb_root/usr/bin/localsync"
    install -m 0644 "$desktop" "$deb_root/usr/share/applications/localsync.desktop"
    install -m 0644 "$icon" "$deb_root/usr/share/icons/hicolor/scalable/apps/localsync.svg"
    install -m 0644 "$REPO_ROOT/LICENSE" "$deb_root/usr/share/doc/localsync/copyright"
    install -m 0644 "$REPO_ROOT/THIRD-PARTY-NOTICES.md" "$deb_root/usr/share/doc/localsync/THIRD-PARTY-NOTICES.md"
    install -m 0644 "$REPO_ROOT/README.md" "$deb_root/usr/share/doc/localsync/README.md"
    install -m 0644 "$REPO_ROOT/README.en.md" "$deb_root/usr/share/doc/localsync/README.en.md"
    install -m 0644 "$REPO_ROOT/AGENTS.md" "$deb_root/usr/share/doc/localsync/AGENTS.md"
    install -m 0644 "$REPO_ROOT/CHANGELOG.md" "$deb_root/usr/share/doc/localsync/CHANGELOG.md"
    cp -R "$REPO_ROOT/doc/." "$deb_root/usr/share/doc/localsync/doc/"
    chmod -R u=rwX,go=rX "$deb_root/usr/share/doc/localsync/doc"

    local installed_kb
    installed_kb="$(du -sk "$deb_root/usr" | cut -f1)"
    local maintainer="${LOCALSYNC_MAINTAINER:-LocalSync contributors <localsync@localhost>}"
    cat > "$deb_root/DEBIAN/control" <<EOF
Package: localsync
Version: $deb_version
Architecture: $deb_arch
Maintainer: $maintainer
Section: net
Priority: optional
Installed-Size: $installed_kb
Depends: libc6, libgcc-s1, libfontconfig1
Description: LAN peer-to-peer file synchronization
 LocalSync synchronizes directories between Android, Windows and Debian
 devices on the same local network. It provides strict and loose sync modes.
EOF
    chmod 0644 "$deb_root/DEBIAN/control"

    mkdir -p "$DIST_DIR"
    local deb="$DIST_DIR/localsync_${deb_version}_${deb_arch}.deb"
    rm -f "$deb"
    dpkg-deb --root-owner-group --build "$deb_root" "$deb" >/dev/null
    log "已打包：${deb#"$REPO_ROOT"/}"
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
