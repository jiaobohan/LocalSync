# 开发与门禁

本文件承载构建方式、门禁命令、依赖理由与提交约定。语义、路标、仓库结构分别以 `doc/Design.md`、`doc/Roadmap.md`、`AGENTS.md` 为准。

## 一、当前骨架

```text
Cargo.toml              workspace（edition 2024，resolver 3）
crates/
├── proto/              协议契约：消息、编解码、路径编码、版本与能力协商（M0）
├── identity/           设备身份：Ed25519、自签证书、SPKI 提取、设备 ID（M1）
├── transport/          QUIC 双栈端点、双向 TLS + SPKI 固定、对称握手、连接仲裁、重连退避（M1）
├── discovery/          mDNS 注册 / 浏览 / TXT 解析（M1）
└── cli/                双 CLI 联调工具：discover / serve / connect（M1）
```

尚未开始的 crate（`fs` / `diff` / `store` / `engine` / `platform` / `ui`）**不建空壳**：按路标在对应里程碑新增，避免提前实现。

分层与依赖方向见 `AGENTS.md` 第 3 节。`proto` 不依赖任何内部模块，也不含 `cfg(target_os)`。

## 二、工具链

| 项 | 现状 |
| --- | --- |
| rustc / cargo | 1.99.1 |
| edition | 2024（`rust-version = 1.85`） |
| 已装 target | `x86_64-pc-windows-msvc`、`aarch64-linux-android`、`armv7-linux-androideabi`、`x86_64-linux-android` |
| Android SDK | `C:\Users\14383\AppData\Local\Android\Sdk`（`ANDROID_HOME`） |
| Android 包 | `cmdline-tools;19.0`、`platform-tools;37.0.3`（adb）、`platforms;android-35`、`build-tools;35.0.0`、`ndk;27.3.13750724`（r27d） |
| `ANDROID_NDK_HOME` | `%ANDROID_HOME%\ndk\27.3.13750724` |
| cargo-ndk | 4.1.2 |
| JDK | 17（AGP 8.x 要求） |

### Android 交叉构建

```bash
cargo ndk -t arm64-v8a -t armeabi-v7a --platform 30 build -p localsync-cli
```

- **最低 API 30**：`mdns-sd` 依赖的 `if_addrs` 需要 bionic 的 `getifaddrs`（API 30 起提供）；这与存储模型选择 `MANAGE_EXTERNAL_STORAGE`（同样 API 30 起）一致；
- `--platform` 不能写成 `-p`（`-p` 是 `--package`，cargo-ndk 会直接 panic）；
- 需要 `ANDROID_HOME` 与 `ANDROID_NDK_HOME`，两者已写入用户环境变量。

## 三、门禁命令

四条全绿才算完成一次修改：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline
cargo build --workspace --all-targets --offline
```

`--offline` 只是避免解析时回源，依赖已在缓存时更快；去掉同样可行（代理问题见第七节）。

## 四、依赖与理由

生产依赖只允许出现在其归属 crate，新增必须写明理由。

| 依赖 | 版本 | 归属 | 理由 |
| --- | --- | --- | --- |
| `serde` | 1.0.229 | `proto` | 消息与路径的结构化序列化；字段顺序即线上顺序 |
| `bincode` | 2.0.1 | `proto` | 紧凑、稳定的 varint 编码；用 `bincode::serde` API，**关闭 `derive` 特性**（本地缓存无 `bincode_derive`） |
| `thiserror` | 2.0.21 | 全部领域层 | 类型化错误，符合 `AGENTS.md` 第 6 节 |
| `blake3` | 1.8.9 | `identity`（设备 ID 指纹） | 设备 ID = BLAKE3(SPKI)；文件内容哈希仍归 `fs`（M4） |
| `rcgen` | 0.13.2 | `identity` | 生成 Ed25519 密钥对与自签证书 |
| `quinn` | 0.11.12 | `transport` | QUIC 传输；**必须关默认特性改用 `rustls-ring`**（见下） |
| `rustls` | 0.23.47 | `transport` | TLS 1.3 双向认证；`ring` 后端，`default-features = false` |
| `rustls-pki-types` | 1.16.0 | `transport` | 证书 / 私钥 DER 类型（rustls 的公开类型层） |
| `socket2` | 0.6.5 | `transport` | 显式设置 UDP 收发缓冲（std 无此 API；Windows 默认 64 KB 会卡吞吐） |
| `tokio` | 1.54.1 | `transport`、`cli` 及后续 | 异步运行时；`macros` / `signal` 供 CLI 与测试使用 |
| `mdns-sd` | 0.13.11 | `discovery` | 纯 Rust mDNS，无外部服务依赖；自带接口增删监测 |
| `pico-args` | 0.5.0 | `cli` | 极简参数解析，避免为联调工具引入 clap |

已确定、尚未引入：

| 依赖 | 引入里程碑 | 归属 |
| --- | --- | --- |
| `tokio`、`quinn`、`rustls`、`rcgen` | M1 | `transport` / `identity` |
| `mdns-sd` | M1 | `discovery` |
| `rusqlite`（bundled） | M2 / M3 | `store` |
| `blake3` | M4 | `fs` |
| `slint` | M7 | `ui` |

`quinn` / `rcgen` / `blake3` 已引入并跑通（M1 传输层切片）；`mdns-sd 0.13`、`rusqlite 0.32`（bundled SQLite）已在本机临时工程实测可离线编译，待对应里程碑引入。

**坑位**：`rustls` 默认后端是 `aws-lc-rs`，需要 cmake / nasm 的本机构建链，当前环境没有。M1 接入时用 `ring`：

```toml
quinn = { version = "0.11", default-features = false, features = ["runtime-tokio", "rustls-ring", "log"] }
```

不要打开 `quinn` 的默认特性（它会拉进 `aws-lc-rs`）。

`blake3` 未在 M0 引入是刻意的：`proto::Digest` 只是 32 字节不透明值，哈希的唯一生产实现属于 `fs`（`AGENTS.md` 第 5 节）。

## 五、契约冻结

`proto_version = 1` 自 M0 冻结：

- 枚举变体只追加到末尾，结构体字段只追加到末尾；
- 语义变更 → 提升 `proto_version` 并单独立项，不就地改；
- 修改 `crates/proto` 必须同步 `doc/Protocol.md` 与 `crates/proto/tests/m0_stub_handshake_manifest.rs`；
- `proto` 里禁止出现业务判定（差异分类、会话终局）与平台 `cfg`。

## 六、提交清单

1. 只改当前里程碑相关文件，不提前实现后续里程碑；
2. 先写失败测试再实现，测试用临时目录、不依赖网络与真实用户目录；
3. `unwrap` / `expect` 只允许出现在测试与夹具，生产路径用类型化错误；
4. 四条门禁全绿；
5. 更新 `doc/Roadmap.md` 的状态与**证据**（没有证据不得标记完成）；
6. 用户可见行为变化同步 `doc/Design.md`；
7. 不提交 `target/`、数据库、密钥、Android 本地产物（`.gitignore` 已覆盖）。

## 七、已知环境限制

| 限制 | 影响 | 处置 |
| --- | --- | --- |
| 代理误配：`~/.gitconfig` 的 `http.proxy=127.0.0.1:7897` 指向未运行的本地代理，cargo 也会读它 | 访问 crates.io 报 `Failed to connect ... over proxy 127.0.0.1` | 仓库根 `.cargo/config.toml` 已显式 `[http] proxy = ""`；需要代理的机器删该文件或改回代理地址 |
| 仅 `x86_64-pc-windows-msvc` target | 无法在本机交叉验证 Debian / Android 构建 | M7 / M8 前补 target 与交叉构建环境 |
| 仅 IPv4 | `discovery` 过滤 IPv6（端点绑定 IPv4 通配地址，link-local 无 scope id 不可拨号） | v1 只承诺 IPv4 局域网；IPv6-only 网络列入二期评估 |
| Android 最低 API 30 | `if_addrs` 需要 `getifaddrs`（API 30+），全文件权限同样自 API 30 起 | 低于 Android 11 的设备不支持，属产品范围决定 |

## 八、M0 门禁记录

2026-12-03：

```text
cargo fmt --all -- --check                通过
cargo clippy --workspace --all-targets --offline -- -D warnings   通过
cargo test --workspace --offline          42 passed / 0 failed
cargo build --workspace --all-targets --offline                   通过
```

测试分布：`crates/proto` 单元测试 39 个 + `tests/m0_stub_handshake_manifest.rs` 3 个（M0 退出标准）。

同日补充：定位并修复 cargo 的代理误配（见第七节），M1 依赖在本机临时工程完成 fetch + 离线编译验证。

### M1 传输层切片（2026-12-03）

```text
cargo test --workspace --offline       59 passed / 0 failed
```

- `localsync-identity`：15 单测（DER 解析、SPKI 与证书一致性、设备 ID 稳定性）；
- `localsync-transport`：2 单测 + 5 回环集成测试（双向握手、SPKI 固定拒绝、同时发起只保留一条连接、能力位不兼容透出）；
- 集成测试全部走 127.0.0.1 的真实 QUIC，用时 0.32s，不依赖外网与 mDNS。

### M1 发现与 CLI 切片（2026-12-03）

```text
cargo test --workspace --offline       76 passed / 0 failed
```

- `localsync-discovery`：6 单测（广告只含版本 / ID 前缀 / 端口、TXT 解析与拒绝、端口交叉校验、IPv6 过滤、前缀往返）；
- `localsync-transport`：新增退避策略 3 单测（指数增长、上限、确定性抖动）；
- `localsync-cli`：3 单测（`--to` 解析、hex 格式、前缀匹配）；
- 手工联调（本机双进程，Windows）：
  - `serve` + `connect --to 127.0.0.1:<port> --once` → 建连并握手成功，两端打印同一设备 ID；
  - `serve` + `connect --to <16 位前缀> --once` → mDNS 发现并建连；
  - `serve --timeout 5` + `connect`（无 `--once`）→ 对端退出后打印"连接断开"并按 0.5s 起步退避重连。

### Android 工具链（2026-12-04）

```text
cmdline-tools 19.0        sdkmanager / avdmanager 可用
platform-tools 37.0.3     adb 1.0.41
platforms;android-35      已安装
build-tools;35.0.0        已安装
ndk;27.3.13750724 (r27d)  已安装，SDK 总占用 2.7 GB
cargo-ndk 4.1.2           cargo ndk 可用
```

交叉构建验证（真实编译 + 链接，非仅 `--target`）：

```text
cargo ndk -t arm64-v8a --platform 30 build -p localsync-cli
  → target/aarch64-linux-android/debug/localsync：ELF 64-bit LSB pie, ARM aarch64
cargo ndk -t armeabi-v7a --platform 30 build -p localsync-cli
  → target/armv7-linux-androideabi/debug/localsync：ELF 32-bit LSB pie, ARM EABI5
```

`blake3` 的 NEON 与 `ring` 的汇编均通过 NDK clang 编译，说明原生依赖链可用。

安装过程中确认的两个坑（已写进上文）：

- `sdkmanager` 走本机 7897 代理会报 `IO exception while downloading manifest` / `unknown archive`，**直连**（不带 `--proxy`）正常；
- `cargo-ndk` 的 `-p` 是 `--package`，平台级别必须用 `--platform`。
