# 第三方声明与许可信息

LocalSync 本身按 GNU General Public License v3.0（`GPL-3.0-only`）发布，完整许可文本见 `LICENSE`；对应源码仓库为 <https://gitee.com/jiaobohan/local-sync>，构建方式见 `doc/Dev.md`。本程序按“现状”提供，不附带任何明示或默示担保。

下表列出各 crate 直接使用的第三方依赖及其 Cargo 许可表达式；`slint` 系组件采用多许可，本项目选择 `GPL-3.0-only` 选项。`image` 与 `i-slint-backend-testing` 仅用于测试，不进入发布产物。

| 依赖 | 使用位置 | 许可表达式 |
| --- | --- | --- |
| `serde` | `proto`、`testkit` | `MIT OR Apache-2.0` |
| `bincode` | `proto`、`testkit` | `MIT` |
| `thiserror` | 领域层、`engine`、`cli` | `MIT OR Apache-2.0` |
| `rcgen` | `identity` | `MIT OR Apache-2.0` |
| `blake3` | `identity`、`pairing`、`fs` | `CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception` |
| `quinn` | `transport` | `MIT OR Apache-2.0` |
| `rustls` | `transport` | `Apache-2.0 OR ISC OR MIT` |
| `rustls-pki-types` | `transport` | `MIT OR Apache-2.0` |
| `socket2` | `transport`、`discovery` | `MIT OR Apache-2.0` |
| `mdns-sd` | `discovery` | `Apache-2.0 OR MIT` |
| `if-addrs` | `discovery` | `MIT OR BSD-3-Clause` |
| `pico-args` | `cli` | `MIT` |
| `ring` | `pairing`、`engine` | `Apache-2.0 AND ISC` |
| `rfd` | `ui`（桌面） | `MIT` |
| `rusqlite` | `store` | `MIT` |
| `tokio` | `transport`、`discovery`、`engine`、`cli` | `MIT` |
| `slint` | `ui` | `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`（选择 `GPL-3.0-only`） |
| `slint-build` | `ui`（构建） | 同上 |
| `embed-resource` | `ui`（Windows 构建） | `MIT` |
| `chrono` | `ui` | `MIT OR Apache-2.0` |
| `secret-service` | `platform`（Linux 桌面） | `MIT OR Apache-2.0` |
| `rustix` | `platform`（Unix） | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` |
| `windows-sys` | `platform`（Windows） | `MIT OR Apache-2.0` |
| `jni` | `platform`（Android） | `MIT/Apache-2.0` |
| `ndk-context` | `platform`（Android） | `MIT OR Apache-2.0` |
| `i-slint-backend-testing` | `ui`（测试） | 同 `slint` 许可表达式 |
| `image` | `ui`（测试） | `MIT OR Apache-2.0` |

传递依赖全部为与 GPLv3 兼容的宽松许可（MIT、Apache-2.0、BSD-2-Clause、BSD-3-Clause、ISC、Zlib、BSL-1.0、CC0-1.0、Unlicense、Unicode-3.0 等）或按 `GPL-3.0-only` 使用的 Slint 组件；完整解析清单（含版本与许可表达式）可由 `python scripts/check-licenses.py --list` 输出，兼容性检查命令见 `doc/Dev.md`「许可合规检查」。各第三方组件的完整版权与许可文本见其上游源码包中的 `LICENSE*` / `COPYING*` 等文件；本文件随产物分发，用于标识已编译进产物的组件与许可选项。
