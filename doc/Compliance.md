# 许可与合规

本文件记录 LocalSync 的许可选择、第三方依赖兼容性口径、分发义务与检查方式；许可正文见根 `LICENSE`，上游组件清单见 `THIRD-PARTY-NOTICES.md`，依赖与版本以 `Cargo.toml`、`Cargo.lock` 为准，构建与检查命令见 `doc/Dev.md`。

## 一、项目许可

- 项目整体采用 GNU General Public License v3.0（SPDX：`GPL-3.0-only`），完整文本为根目录 `LICENSE`。
- `Cargo.toml` 的 `[workspace.package]` 声明 `license = "GPL-3.0-only"`，所有成员 crate（含 `publish = false` 的 `localsync-testkit`）通过 `license.workspace = true` 继承，新增 crate 必须保持同一字段。
- 版权归 LocalSync contributors 所有；对外分发时保留 `LICENSE`、`THIRD-PARTY-NOTICES.md` 与源码获取方式。
- 源码地址：<https://gitee.com/jiaobohan/local-sync>；分发二进制时，对应版本的源码必须可通过该仓库的发布提交 / 标签获取，或按 GPLv3 第 6 条提供书面源码要约（有效期不少于三年）。构建方式见 `doc/Dev.md`。

## 二、第三方依赖合规口径

- Slint 1.18.1 采用 `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0` 三选一；本项目选择 **GPL-3.0-only** 分支，不启用 Slint 商业 / royalty-free 选项，也不修改 `Cargo.toml` 的许可声明。
- 其余直接依赖与全部传递依赖必须至少含一个与 GPLv3 兼容且允许再分发的许可选项；当前依赖许可表达式与允许集合见 `THIRD-PARTY-NOTICES.md` 与 `scripts/check-licenses.py`。
- 依赖许可检查的实现是 `scripts/check-licenses.py`：读取 `cargo metadata`，确认工作区各包许可均为 `GPL-3.0-only`，并把每个第三方许可表达式按 SPDX `AND` / `OR` / `WITH`（历史 `/` 视为 `OR`）解析，要求 `AND` 两侧都落在允许集合、`OR` 至少一个分支落在允许集合；缺失许可或无法满足时检查失败。命令用法见 `doc/Dev.md`「许可合规检查」。
- 新增或升级依赖时：先确认许可表达式可通过检查，再更新 `Cargo.lock`；若直接依赖变化，同步更新 `THIRD-PARTY-NOTICES.md`；不得引入 GPLv3 不兼容的许可（如仅 GPL-2.0-only、仅专有许可）；许可例外需先更新 `doc/Roadmap.md` 的决策节点。

## 三、分发产物与义务

每次发布的三端产物必须同时携带以下合规文件与文档，内容与仓库内同名文件一致：

| 文件 / 目录 | 作用 |
| --- | --- |
| `LICENSE` | GPLv3 完整许可文本 |
| `THIRD-PARTY-NOTICES.md` | 第三方组件与许可声明 |
| `README.md` | 中文项目入口、截图与文档索引 |
| `README.en.md` | 英文项目入口与文档索引 |
| `AGENTS.md` | 仓库结构、分层与协作约定 |
| `CHANGELOG.md` | 版本变更记录 |
| `doc/` | 全部设计 / 开发 / 使用文档与配图（含 `doc/UserGuide.md`） |

- Windows 便携 zip：上述文件位于压缩包顶层（`README.md`、`README.en.md`、`AGENTS.md`、`CHANGELOG.md`、`LICENSE`、`THIRD-PARTY-NOTICES.md`），`doc/` 保持相对路径并包含全部文档与配图，另保留 `setup-firewall.ps1` 与两个可执行文件。
- Linux tar.gz：与 Windows 相同的文档与许可文件；deb 将 `LICENSE` 作为 `/usr/share/doc/localsync/copyright`，把 `THIRD-PARTY-NOTICES.md`、`README.md`、`README.en.md`、`AGENTS.md`、`CHANGELOG.md` 装入 `/usr/share/doc/localsync/`，`doc/` 全部文档与配图装入 `/usr/share/doc/localsync/doc/`。
- Android APK：上述文件作为 APK 的 `assets/` 条目（`assets/README.md`、`assets/README.en.md`、`assets/AGENTS.md`、`assets/CHANGELOG.md`、`assets/LICENSE`、`assets/THIRD-PARTY-NOTICES.md`、`assets/doc/**`，含 `doc/assets/` 配图）随包携带。
- 修改第三方库（当前没有本地 patch / vendored 副本）时，必须保留原版权与许可声明，并在 `THIRD-PARTY-NOTICES.md` 标注修改与对应源码；新增 `vendor/` 或打包第三方二进制 / 字体 / 图标前，先补充许可与来源记录。
- 本项目按“现状”提供，不附带任何明示或默示担保；分发时不得移除 `LICENSE` 或附加与 GPLv3 冲突的限制条款。
- 用户可自行从对应源码构建并替换程序：桌面端按 `doc/Dev.md` 构建，Android 使用仓库脚本与自有签名密钥生成 APK；发布签名密钥不入库。

## 四、发布前检查

- 按 `doc/Dev.md`「许可合规检查」执行工作区与解析依赖的许可检查；依赖变化时用 `--list` 核对完整清单并更新 `THIRD-PARTY-NOTICES.md`。
- 生成三端产物后按「三、分发产物与义务」核对合规文件与位置齐全（Windows zip / Linux tar.gz 与 deb / Android APK），并检查 `README.md`、`README.en.md`、`AGENTS.md`、`CHANGELOG.md` 与 `doc/` 全部文档 / 配图随包齐全；按需用 `aapt2` 或 unzip 检查 APK 的 `assets/`。
- 检查结果与证据写入 `doc/Roadmap.md`，本节不记录日期与验收结论。
