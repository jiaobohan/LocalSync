#!/usr/bin/env bash
# LocalSync 门禁入口：按 doc/Dev.md 第三节执行四条门禁。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=scripts/common.sh
source "$SCRIPT_DIR/common.sh"

usage() {
    cat <<'EOF'
用法：scripts/check.sh [选项] [阶段...]

按 doc/Dev.md 第三节执行门禁（默认四条全跑，且默认离线）。

阶段：
  fmt       cargo fmt --all -- --check
  clippy    cargo clippy --workspace --all-targets -- -D warnings
  test      cargo test --workspace
  build     cargo build --workspace --all-targets

选项：
      --online     不传 --offline（CI 首次拉取依赖时使用）
      --offline    显式启用离线模式（默认）
  -h, --help       显示本条帮助

示例：
  scripts/check.sh                  # 四条门禁
  scripts/check.sh clippy test      # 只跑指定阶段
  scripts/check.sh --online         # 联网解析依赖
EOF
}

OFFLINE=1
STAGES=()

while [ $# -gt 0 ]; do
    case "$1" in
        fmt|clippy|test|build) STAGES+=("$1") ;;
        --online) OFFLINE=0 ;;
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

if [ "${#STAGES[@]}" -eq 0 ]; then
    STAGES=(fmt clippy test build)
fi

run_fmt() {
    log "cargo fmt --all -- --check"
    (cd "$REPO_ROOT" && cargo fmt --all -- --check)
}

run_clippy() {
    local args=(clippy --workspace --all-targets)
    if [ "$OFFLINE" -eq 1 ]; then
        args+=(--offline)
    fi
    args+=(-- -D warnings)
    log "cargo ${args[*]}"
    (cd "$REPO_ROOT" && cargo "${args[@]}")
}

run_test() {
    local args=(test --workspace)
    if [ "$OFFLINE" -eq 1 ]; then
        args+=(--offline)
    fi
    log "cargo ${args[*]}"
    (cd "$REPO_ROOT" && cargo "${args[@]}")
}

run_build() {
    local args=(build --workspace --all-targets)
    if [ "$OFFLINE" -eq 1 ]; then
        args+=(--offline)
    fi
    log "cargo ${args[*]}"
    (cd "$REPO_ROOT" && cargo "${args[@]}")
}

for stage in "${STAGES[@]}"; do
    "run_$stage"
done

log "门禁通过：${STAGES[*]}"
