#!/usr/bin/env python3
"""LocalSync 许可合规检查。

读取 `cargo metadata`，确认工作区各 crate 的许可字段为 GPL-3.0-only，并检查
全部解析到的第三方依赖许可表达式都至少包含一个允许的许可选项。
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

PROJECT_LICENSE = "GPL-3.0-only"
LICENSE_TEXT_MARKER = "GNU GENERAL PUBLIC LICENSE"
LICENSE_VERSION_MARKER = "Version 3, 29 June 2007"

# 允许的许可标识：与 GPLv3 兼容的宽松许可，以及本项目自身的 GPL-3.0-only。
# Slint 的三选一表达式经 GPL-3.0-only 分支满足，商业许可不在允许集合内。
ALLOWED_LICENSES = frozenset(
    {
        "0BSD",
        "Apache-2.0",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "BSL-1.0",
        "CC0-1.0",
        "GPL-3.0-only",
        "ISC",
        "MIT",
        "MIT-0",
        "Unicode-3.0",
        "Unlicense",
        "Zlib",
    }
)
ALLOWED_EXCEPTIONS = frozenset({"LLVM-exception"})

_TOKEN_RE = re.compile(r"\(|\)|[A-Za-z0-9][A-Za-z0-9.+\-]*")


class ExpressionError(ValueError):
    """许可表达式无法解析。"""


def tokenize(expression: str) -> list[str]:
    # 历史元数据用 `/` 表示多选一（例如 `MIT/Apache-2.0`），按 OR 处理。
    normalized = expression.replace("/", " OR ")
    tokens = _TOKEN_RE.findall(normalized)
    return tokens


def parse_expression(expression: str) -> bool:
    tokens = tokenize(expression)
    if not tokens:
        raise ExpressionError("许可表达式为空")
    position = 0

    def peek() -> str | None:
        return tokens[position] if position < len(tokens) else None

    def take() -> str:
        nonlocal position
        if position >= len(tokens):
            raise ExpressionError(f"表达式不完整：{expression}")
        token = tokens[position]
        position += 1
        return token

    def parse_or() -> bool:
        value = parse_and()
        while peek() == "OR":
            take()
            right = parse_and()
            value = value or right
        return value

    def parse_and() -> bool:
        value = parse_atom()
        while peek() == "AND":
            take()
            right = parse_atom()
            value = value and right
        return value

    def parse_atom() -> bool:
        token = take()
        if token == "(":
            value = parse_or()
            if take() != ")":
                raise ExpressionError(f"括号不匹配：{expression}")
            return value
        if token in ("AND", "OR", "WITH", ")"):
            raise ExpressionError(f"意外的记号 {token!r}：{expression}")
        if peek() == "WITH":
            take()
            exception = take()
            if exception not in ALLOWED_EXCEPTIONS:
                return False
            return token in ALLOWED_LICENSES
        return token in ALLOWED_LICENSES

    result = parse_or()
    if position != len(tokens):
        raise ExpressionError(f"无法解析的剩余记号：{' '.join(tokens[position:])}")
    return result


def run_metadata(repo_root: Path, offline: bool) -> dict:
    command = ["cargo", "metadata", "--format-version", "1", "--locked"]
    if offline:
        command.append("--offline")
    completed = subprocess.run(
        command,
        cwd=repo_root,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if completed.returncode != 0:
        detail = completed.stderr.strip() or completed.stdout.strip()
        raise SystemExit(f"读取 cargo metadata 失败：{detail}")
    return json.loads(completed.stdout)


def check_license_file(repo_root: Path) -> list[str]:
    errors: list[str] = []
    license_path = repo_root / "LICENSE"
    if not license_path.is_file():
        errors.append("缺少根目录 LICENSE")
        return errors
    text = license_path.read_text(encoding="utf-8", errors="replace")
    if LICENSE_TEXT_MARKER not in text or LICENSE_VERSION_MARKER not in text:
        errors.append("LICENSE 不是 GNU GPL v3 完整文本（缺少标题或版本行）")
    return errors


def main() -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
        sys.stderr.reconfigure(encoding="utf-8")
    parser = argparse.ArgumentParser(description="检查 LocalSync 工作区与依赖许可")
    parser.add_argument(
        "--offline",
        action="store_true",
        help="向 cargo metadata 传递 --offline",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="列出全部第三方包及其许可表达式",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    metadata = run_metadata(repo_root, args.offline)
    workspace_members = set(metadata.get("workspace_members", []))

    errors = check_license_file(repo_root)
    third_party: list[tuple[str, str, str]] = []

    for package in sorted(metadata.get("packages", []), key=lambda p: (p["name"], p["version"])):
        license_expression = package.get("license")
        label = f"{package['name']} {package['version']}"
        if package["id"] in workspace_members:
            if license_expression != PROJECT_LICENSE:
                errors.append(
                    f"工作区包 {label} 许可为 {license_expression!r}，应为 {PROJECT_LICENSE!r}"
                )
            continue
        if not license_expression:
            errors.append(f"第三方包 {label} 缺少许可字段")
            continue
        try:
            acceptable = parse_expression(license_expression)
        except ExpressionError as error:
            errors.append(f"第三方包 {label} 许可表达式无法解析：{error}")
            continue
        if not acceptable:
            errors.append(f"第三方包 {label} 许可表达式无允许选项：{license_expression}")
            continue
        third_party.append((package["name"], package["version"], license_expression))

    if args.list:
        for name, version, license_expression in third_party:
            print(f"{name} {version}\t{license_expression}")

    if errors:
        for error in errors:
            print(f"不合规：{error}", file=sys.stderr)
        return 1

    print(f"工作区包许可：{PROJECT_LICENSE}")
    print("第三方依赖许可：全部包含可接受选项")
    print("许可合规检查通过")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
