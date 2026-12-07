# 开发与门禁

本文件承载构建方式、门禁命令、依赖理由与提交约定。语义、路标、仓库结构分别以 `doc/Design.md`、`doc/Roadmap.md`、`AGENTS.md` 为准。

## 一、当前骨架

```text
Cargo.toml              workspace（edition 2024，resolver 3）
crates/
├── proto/              协议契约：消息、编解码、路径编码、版本与能力协商（M0）
├── identity/           设备身份：Ed25519、自签证书、SPKI 提取、设备 ID、私钥重建（M1/M2）
├── transport/          QUIC 双栈端点、双向 TLS + SPKI 固定、对称握手、连接仲裁、重连退避、
│                       TLS exporter 导出、每文件数据流与帧（M1/M2/M5）
├── discovery/          mDNS 注册 / 浏览 / TXT 解析（M1）
├── pairing/            短码派生（HKDF）、失败限速与冷却（M2）
├── platform/           数据目录、私钥安全存储（DPAPI / Secret Service / 0600 回退）、
│                       路径编解码、根路径归一化、mtime 容差、文件监听
│                       （inotify / ReadDirectoryChangesW）、原子替换 / mtime / 剩余空间、
│                       原生标题栏深浅色（DWM）（M2–M5、M7）
├── store/              SQLite schema、迁移、信任库、映射 / 授权、清单暂存、
│                       哈希缓存与基线、同步记录（M2–M5）
├── fs/                 全量扫描、BLAKE3 哈希缓存、规范清单摘要、折叠碰撞、
│                       拉取临时文件 / 原子落盘 / 落盘前校验（M4/M5）
├── diff/               四类差异分类、动作矩阵、计划合并与稳定排序（M4）
├── engine/             映射对账、清单交换与扫描编排、本地快照、差异计划、
│                       文件拉取执行器与只读文件源（M3–M5）、
│                       预演 / 执行拆分与命令 / 事件宿主（M7）
├── cli/                双 CLI 联调工具：discover / serve / connect / pull / pair / mapping（M1–M5）
└── ui/                 Slint 设备中心界面：设备列表 / 设备详情 / 目录同步详情 /
                        本机公开目录 / 发现与配对 / 回收站；lib 同时产出桌面 bin 与
                        Android cdylib，视觉 token 在 `ui/theme.slint`；桌面走侧边
                        导航（窄窗口收成图标栏），移动端走底部导航 + 单栏
                        （M7b–M8b，2026-12-06 设备中心重构；M7m 侧边导航）

tools/t1-spike/          T1 真机验证据（一次性，独立 workspace，不参与主门禁）
```

`ui` 只通过 `HostHandle` 的命令 / 事件通道与引擎交互；M7f 只调整视觉与交互，不新增宿主命令 / 事件。

分层与依赖方向见 `AGENTS.md` 第 3 节。`proto` 不依赖任何内部模块，也不含 `cfg(target_os)`。

## 二、工具链

| 项 | 现状 |
| --- | --- |
| rustc / cargo | 1.99.1 |
| edition | 2024（`rust-version = 1.92`，Slint 1.18 的 MSRV） |
| 已装 target | `x86_64-pc-windows-msvc`、`aarch64-linux-android`、`armv7-linux-androideabi`、`x86_64-linux-android`、`x86_64-unknown-linux-gnu`（std；无 Linux C 工具链） |
| Android SDK | Android SDK 安装目录（`ANDROID_HOME`） |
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

### T1 验证据（`tools/t1-spike`，一次性）

Slint 走 Android 后端时必须带 Skia 预编译包（`i-slint-renderer-skia`）；本机直连 GitHub 下载会被重置，
先用代理把对应 `skia-binaries-<key>.tar.gz` 取到本地，再用 `SKIA_BINARIES_URL` 指向本地 HTTP 服务即可，
**不要**设 `FORCE_SKIA_BINARIES_DOWNLOAD`（它走 `git rev-parse` 分支，crates.io 源码包没有 `.git`，会退回全量编译 Skia）。

```bash
export ANDROID_JAR="$ANDROID_HOME/platforms/android-35/android.jar"
export SKIA_BINARIES_URL='http://127.0.0.1:8765/{tag}/skia-binaries-{key}.tar.gz'
export RUSTFLAGS='-C link-arg=-Wl,-z,max-page-size=16384'   # NDK r27 默认 4 KB
cargo apk build --lib    # → tools/t1-spike/target/debug/apk/localsync-t1.apk
```

`android-build` 在部分环境找不到 SDK 平台，需要显式 `ANDROID_JAR` / `ANDROID_D8_JAR`；
`cargo apk` 已安装（0.10.0），设备侧辅助见 `tools/t1-spike/README.md`。

## 三、门禁命令

四条全绿才算完成一次修改：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline
cargo build --workspace --all-targets --offline
```

平台专属代码（如 `platform` 的 DPAPI 与 `ReadDirectoryChangesW`、Unix 的 `inotify`）在其它主机上默认被 `cfg` 剪掉，修改后额外跑交叉检查，避免只在一边编译通过：

```bash
cargo check -p localsync-platform --target x86_64-pc-windows-msvc
cargo ndk -t arm64-v8a --platform 30 check -p localsync-platform -p localsync-fs
```

T2 测试基建回归：

```bash
cargo test -p localsync-engine --test t2_fixture --offline   # 双引擎夹具冒烟
cargo test -p localsync-engine --test t2_crash --offline     # 崩溃注入 / 重跑收敛
cargo test -p localsync-engine --test t2_corpus --offline    # 恶意清单语义语料
cargo test -p localsync-proto --test t2_wire_fuzz --offline  # 线缆语料 + 确定性变异
cargo test -p localsync-fs --offline trash                   # 回收站元数据 / 列表 / 恢复原语
```

M4 的针对性回归：

```bash
cargo test -p localsync-diff --offline                       # 判定矩阵 + 计划
cargo test -p localsync-fs --offline                         # 扫描 / 缓存 / 碰撞 / 落盘原语
cargo test -p localsync-engine --test m4_model --offline     # 模型对照 + 幂等 / 收敛
cargo test -p localsync-engine --test m4_scanning --offline  # 代数 / 监听 / 真实清单
```

M5 的针对性回归：

```bash
cargo test -p localsync-transport --test file_stream --offline    # 数据流 / 帧 / 背压
cargo test -p localsync-platform --offline                        # 原子替换 / mtime / 剩余空间
cargo test -p localsync-engine --test m5_transfer --offline       # 端到端拉取 / 续传 / 断线
cargo test -p localsync-engine --test m5_transfer --offline -- --ignored --nocapture
                                                                   # 1 GiB 中断两次验收
```

M8 的 Android 构建（M8a）：

```bash
export ANDROID_JAR="$ANDROID_HOME/platforms/android-35/android.jar"
export ANDROID_D8_JAR="$ANDROID_HOME/build-tools/35.0.0/lib/d8.jar"
# Skia 预编译包本地缓存（准备方式见第二节与第二十三节）
export SKIA_BINARIES_URL='http://127.0.0.1:8765/{tag}/skia-binaries-{key}.tar.gz'
export RUSTFLAGS='-C link-arg=-Wl,-z,max-page-size=16384'

cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline
cargo apk build --lib -p localsync-ui --target aarch64-linux-android
# APK 产物位于 cargo-apk 输出目录（不入库）
```

M7 的针对性回归：

```bash
cargo test -p localsync-engine --test m7_preview --offline  # 预演零写盘 / 取消释放方向 / 执行应用选择
cargo test -p localsync-engine --test m7_host --offline     # 命令 / 事件通道：配对、对账、同步、回收站
cargo build -p localsync-ui --offline                       # Slint 骨架（Windows）
cargo test -p localsync-ui --offline                        # 视图 DTO / 标签 / 设备名
```

M6 的针对性回归：

```bash
cargo test -p localsync-engine --test m6_modes --offline   # 严格 / 宽松 / 回收站 / 冲突 / G2 / G3 / 校验
cargo test -p localsync-fs --offline trash                 # 回收站移动 / 归档 / 恢复 / 清理原语
cargo test -p localsync-store --offline trash              # 索引事务 / 待定基线 / 过期查询
```

`--offline` 只是避免解析时回源，依赖已在缓存时更快；去掉同样可行（代理问题见第七节）。

## 四、依赖与理由

生产依赖只允许出现在其归属 crate，新增必须写明理由。

| 依赖 | 版本 | 归属 | 理由 |
| --- | --- | --- | --- |
| `serde` | 1.0.229 | `proto` | 消息与路径的结构化序列化；字段顺序即线上顺序 |
| `bincode` | 2.0.1 | `proto` | 紧凑、稳定的 varint 编码；用 `bincode::serde` API，**关闭 `derive` 特性**（本地缓存无 `bincode_derive`） |
| `thiserror` | 2.0.21 | 全部领域层 | 类型化错误，符合 `AGENTS.md` 第 6 节 |
| `blake3` | 1.8.9 | `identity`、`pairing`、`fs` | 设备 ID = BLAKE3(SPKI)、短码派生值 = BLAKE3(短码文本)；M4 起 `fs` 用它算文件内容哈希与清单摘要（唯一生产实现） |
| `rcgen` | 0.13.2 | `identity` | 生成 Ed25519 密钥对与自签证书；`from_key_der` 从持久私钥重建身份 |
| `quinn` | 0.11.12 | `transport` | QUIC 传输；**必须关默认特性改用 `rustls-ring`**（见下） |
| `rustls` | 0.23.47 | `transport` | TLS 1.3 双向认证；`ring` 后端，`default-features = false` |
| `rustls-pki-types` | 1.16.0 | `transport` | 证书 / 私钥 DER 类型（rustls 的公开类型层） |
| `socket2` | 0.6.5 | `transport` | 显式设置 UDP 收发缓冲（std 无此 API；Windows 默认 64 KB 会卡吞吐） |
| `tokio` | 1.54.1 | `transport`、`engine`、`cli` | 异步运行时；`engine` 的宿主用 `rt-multi-thread` + `macros`，`cli` 另用 `signal` |
| `mdns-sd` | 0.13.11 | `discovery` | 纯 Rust mDNS，无外部服务依赖；自带接口增删监测 |
| `pico-args` | 0.5.0 | `cli` | 极简参数解析，避免为联调工具引入 clap |
| `rusqlite` | 0.32.1（`bundled`） | `store` | 持久化；`bundled` 自带 SQLite C 源码，免系统依赖，交叉编译已验证 |
| `ring` | 0.17.14 | `pairing`、`engine` | HKDF-SHA256 短码派生；`engine` 用 `SystemRandom` 生成 `mapping_id`；与 `rustls` 的 ring 后端同版本，不新增编译树 |
| `windows-sys` | 0.61.2 | `platform`（`cfg(windows)`） | DPAPI；M4 起提供 `ReadDirectoryChangesW` / `CancelIoEx` / `CreateEventW`（overlapped 监听）；M5 起提供 `ReplaceFileW` / `MoveFileExW` / `GetDiskFreeSpaceExW`；全仓库唯一 `unsafe` 边界 |
| `rustix` | 1.1.6（`fs` + `event`） | `platform`（`cfg(unix)`） | M4 的 inotify 监听；M5 的 `statvfs` 剩余空间探测；安全封装、无 `unsafe`，Linux / Android 同一实现 |
| `secret-service` | 5.1.0（zbus 5.13） | `platform`（Linux 桌面） | Secret Service 私钥存储；`crypto-rust` + `rt-async-io`，使用阻塞 API，不引入 tokio 运行时；Android / Windows 不编译 |
| `slint` | 1.18.1（精确版本） | `ui` | GPLv3 桌面 UI；`default-features = false` + `backend-winit` + `renderer-software`；MSRV 1.92，Android 后端在 M8 单独启用 |
| `slint-build` | 1.18.1（精确版本） | `ui`（build-dependencies） | 编译 `ui/main.slint` |
| `localsync-testkit` | workspace | `engine` / `proto`（dev-dependencies） | T2 夹具：双引擎、可控时钟、故障注入、模型与恶意语料；`publish = false`，不进入发布产物 |

尚未引入：无。M3 的夹具摘要已改为规范 BLAKE3（M4），接收侧对夹具同样重算校验。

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
| 代理误配：用户全局 git 配置的 `http.proxy=127.0.0.1:7897` 指向未运行的本地代理，cargo 也会读它 | 访问 crates.io 报 `Failed to connect ... over proxy 127.0.0.1` | 仓库根 `.cargo/config.toml` 已显式 `[http] proxy = ""`；需要代理的机器删该文件或改回代理地址 |
| 本机只有 Windows 与 Android target；`x86_64-unknown-linux-gnu` std 已装，但缺少 Linux C 工具链 | `ring` / SQLite 的交叉构建需要 `x86_64-linux-gnu-gcc`，本机无法完成 Debian 全量 check | `platform` 的 Secret Service 适配已用独立临时 crate 对 `secret-service` API 做过编译验证；M7b / M7e 必须在 Debian 原生环境构建并做钥匙环实测 |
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

### M2 信任库切片（2026-12-04）

```text
cargo test --workspace --offline       90 passed / 0 failed
```

- `crates/store`：14 单测。`doc/Database.md` 的七张表 DDL 逐字落地（`STRICT` + 外键 + 部分索引），
  `PRAGMA journal_mode=WAL / synchronous=NORMAL / busy_timeout / foreign_keys` 生效，
  `user_version` 迁移幂等且拒绝"版本高于程序"的库；
- 信任库 API：`upsert_device`（重复入库只刷新公钥/展示名，不覆盖信任状态）、
  `device` / `devices`、`set_trust`（转 Trusted 时补配对时间，撤销不清历史）、
  `mark_seen`、`remove_device`（级联清理）；
- 约束测试：32 字节设备 ID、`trust_state` 取值、字段长度都由 SQL 与代码双重把关。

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
- **跨主机实测（2026-12-04，Windows → Debian，同一局域网）**：
  - Windows `connect --to <Debian 前缀> --once --timeout 20` → 打印"发现：54fc8e9d7e898f5d"后直接"已连接：debian"，能力交集三项；
  - 反向（Debian → Windows）：Windows `serve` 打印"入站握手成功：localsync"，证明 Windows 入站 UDP 与防火墙放行正常；
  - 说明 mDNS 组播、双向入站 UDP、双向 TLS 与 SPKI 校验在真实网络上全部可用；本次未记录耗时，不影响退出标准判定。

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

### T1 真机验收（2026-12-04）

设备：vivo V2352A（PD2352），Android 16 / API 36 / arm64-v8a / 系统页大小 4096 / SELinux Enforcing。

验证据：`tools/t1-spike`（Slint 探针）与 `tools/t1-spike/notify-app`（Java 通知 / 前台服务探针）。
两者都是**独立工程**，不参与 `cargo test --workspace` 与主门禁。

```bash
# Slint 探针（首次构建需要 Skia 预编译包，见上一节）
cd tools/t1-spike
./run-on-device.sh install       # 安装、授权全文件访问、启动
./run-on-device.sh report        # 读应用专属目录的 probe-report.txt
./run-on-device.sh external      # 监听期间制造跨进程事件
./run-on-device.sh screenshot    # 截图取证

# 通知 / 前台服务探针（javac + d8 + aapt2 + apksigner，不经 Gradle）
cd notify-app && ./build.sh      # → out/t1notify.apk
adb install -r -t out/t1notify.apk
adb shell pm grant dev.localsync.t1notify android.permission.POST_NOTIFICATIONS
adb shell am start -n dev.localsync.t1notify/.MainActivity
```

结果：

| 项 | 结果 |
| --- | --- |
| Slint 应用启动 / 中文渲染 | 通过；界面与日志中文无缺字 |
| 中文 IME | 通过；输入法弹出、输入连接正常，中文与 ASCII 均回传 Rust |
| mtime / `utimensat` | 通过；整秒 / 毫秒 / 纳秒三个目标值均 `0 ns` 差（FUSE 未截断） |
| `MANAGE_EXTERNAL_STORAGE` | 通过；应用直接写入 `/sdcard/LocalSyncT1` |
| inotify（`platform::watch`） | 通过；跨进程 create / rename / mkdir / delete 均上报；1000 子目录下深层写入全部命中，建立耗时 2452 ms |
| 通知 + `contentIntent` | 通过；通知展示，点击回到应用 |
| 前台服务（`dataSync`） | 通过；`isForeground=true`，常驻通知存在，45 秒后停止并移除 |
| 16 KB 页面对齐 | 通过（仅 ELF）；`.so` 4 个 `LOAD` 段均为 `0x4000` |

边界：设备页大小 4 KB，未在 16 KB 页真机运行；`max_user_watches` 不可读（SELinux），绝对上限未测，
监听漏报依赖既有的全扫兜底；通知验证用 Java，Kotlin 胶水留到 M8。

## 九、局域网双机实测清单（M1）

目标：两台主机在同一网段自动发现、建连、握手，并记录耗时与防火墙行为。这是 M1 退出标准与"UDP 是否可用"决策节点的唯一证据来源。

### 1. 把代码送到 Debian（Windows 侧执行）

```bash
git bundle create localsync.bundle --all     # 约 109 KB，含完整提交历史
scp localsync.bundle <user>@<debian>:<临时目录>/
```

Debian 侧：

```bash
git clone <临时目录>/localsync.bundle localsync && cd localsync
```

不要在 Windows 侧交叉编译：仓库只保证 host 目标，Linux 二进制在 Debian 上原生构建最省事。

### 2. Debian 构建环境（一次性）

```bash
sudo apt update && sudo apt install -y build-essential git curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
# 确保 cargo 已在 PATH 中
rustc --version          # 必须 >= 1.92（edition 2024 + Slint 1.18）；Debian apt 自带的多半过旧
cargo build --release -p localsync-cli
```

说明：`rustls` + `ring` 不需要系统 OpenSSL；`blake3` 需要 C 编译器（`build-essential` 已含）。若机器不能联外网，先在 Windows 执行 `cargo vendor` 并连同 `.cargo/config.toml` 一起拷过去。

### 3. 放行 UDP

Debian（启用 ufw 时）：

```bash
sudo ufw status
sudo ufw allow 5353/udp                       # mDNS
sudo ufw allow <localsync 端口>/udp           # serve 启动后会打印
# 或测试期间临时：sudo ufw disable（测完立即恢复）
```

Windows：首次运行 `serve` 时在防火墙弹窗勾选"专用网络"；若误点取消，需到"允许应用通过防火墙"里补一条。

### 4. 跑两个方向

```bash
# Debian 作服务端
./target/release/localsync serve --name debian

# Windows 作客户端（前缀来自 Debian 打印的设备 ID）
.\target\debug\localsync.exe connect --to <前16位> --once --timeout 20
```

然后反向再来一次（Windows `serve`、Debian `connect`），确认不是单向偶然成功。

### 5. 记录与诊断

| 记录项 | 取值 |
| --- | --- |
| 发现耗时 | `connect` 启动到打印"发现" |
| 建连 + 握手耗时 | 到打印"已连接" |
| 防火墙拦截 | 有无弹窗 / 是否需要放行 |
| 双向是否一致 | 两个方向都成功？ |

失败时的抓包：

```bash
sudo tcpdump -ni any 'udp port 5353 or udp port <localsync 端口>'
```

### 6. 判定规则

| 现象 | 结论 |
| --- | --- |
| 自动发现且数秒内建连 | UDP 可用；M1 决策节点关闭，M1 可标完成 |
| mDNS 不通但 `--to <ip>:<port>` 连得上 | 组播 / 防火墙问题，不是 QUIC；记录后把手动 IP 提为默认兜底并排查 AP 隔离 |
| `--to <ip>:<port>` 也不通 | UDP 被拦，触发"降级 TCP + TLS"决策（传输层需抽接口） |

注意：两台机器必须在同一子网；Wi-Fi 的 AP 隔离、部分企业网络会丢弃 5353 组播，这类环境只能用 `--to ip:port`。

## 十、M2 门禁记录

2026-12-04：

```text
cargo fmt --all -- --check                                   通过
cargo clippy --workspace --all-targets --offline -D warnings  通过
cargo test --workspace --offline                              通过（111 个测试）
cargo build --workspace --all-targets --offline               通过
cargo check -p localsync-platform --target x86_64-pc-windows-msvc  通过（DPAPI 分支）
cargo ndk -t arm64-v8a --platform 30 build -p localsync-cli      通过（Unix 私钥分支）
```

### 1. 双实例配对实测（本机 127.0.0.1）

同一台机器跑两个实例必须用不同的 `--data-dir`（否则设备 ID 相同、仲裁失效）。
下列 `<data-a>` / `<data-b>` / `<data-c>` 为自选临时数据目录：

```bash
# 终端 A：等待入站
localsync pair --wait --listen 127.0.0.1:47001 --timeout 25 --name waiter --data-dir <data-a>

# 终端 B：主动拨号
localsync pair --to 127.0.0.1:47001 --timeout 10 --name dialer --listen 127.0.0.1:47002 --data-dir <data-b>
```

两端都打印同一短码（本次 `127275`），各自输入 `y` 后两端均打印"配对成功"。

取消路径：拨号端输入 `n`，等待端收到 `Fault{Aborted}` 并打印"对端拒绝：用户在配对确认时取消"，继续等待；两端都不写信任库。

### 2. 重启后免配对与信任闸门

```bash
# 已配对设备：直连成功
localsync serve   --listen 127.0.0.1:47010 --timeout 20 --name waiter --data-dir <data-a>
localsync connect --to 127.0.0.1:47010 --once --timeout 10 --name dialer --data-dir <data-b>

# 未配对设备：被拒绝（两端都有提示）
localsync connect --to 127.0.0.1:47010 --once --timeout 10 --name stranger --data-dir <data-c>
```

同一 `--data-dir` 重启后设备 ID 不变，信任库（`<data-dir>/localsync.db`）保留，`connect` 直接成功。

### 3. 私钥落盘检查

Windows 上 `<data-dir>/identity.key` 为 DPAPI 密文（本次 310 字节，头部不是 PKCS#8 结构），只有当前 Windows 用户能解保护；同目录另存 `localsync.db`。Debian 上文件为 `0600`、目录 `0700`。

### 4. 已知限制

- Debian 尚未接入 Secret Service，私钥只受文件权限保护（`doc/Roadmap.md` 风险节）；
- 短码不一致（中间人）与冷却由单元测试覆盖，没有做端到端中间人注入夹具；
- `AttemptGate` 计数在内存中，进程重启清零。

## 十一、M3 门禁记录

2026-12-04：

```text
cargo fmt --all -- --check                                   通过
cargo clippy --workspace --all-targets --offline -D warnings  通过
cargo test --workspace --offline                              通过（137 个测试）
cargo build --workspace --all-targets --offline               通过
cargo check -p localsync-platform --target x86_64-pc-windows-msvc  通过
```

### 1. 分层与测试

- `localsync-store`：schema v2 迁移、映射 / 授权事务、完整列表对账、清单暂存；27 个测试；
- `localsync-engine`：夹具清单、流式接收校验、对账 / 服务 / 拉取、100k 条目回环；7 个单测 + 6 个集成测试；
- `localsync-platform`：路径字节无损编解码（含非 UTF-8 / Windows UTF-16 分支测试）。

### 2. 双进程映射与清单实测（本机 127.0.0.1）

沿用 M2 的已配对实例；A 为本端创建方，B 为接受方。
`<data-a>` / `<data-b>` / `<root-a>` / `<root-b>` 为自选临时目录：

```bash
# A 创建映射（对端用 B 的设备 ID 前缀）
localsync mapping create --peer a7bb03a7 --root <root-a> --mode loose --data-dir <data-a>
# A 提供服务，夹具 10 条、代数 7
localsync serve --listen 127.0.0.1:47102 --timeout 25 \
  --fixture-entries 10 --fixture-generation 7 --data-dir <data-a>
# B 对账，看到待接受
localsync connect --to 127.0.0.1:47102 --once --data-dir <data-b>
localsync mapping list --data-dir <data-b>

# B 接受后拉取清单
localsync mapping accept <mapping_id> --root <root-b> --data-dir <data-b>
localsync serve --listen 127.0.0.1:47103 --timeout 20 \
  --fixture-entries 10 --fixture-generation 7 --data-dir <data-a>
localsync connect --to 127.0.0.1:47103 --once --fetch <mapping_id> --data-dir <data-b>
```

本次结果：

- B 端出现“待接受”，`对端代数=7`、对端摘要非空；
- 接受后 B 端授权有效，A 端 `--fetch` 打印 `清单已接收：10 条 / 55 字节 / 代数 7 / 摘要 b3b201b5`；
- A 端 `mapping delete` 后，B 第一次对账保留映射（`missing_listings = 1`），第二次对账后列表为空；
- 会话结束时对端主动关闭打印“连接断开”，属于正常断开路径。

### 3. 已知限制

- M3 无目录扫描、无文件哈希、无差异与传输；清单内容来自 `--fixture-entries` 夹具；
- 清单摘要由夹具提供，接收侧只校验 `Begin` / `End` 一致与计数；规范摘要重算随 M4 `fs` 接入；
- 10 万条测试验证的是磁盘暂存路径与回环完成，没有做分配器峰值断言；
- 远端 `GrantRevoked` 当轮可见并计入对账统计，但 schema 无远端状态列，不跨会话持久化。

## 十二、M5 门禁记录

2026-12-04：

```text
cargo fmt --all -- --check                                   通过
cargo clippy --workspace --all-targets --offline -D warnings  通过
cargo test --workspace --offline                              通过（240 passed / 0 failed / 1 ignored）
cargo build --workspace --all-targets --offline               通过
cargo test -p localsync-engine --test m5_transfer --offline -- --ignored --nocapture
                                                              通过（1 GiB，8.5s）
```

### 1. 交付分层

- `proto`：数据面帧常量与编解码（`FILE_FRAME_HEADER_BYTES`、`MAX_FILE_CHUNK_BYTES`、零长度 / 超限拒绝）；
- `transport`：`Session::open_data_stream` / `accept_data_stream`，每文件一条双向流，帧读写、FIN、截断检测；
- `platform`：`atomic_replace`（Unix `rename`，Windows `ReplaceFileW` → `MoveFileExW` 回退）、`set_mtime`、`available_space`（`statvfs` / `GetDiskFreeSpaceExW`）；
- `fs`：`PullTarget` 路径校验与父目录链创建、`FileSink` 临时文件 / 续传前缀重哈希 / 落盘前 BLAKE3 / 原子替换 / mtime、过期临时文件清理；
- `store`：`sync_log` 开始 / 计数 / 终局 / 启动补记，`commit_pull` 把基线 upsert 与日志计数放进同一事务；
- `engine`：`pull_file` / `pull_mapping` / `serve_file`，`FileOpen/Accept/Done/Abort` 编排、续传协商、剩余空间检查、进度回调；
- `cli`：`pull` 子命令、`RESUME_OFFSET` 能力位、启动时补记中断会话。

### 2. 退出标准证据

- 1 GiB 中断多次后内容完整：`one_gib_interrupted_twice_then_completes`
  真实 QUIC，先在第 64 MiB、第 128 MiB 处断开，目标路径始终不存在；第三次从临时文件续传至 1 GiB，
  `cmp` 与源文件一致；
- 强制杀进程后无半文件：双进程 CLI 实测，B 端 `pull` 传输 1 GiB 至约 223 MiB 时 `kill -9`；
  目标 `one-gib.bin` 不存在，`.localsync/tmp/.../<hash>.part` 保留 225 MiB；重启 `pull` 从该长度续传，
  `cmp` 通过；下一次启动把上次 `sync_log` 补记为 `status = 3 / interrupted`；
- 路径穿越与保留名：`malicious_paths_never_escape_the_mapping_root`（结构非法路径解码拒绝 + 2000 条伪随机
  路径，所有可接受路径的落点都在映射根内）、`prepare_rejects_a_symlinked_parent`、
  `prepare_rejects_windows_reserved_names`（Windows 主机，覆盖 `CON` / `NUL` / `COM1` / ADS / 尾随点）、
  `prepare_rejects_the_excluded_directory`（根级 `.localsync/` 保留区，含 Windows 大小写变体）；
- 数据面：`file_stream.rs` 三例（顺序 / 背压 / 独立流 / 零长度与超限拒绝）；
- 原子落盘与 mtime：`sink_writes_verifies_and_atomically_replaces`、`resume_rehashes_prefix_and_keeps_content`、
  `hash_mismatch_deletes_temp_and_keeps_target`、`set_mtime_roundtrips_within_filesystem_precision`；
- 端到端：`pull_creates_files_directories_mtime_and_baselines`（内容 / 空文件 / 目录 / mtime / 基线 / 第二轮零拉取）、
  `resumed_pull_reuses_temp_prefix_and_verifies_full_hash`、`interrupted_pull_leaves_no_half_target_and_resumes`。

### 3. 已知限制

- M5 只执行安全的 `Pull`（源端有、本机无）；覆盖、严格删除、冲突三选项由 M6 接管（见第十三节）；
- 文件传输串行执行（单文件一条流）；任务队列与有限并发仍未实现；
- `pull_mapping` 在清单暂存校验完成后把条目一次性交出给 `diff`；百万条清单会占用相应内存，
  按批从暂存表取仍是后续性能项；
- 临时文件固定放在 `.localsync/tmp`，与目标跨卷时原子替换会失败（目标保持旧内容、临时文件保留）；
  跨卷场景不在 v1 范围；
- 目录条目不保留 mtime（只创建目录 / 拉取文件）；文件 mtime 按源端值设置；
- 真实强杀是手工 CLI 验收；自动化测试用断开连接模拟同一磁盘状态（目标未创建、临时文件保留）；
- 启动补记（`sync_log.status = 0 → 3 / interrupted`）由 CLI 每次打开数据库时执行；同一数据目录不支持并发 CLI 进程。
  M6 仍未把恢复动作收敛到进程启动一次，见第十三节。

## 十三、M6 门禁记录

2026-12-04：

```bash
cargo fmt --all -- --check                                   通过
cargo clippy --workspace --all-targets --offline -D warnings  通过
cargo test --workspace --offline                              通过（270 passed / 0 failed / 1 ignored；M6 新增 18 个 m6_modes 用例）
cargo build --workspace --all-targets --offline               通过
cargo ndk -t arm64-v8a --platform 30 check -p localsync-platform -p localsync-fs   通过
```

M6 交付分布：

- `fs/src/trash.rs`：回收站 / 冲突归档 / 恢复 / 过期清理；
- `store/src/trash.rs`：`trash_index` 事务、待定基线、严格同步成功查询；
- `diff`：`Baseline.pending`、删除目录深度倒序；
- `engine/src/transfer.rs`：`sync_mapping`、`DeletePreview`、`SyncTerminal`、G1–G4、`verify_mapping`；
- `cli`：`pull --conflict/--yes`、待删清单确认、`Busy` 退让、`trash list/restore`。

M6 退出门槛证据：`doc/Roadmap.md` M6 进度节（18 个集成用例 + 回收站 / 存储单测）。

已知限制：

- G2 没有新增协议消息，租约只在本进程内；同时发起由引擎级测试覆盖，CLI 的 `pull` 不 accept 入站连接，两个 `pull` 进程不能直接互连；
- `verify_diff` 只按路径 / 大小 / 哈希计数，mtime 不参与；差异 > 0 记为 `Failed`；
- 类型冲突的目录→文件覆盖在宽松模式下也会把整个旧目录移入回收站 / conflicts（用户显式选择）；
- `trash_index.trash_path` 存平台编码的相对路径，没有独立编码列；
- 过期清理只处理有索引行的回收站内容，孤儿文件不自动清扫；
- `pull_mapping` 跳过 G3，CLI 必须用 `sync_mapping`；
- 文件传输仍串行，清单仍一次性交给 `diff`。

## 十四、M6 双机手工验收清单（Windows 11 + Debian）

目标：在真实局域网里用双 CLI 完成严格 / 宽松同步、冲突、回收站与一致性校验。**只用临时测试目录**；严格模式会删除目标端独有文件（先入回收站），不要把真实数据目录当目标。

> **验收调整（2026-12-04）**：本清单保留为 **M7 GUI 验收的参考用例**，M6 之后不单独执行双 CLI 手工矩阵。v0.1 只作为引擎完成标记；M7 首轮必须用真实目录覆盖本清单中的严格删除、覆盖、冲突、回收站与反向同步。

### 1. 拓扑与目录

| 主机 | 角色 | 数据目录 | 测试根目录 |
| --- | --- | --- | --- |
| Windows 11 | 创建映射 / 目标 / 反向源 | `<Windows 数据目录>` | `<Windows 测试根>` |
| Debian | 接受映射 / 源 | `<Debian 数据目录>` | `<Debian 测试根>` |

以上目录均为占位符，使用时替换为自选临时目录。

- 两台机器同一网段，Windows 网络配置文件为“专用”；
- 关闭 VPN / 确保路由器未开 AP 隔离；
- 两端使用同一提交（M6：`5c05b96`，文档修正：`35f31df` 之后）；
- 所有命令都带同一个 `--data-dir`；同一数据目录不要同时跑两个 CLI 进程。

### 2. 构建

Windows（PowerShell）：

```powershell
cd <仓库根>
cargo build --release -p localsync-cli
```

Debian：

```bash
# Windows 侧
git bundle create localsync-m6.bundle --all
scp localsync-m6.bundle <user>@<debian>:<临时目录>/

# Debian 侧
sudo apt install -y build-essential
git clone <临时目录>/localsync-m6.bundle <仓库目录> && cd <仓库目录>
cargo build --release -p localsync-cli
./target/release/localsync --help | grep -E 'trash|conflict'
```

### 3. 防火墙

Windows：首次 `serve` 弹窗时勾选“专用网络”；放行 UDP 5353 与 `serve` 端口（下面固定用 47001）。

Debian（ufw）：

```bash
sudo ufw allow 5353/udp
sudo ufw allow 47001/udp
```

手动 IP 兜底：`--to <对端IP>:47001`。

### 4. 配对（只需一次）

Debian：

```bash
DATA="<Debian 数据目录>"
mkdir -p "$DATA"
./target/release/localsync pair --wait --name debian \
  --listen 0.0.0.0:47001 --data-dir "$DATA"
```

Windows：

```powershell
$Data = "<Windows 数据目录>"
New-Item -ItemType Directory -Force $Data
.\target\release\localsync.exe pair --to <debian 设备ID前16位> --name win11 --data-dir $Data
```

两端显示同一 6 位短码后分别输入 `y`；不一致就取消并重试。记下 Debian 的设备 ID 前缀。

### 5. 建映射 + 接受

Windows 创建映射：

```powershell
$Root = "<Windows 测试根>"
New-Item -ItemType Directory -Force $Root
.\target\release\localsync.exe mapping create --peer <debian 前缀> --root $Root --mode loose --data-dir $Data
```

输出即 32 位 `mapping_id`，记作 `<mapping>`。

Debian 启动源端（保持运行）：

```bash
ROOT="<Debian 测试根>"
mkdir -p "$ROOT"
./target/release/localsync serve --scan --listen 0.0.0.0:47001 \
  --name debian --data-dir "$DATA"
```

Windows 发起一次对账（推送创建端列表）：

```powershell
.\target\release\localsync.exe connect --to <debian 前缀> --once --scan --data-dir $Data
```

Debian 侧看到 `映射对账完成` 后按 Ctrl-C 停掉 `serve`（避免同数据目录并发进程），然后：

```bash
./target/release/localsync mapping list --data-dir "$DATA"
./target/release/localsync mapping accept <mapping> --root "$ROOT" --data-dir "$DATA"
```

再重启 Debian 源端：

```bash
./target/release/localsync serve --scan --listen 0.0.0.0:47001 \
  --name debian --data-dir "$DATA"
```

### 6. 严格同步（含 G3 取消）

准备文件（注意用无 BOM、无换行的写入方式，避免“内容相同”被 CRLF 破坏）：

Debian：

```bash
printf 'same' > "$ROOT/same.txt"
printf 'from debian' > "$ROOT/from-debian.txt"
```

Windows：

```powershell
[IO.File]::WriteAllText("$Root\same.txt", "same")
[IO.File]::WriteAllText("$Root\win-only.txt", "win local only")
```

第一次严格同步，先测取消（不输入 `--yes`）：

```powershell
.\target\release\localsync.exe pull --to <debian 前缀> --mapping <mapping> `
  --mode strict --data-dir $Data
```

应打印方向与待删清单（`win-only.txt`），回答 `n`。检查：`win-only.txt` 仍在，未拉取 `from-debian.txt`，`trash list` 为空。

再执行并回答 `y`：

```powershell
.\target\release\localsync.exe pull --to <debian 前缀> --mapping <mapping> `
  --mode strict --data-dir $Data
```

预期：

- 拉取 `from-debian.txt`、`same.txt`；
- `win-only.txt` 消失，出现在 `.localsync\trash\<时间戳>\win-only.txt`；
- 结论“一致”，校验差异 0；
- `mapping list` 的 `待定=0`。

检查：

```powershell
Get-ChildItem $Root -Recurse
.\target\release\localsync.exe trash list --mapping <mapping> --data-dir $Data
Get-Content "$Root\.localsync\trash\<时间戳>\win-only.txt"
```

### 7. 宽松同步（只增不删）

Windows 新建 `win-only2.txt`；Debian 源端不创建它。执行：

```powershell
.\target\release\localsync.exe pull --to <debian 前缀> --mapping <mapping> `
  --mode loose --yes --data-dir $Data
```

预期：`win-only2.txt` 保留，`trash list` 不增加，结论一致，校验差异 0。

### 8. 覆盖入回收站

两端先有相同 `note.txt` 并宽松同步一次建立基线；然后只改 Debian 源端为 `v2`：

```bash
printf 'v2' > "$ROOT/note.txt"
```

Windows 再宽松同步。预期：`note.txt` 变为 `v2`；旧 `v1` 出现在 `trash list`。

### 9. 冲突三选项

新建 `conflict.txt`，两端写入不同内容（不经过同步 = 无基线）。Windows 依次测试：

```powershell
# 保留本地：内容不变，结论“未完全一致”，待定=1
.\target\release\localsync.exe pull --to <debian 前缀> --mapping <mapping> `
  --mode loose --conflict keep-local --yes --data-dir $Data

# 保留对方：本机内容变为源端，旧版入回收站，待定清零
.\target\release\localsync.exe pull --to <debian 前缀> --mapping <mapping> `
  --mode loose --conflict keep-remote --yes --data-dir $Data
```

再用 `conflict2.txt` 测试 `--conflict keep-both`：本机变为源端内容，旧版在 `.localsync\conflicts\<时间戳>\conflict2.txt`。

最后用 `conflict3.txt`，**不带 `--conflict`** 同步：内容不变，结论“未完全一致”，`mapping list` 待定=1；再加 `--conflict keep-remote` 清除。

### 10. 回收站撤销

```powershell
.\target\release\localsync.exe trash list --mapping <mapping> --all --data-dir $Data
.\target\release\localsync.exe trash restore <ID> --data-dir $Data
```

- 原路径不存在时恢复成功，内容与删除前一致；
- 原路径已被占用时恢复必须报错且不覆盖；
- 恢复后若再跑严格同步，源端没有该路径时会再次入回收站（预期）。

### 11. 反向同步

停掉 Debian `serve`；Windows 启动源端：

```powershell
.\target\release\localsync.exe serve --scan --listen 0.0.0.0:47001 --name win11 --data-dir $Data
```

Debian 作为目标执行严格同步（第一次需确认）：

```bash
./target/release/localsync pull --to <win11 前缀或 IP:47001> --mapping <mapping> \
  --mode strict --data-dir "$DATA"
```

检查 Debian 测试根目录与 Windows 源端一致（回收站内容保留在本机）。

### 12. 可选：阈值、续传、路径安全

- **101 条阈值**：在目标端造 101 个独有文件，再跑严格同步；即使不是首次也应弹出确认。
- **续传**：源端放 512 MiB 随机文件，Windows `pull` 中途 Ctrl-C；目标无半文件、`.localsync\tmp` 保留 `.part`；重跑从断点续传，SHA-256 与源端一致。
- **路径安全**：Debian 源端创建 `CON`、`a:b`、`a.` 等 Windows 非法名，Windows 拉取应拒绝而不是落盘。

### 13. 诊断

```bash
# Debian
sqlite3 "$DATA/localsync.db" \
 "select log_id,mode,status,pulled_files,deleted_items,conflicted_items,pending_items,verify_diff,abort_reason from sync_log order by log_id desc limit 5;"
```

```powershell
# Windows 若有 sqlite3
sqlite3 "$Data\localsync.db" "select log_id,mode,status,verify_diff from sync_log order by log_id desc limit 5;"
```

`sync_log.status`：`1=一致`、`2=未完全一致（待定）`、`3=失败`。

### 14. 判定清单

| # | 项目 | 通过条件 |
| --- | --- | --- |
| 1 | 配对 | 双端短码一致，重启后免配对 |
| 2 | 严格首次取消 | 回答 `n` 后无写入、无回收站记录 |
| 3 | 严格执行 | 待删清单展示，删除入回收站，校验差异 0 |
| 4 | 宽松 | 本机独有文件保留，校验差异 0 |
| 5 | 覆盖 | 旧版完整在回收站，目标为新版 |
| 6 | 冲突 keep-local | 内容不变，待定=1 |
| 7 | 冲突 keep-remote | 目标为源端版本，旧版在回收站，待定=0 |
| 8 | 冲突 keep-both | 旧版在 `.localsync/conflicts/` |
| 9 | 回收站恢复 | 原路径空时成功；占用时拒绝 |
| 10 | 反向同步 | 反向严格同步后两端一致（源端为真值） |

> G2 同时发起的仲裁由 `crates/engine/tests/m6_modes.rs::simultaneous_strict_sync_keeps_only_the_smaller_device_direction` 覆盖；CLI 的 `pull` 只发起连接、不 accept 入站连接，两个 `pull` 进程不能直接互连，因此不作为双机手工项。

## 十五、M7a 门禁记录（2026-12-04）

**范围**：引擎侧用户面，不含 Slint。`Engine::prepare_sync` / `execute_sync`、`HostHandle` 命令 / 事件通道、宿主（发现、入站信任闸门、出站配对 / 对账 / 预演 / 执行、本地映射与回收站）。

```bash
cargo fmt --all -- --check                                   通过
cargo clippy --workspace --all-targets --offline -D warnings  通过
cargo test --workspace --offline                              通过（283 passed / 0 failed / 1 ignored）
cargo build --workspace --all-targets --offline               通过
```

M7a 新增证据：

- `crates/engine/tests/m7_preview.rs`（3 个用例）：预演不写用户数据与回收站；取消释放严格方向后可以重新预演；执行时传入的冲突选择生效；宽松模式不删除。第二轮预演不触发确认、执行零动作。
- `crates/engine/tests/m7_host.rs`（3 个用例）：两个宿主经命令 / 事件通道完成短码配对（两端短码一致）、映射创建 / 对账 / 接受、预演、执行与断开；未配对设备被拒绝；严格同步删除后可列出回收站并撤销恢复。
- M6 的 18 个模式用例与全量门禁保持全绿；CLI 只把 `trash restore` 改为调用 `engine::restore_trash`，语义不变。

**已知边界**：

- 同一时刻只处理一条会话；出站连接期间不服务对端的反向请求（与 CLI `pull` 一致），对端会在自己的会话里超时重试；
- 宿主不内置自动重连与退避，UI 负责重试；
- 进度事件逐条转发、不合并；UI 层须按文件 / 百分比自行采样（`cli` 的 `pull` 已这么做）；
- 严格删除确认以 UI 展示 `Preview.confirmation` 后显式发 `SyncExecute` 为准，宿主不再二次弹窗；
- 入站服务期间不处理 UI 命令（宿主阻塞在 `Engine::serve`），需要断开才能操作本地映射；
- 未接入 mDNS 的自动化测试用 `discovery = false` + `127.0.0.1`；真实网络仍由 CLI 与 M7e 验收覆盖。

## 十六、M7b 前置：许可与私钥保护（2026-12-04）

决策（`doc/Roadmap.md` 第六节）：

- Slint 许可：**GPLv3**；仓库根新增 `LICENSE`（GNU GPL v3 全文），`Cargo.toml` 的 `[workspace.package]` 增加 `license = "GPL-3.0-only"`；
- Debian 私钥保护：**Secret Service**；无钥匙环时回退 `0700` 目录 + `0600` 文件并告警。

实现：

- `crates/platform/src/keyring.rs`：Secret Service 阻塞适配，条目属性 `service=localsync` / `type=identity` / `dir=<数据目录路径字节>`，同一用户的不同 `--data-dir` 实例不共享身份；`create_item(..., replace = true)`；连接 / 集合 / 条目锁定会主动解锁，用户取消解锁按错误上抛；D-Bus 存在但没有钥匙环守护进程（`ServiceUnknown` / `NameHasNoOwner`）按不可用回退文件；
- `crates/platform/src/storage.rs`：`IdentityStore` 新增 `protection()` 与 `file_only()`；钥匙环已有条目优先、旧文件迁移后删除、钥匙环失败不静默降级（测试用 `KeyringAccess` 假实现覆盖 6 条路径）；
- `crates/cli`：启动告警改用 `IdentityStore::protection()`，只有 `FilePermissions` 才提示；
- `crates/engine`：`HostEvent::Ready` 携带 `key_protection`，UI 可显示当前保护级别。

证据：

```bash
cargo test -p localsync-platform --offline    通过（25 passed；含 7 个钥匙环迁移 / 降级 / 损坏用例）
```

**验证边界**：

- D-Bus 适配层只做了编译验证（独立临时 crate，secret-service 5.1.0），未在真实 gnome-keyring / KWallet 上运行；
- 本机无 Linux C 工具链，`cargo check --target x86_64-unknown-linux-gnu` 被 `ring` 的构建脚本挡住，不能作为 Debian 构建证据；
- 必须在 Debian 桌面（有钥匙环）、SSH / 无 D-Bus、钥匙环锁定取消三条路径上手工验证后，才能把第七节风险项标为关闭。

## 十七、M7b 门禁记录（2026-12-04）

**范围**：`crates/ui` Slint 骨架。只展示宿主真实提供的设备、监听地址、私钥保护与发现列表；配对、映射、差异、冲突、回收站界面留到 M7c–M7e。Slint 1.18.1（精确版本），`backend-winit` + `renderer-software`，与 T1 真机验证的版本一致。

```bash
cargo fmt --all -- --check                                    通过
cargo clippy --workspace --all-targets --offline -- -D warnings 通过
cargo test --workspace --offline                               通过（Debian 286 / Windows 289，均 0 failed / 1 ignored）
cargo build --workspace --all-targets --offline                通过
cargo build -p localsync-ui --offline                          通过（Debian：target/debug/localsync-ui；Windows：target/debug/localsync-ui.exe）
cargo test -p localsync-ui --offline                           通过（5 个用例）
```

M7b 证据：

- `crates/ui`：`HostHandle` 启动、100ms 定时器非阻塞取事件、设备 / 保护级别 / 发现列表展示、退出时停止宿主；
- 单元测试：`peer_rows` 名称与地址映射、`peer_display_name` 后缀剥离、`short_hex` 前缀、`protection_label` / `terminal_label` 全分支、默认设备名非空且 ≤64 字节；
- 启动冒烟：`LOCALSYNC_DATA_DIR=<临时目录> localsync-ui.exe` 运行 6 秒未 panic（超时终止），数据目录生成 `identity.key`（Windows DPAPI）与 `localsync.db`。

### Debian 原生构建与视觉验收（2026-12-05）

**环境**：Debian 13 (trixie) x86_64，Rust 1.100.0，KDE Plasma Wayland 2880×1800 / 200%，XWayland X11 100% 与 200%（`WINIT_X11_SCALE_FACTOR=1/2`），Noto Sans CJK，Secret Service 可用。

**范围**：仅 M7b 骨架已存在的状态——空态、发现中 / 已发现、1–2 台设备、最小窗口、深色模式、焦点与退出；配对、映射、同步、冲突、回收站未实现，不在本轮范围。

**验收中发现并修复**：

1. 窗口被 `width` / `height` 锁成固定尺寸（`WM_NORMAL_HINTS` 的 min=max=800×560，无法缩放 / 最大化）。改为 `preferred-*` 初始尺寸 + `min-width/min-height`（640×420），窗口可缩放且最小尺寸不重叠；
2. 顶部元信息行溢出：64 字符设备 ID 与 “Secret Service” 被裁切。设备 ID 只显示前 8 字节并在悬停 tooltip 给出完整值；元信息改为四列（设备 / 监听 / 私钥保护 / 映射）；
3. 发现列表用 `ScrollView` + 无高度卡片，单台设备时卡片撑满整页、标题与详情分离。改为 `ListView` 固定高度卡片，标题 / 主机 / 地址三行，超长内容省略 + 悬停完整信息；
4. 宿主启动时的 `Mappings(0)` 事件覆盖状态行，界面上出现“映射 0 条（管理界面在 M7d 接入）”。映射数量改为独立字段，不再抢占发现状态；
5. 硬编码颜色在深色模式下对比度不足（`#666` / `#f5f5f5` / 绿色状态）。统一改用 `Palette`；深色模式下背景、卡片、按钮与状态色均自动适配；错误状态使用独立的红色 `status-error`；
6. 移除界面中的 M7b / M7c / M7d 内部里程碑字样；mDNS 服务类型后缀与主机名末尾点不再显示；
7. 补充 2 个单元测试（后缀剥离、ID 截断），UI 用例由 3 增至 5。

**人工检查**：

- 中文标题 / 正文 / 按钮无缺字、无截断；100% 与 200% 下布局一致；
- 100% 空态、2 台设备、640×420 最小尺寸（列表可滚动）均无重叠；
- 200% 深色模式（临时切换到 BreezeDark 后已恢复 BreezeLight）下文字 / 卡片 / 按钮可读；
- 设备 ID tooltip 显示完整 64 字符；设备卡片悬停显示完整主机与地址；
- Tab 焦点落在“退出”并显示焦点框，Enter 退出，Esc 不退出；标题栏关闭同样退出；进程无残留、无 panic 日志；
- 原生 Wayland 与 XWayland 均完成一轮；Wayland 下窗口已出现最大化按钮，证明固定尺寸问题已解除。

**截图**（Debian，客户端区域；Wayland 含系统标题栏）：

- [100% 空态](visual/m7b/debian-x11-100-empty.png)
- [100% 2 台设备](visual/m7b/debian-x11-100-peers.png)
- [100% 最小窗口 640×420](visual/m7b/debian-x11-100-min-640x420.png)
- [200% 空态](visual/m7b/debian-x11-200-empty.png)
- [200% Tab 焦点](visual/m7b/debian-x11-200-focus.png)
- [100% 设备卡片 tooltip](visual/m7b/debian-x11-100-peer-tooltip.png)
- [200% 设备 ID tooltip](visual/m7b/debian-x11-200-device-tooltip.png)
- [200% 深色模式](visual/m7b/debian-x11-200-dark-peers.png)
- [Wayland 200% 已发现设备](visual/m7b/debian-wayland-200-peers.png)

### Windows 验收（部分，2026-12-05）

**环境**：Windows 11 24H2（build 26100）x86_64，rustc 1.99.1，系统 DPI 96（100%）；深色测试临时把 `AppsUseLightTheme` 切到 0，截图后已恢复为 1。

**门禁**：fmt / clippy `-D warnings` / `cargo test --workspace`（289 passed / 0 failed / 1 ignored）/ `build --all-targets` / Android NDK check 全绿。

**人工检查**：

- 100% 空态与发现态正常；两个实例可互相发现（同时看到局域网内其他设备）；中文无缺字；
- 窗口可缩放、最大化；最小窗口 640×420 下无重叠，设备 ID 省略 + tooltip 正常；
- 深色模式：客户端区域随 `Palette` 切换；**Win32 原生标题栏仍为浅色**；
- 字体回退：`SLINT_DEFAULT_FONT` 指向无中文字形的 `arial.ttf`，中文仍由系统字体回退渲染；
- `SLINT_SCALE_FACTOR=1.5` 模拟 150%：窗口 1216×879，布局无重叠（非系统显示缩放）；
- 键盘：Tab 后 Enter 退出、Esc 保持运行；标题栏关闭 2 秒内退出，无残留进程；
- 私钥保护显示 `DPAPI`，无文件权限告警；无 panic / stderr 输出。

**截图**：

- [100% 空态](visual/m7b/windows-100-empty.png)
- [100% 发现态](visual/m7b/windows-100-peers.png)
- [150% 模拟缩放](visual/m7b/windows-150-simulated.png)
- [深色客户端](visual/m7b/windows-dark-client.png)
- [最小窗口 640×420](visual/m7b/windows-min-640x420.png)
- [字体回退](visual/m7b/windows-font-fallback.png)

**证据边界**：

- Windows 真实系统 150% DPI 未验证：本轮用 `SLINT_SCALE_FACTOR=1.5` 覆盖缩放因子，验证布局路径，未覆盖 winit 的系统 DPI 感知与系统字体缩放；
- Windows 深色模式下原生标题栏仍为浅色（客户端区正常），列为 M7f 视觉项；
- Windows 键盘用 `WM_KEYDOWN` 合成事件验证，不是物理键盘；无头自动化未覆盖真实焦点链的视觉表现；
- Debian 的 150% 同样未单独验证（只跑了 100% / 200%）；系统字体缺失的场景用“默认字体无中文字形”近似，不是真正缺字体；
- 错误状态红色样式已接入但未由真实宿主错误触发截图；M7c–M7e 的配对、映射、同步、冲突、回收站状态尚不存在，不能提前按 M7f 清单验收；
- 窗口关闭 / Enter 退出仅在空闲宿主上验证；入站会话进行中的退出仍受 M7a 的串行宿主边界约束，未在本轮覆盖；
- 原生 Wayland 截图包含系统标题栏与默认 winit 图标；应用图标与品牌化留到 M7f / M9；
- 同一提交顺带修掉了新版 clippy 在 `platform` / `discovery` / `engine` / `cli` 报出的等价写法（`as_chunks`、`is_multiple_of`、合并 `if let`），不改变行为。

**M7b 收尾（2026-12-05）**：其余骨架项经用户复核通过，M7b 标为完成；Windows 真实系统 150% DPI 与深色原生标题栏转入 M7f 统一验收（第十八节清单保持未勾选）。

## 十八、M7f 视觉验收清单（进行中：2026-12-06 实现，Windows 本机部分验证）

目标：M7e 功能验收完成后，在 Windows 11 + Debian 各跑一轮，每项留截图，不改变同步语义。

> M7b 已在 Debian 与 Windows 覆盖其中适用于骨架的部分：`Palette` 单一颜色来源、中文、100% / 200%（Windows 为 150% 模拟）、深色客户端、最小窗口、Tab / Enter / Esc、空态与发现态（见第十七节截图）。Windows 深色标题栏、最大化留白与其余功能状态仍待 M7e 后统一验收；本节复选框保持未勾选。
>
> 2026-12-06：M7f 实现已完成，Windows 本机补了深色标题栏、预演头部重排、640 宽模式按钮与 Esc 关闭对话框的证据（见第二十二节与本地系统内证据）。**系统内完整清单仍缺 Debian 一轮与 Windows 真实 150% 系统缩放**，因此以下复选框保持未勾选，待 M7e Debian 双机验收一并执行后统一勾选。

### 1. 主题与排版

- [ ] 主题（Slint Fluent / Material / Cosmic 或自定义 token）在两端一致，颜色 / 圆角 / 间距 / 字号层级只有一个来源；
- [ ] 中文标题、正文、按钮无缺字、无截断；长路径在列表中省略，悬停可看完整路径；
- [ ] 字节数、条目数、百分比等数字对齐，进度更新时不抖动。

### 2. 状态覆盖

- [ ] 无设备、发现中、已发现、连接中、已连接、断开、未配对、配对短码、配对失败；
- [ ] 无映射、待接受、授权撤销；
- [ ] 同步预演（空 / 仅新增 / 覆盖 / 删除）、进度、完成、待定、校验失败；
- [ ] 冲突三选项、严格删除确认、回收站空 / 有内容 / 已恢复；
- [ ] 错误状态给出可读原因与下一步建议，不是裸错误码。

### 3. 平台

- [ ] Windows 100% / 150% DPI；Debian X11（Wayland 若支持）各一次；
- [ ] 深色模式、最小窗口尺寸、窗口缩放后列表与按钮不重叠；
- [ ] 系统字体缺失时有合理回退。

### 4. 交互

- [ ] Tab 焦点顺序合理，Enter / Esc 行为一致；
- [ ] 危险操作（严格删除 / 覆盖）有明确视觉区分与二次确认；
- [ ] 界面中不出现占位控件、假数据或未接线的按钮。

## 十九、M7c 门禁记录（2026-12-05）

> M7l（2026-12-06）起，“发现”不再占用顶部页签，改为设备页“添加设备”打开的应用内子窗口；本节 `m7c-*` 截图已更新为子窗口形态，历史功能范围不变。

**范围**：设备发现、配对短码与信任展示。只扩展引擎用户面事件与 `crates/ui`，不新增协议消息、不改同步语义；映射、差异、冲突与回收站界面仍属 M7d–M7e。

**契约变更**：

- `HostEvent::Trusted(Vec<TrustedDeviceView>)`，`TrustedDeviceView` 带完整 `DeviceId`、展示名、`paired_at`、`last_seen_at`、`last_addr`；
- 宿主启动时（`Ready` / `Mappings` 之后）、每次配对成功后、以及建立会话后（刷新最近连接时间 / 地址）下发；未配对 / 已撤销设备不进入列表；
- 发现列表 `PeerView` 仍只携带 8 字节前缀，UI 用前缀与信任列表匹配后显示「已配对」；前缀不作身份使用。说明见 `doc/Design.md` 第五节。

**UI**：

- 发现卡片：信任徽标、「配对 / 连接」按钮（按信任状态二选一），连接 / 配对进行中禁用；
- 「等待对端配对…」入口：让对端发起配对，沿用 M7a 的宿主语义；
- 配对浮层：短码按 3 + 3 分组，确认 / 取消后进入「等待对端确认 / 正在取消」状态；确认前不可关闭；配对期间发现事件不覆盖短码状态行；等待模式下一次配对失败后浮层保留并允许继续等待（与 CLI 语义一致），取消后关闭；主动拨号失败则关闭浮层；
- 已配对设备列表：短 ID + tooltip 完整 ID、配对时间、最近连接时间与地址（相对时间）；
- 会话条：已连接时显示对端名与「断开」。

**测试与门禁**：

```bash
cargo fmt --all -- --check                                    通过
cargo clippy --workspace --all-targets --offline -- -D warnings 通过
cargo test --workspace --offline                               通过（296 passed / 0 failed / 2 ignored；ignored = M5 1 GiB 手动用例 + M7c 截图生成器）
cargo build --workspace --all-targets --offline                通过
```

- 引擎：`crates/engine/tests/m7_host.rs` 新增 `trusted_devices_are_reported_at_startup_and_after_pairing`（启动空列表；配对后双端各一条，完整 ID / 名称 / 配对时间；建立会话后刷新最近连接时间与地址）；
- UI：`crates/ui` 11 个用例，其中 `pairing_and_trust_events_drive_the_window_state` 用无头 Slint 后端真实创建组件，驱动 `Ready → Peers → PairCode → Paired → Trusted → Connected → Disconnected` 并断言浮层、状态行、信任徽标与连接条；`wait_mode_keeps_overlay_after_failure_until_cancel` 覆盖等待模式失败 / 通用错误保留浮层、取消后关闭；其余覆盖前缀匹配、相对时间边界、短码分组、标签全分支；
- 启动冒烟：两个实例（不同数据目录）同时运行 8 秒，窗口无 panic、stderr 为空。

**测试依赖**：`crates/ui` 增加 dev-dependency `i-slint-backend-testing = "=1.18.1"`（`renderer-software`）与 `image = "0.25"`（仅 png），用于无头创建 Slint 组件、渲染布局截图与断言事件结果；版本必须与 `slint` 精确一致（crate 自身要求 `=x.y.z`），不进入发布产物。

**无头布局截图**（软件渲染，非系统窗口；用于布局回归，不代表 Windows / Debian 原生外观）：

- [空态 900×600](visual/m7c/empty-900x600.png)
- [发现态 900×600](visual/m7c/discovered-900x600.png)
- [发现态 640×420 最小窗口](visual/m7c/discovered-min-640x420.png)
- [配对浮层 900×600](visual/m7c/pairing-900x600.png)
- [配对浮层 640×420 最小窗口](visual/m7c/pairing-min-640x420.png)

重新生成：

```bash
cargo test -p localsync-ui --offline render_m7_screenshots -- --ignored
# 输出到 target/m7-screenshots/，再按需拷入 doc/visual/m7c/
# 注意：M7d 起布局有变化（退出移入标题栏、紧凑模式），重新生成的 M7c 截图与本节存档的 M7c 提交时截图略有差异
```

截图检查发现并修复：最小窗口下发现卡片高度 88px 超过列表可用高度，卡片与按钮被裁切；改为 `root.height < 480px` 时卡片 64px、隐藏主机 / 地址两行（tooltip 仍可看），侧栏卡片 56px、隐藏短 ID 行；同时收紧外层 padding / spacing。

**已知边界**：

- 信任列表只读：宿主尚无解除配对 / 撤销信任命令；
- 配对需要一端先进入等待模式，双机真实 GUI 配对与端到端操作并入 M7e 真机验收；
- 配对后未再建立会话时「最近连接」显示「从未连接」（`paired_at` 与 `last_seen_at` 是两条独立记录）；
- 相对时间为固定中文文案，未做本地化；未改动 M7f 的视觉检查项；
- 配对浮层与信任列表只做了 900×600 / 640×420 的无头软件渲染截图，尚未在 Windows / Debian 系统内做人工视觉验收（100% / 150% / 深色），M7c 仍为进行中。

## 二十、M7d 门禁记录（2026-12-05）

> 历史记录：当时的「设备 / 映射」页签已在 2026-12-06 的设备中心重构中改为「设备 / 本机 / 发现 / 回收站」，映射列表移入设备详情；当前结构以第二十四节为准。

**范围**：映射管理 / 授权、差异预演视图、同步进度。复用 M7a 已有的命令 / 事件；仅给 `ConnectionView` 增加 `outbound` 方向标记（不新增协议消息、不改会话语义）。冲突三选项、G3 删除确认、回收站撤销仍属 M7e。

**UI**：

- 页签「设备 / 映射」：页签与退出按钮在标题栏，断开按钮内联在状态行；最小窗口下由 `compact` 属性切换紧凑布局；
- 入站会话（`outbound = false`）期间宿主不处理本地命令，UI 禁用创建 / 接受 / 删除 / 撤销与预演，并显示「对端发起会话中」提示；
- 映射列表与详情：对端名、根目录、默认模式、创建端、代数、摘要、状态；待接受映射提供目录输入；
- 创建 / 接受 / 删除 / 撤销授权对话框：确认前可取消；发送后保持打开，成功由 `Mappings` 事件关闭，失败在对话框内显示原因并保留输入；
- 预演：宽松 / 严格单次覆盖；统计行与逐项差异（一致项折叠）；G3 待确认或存在冲突时禁用执行并提示 M7e；
- 执行：仅在无 G3 且无冲突时开放；进度条 + 当前文件字节 / 续传起点；终局显示汇总；
- `compact` 由 Rust 定时器按窗口逻辑高度（< 520px）维护，避免在布局内部绑定 `root.height` 产生 Slint binding loop。

**门禁**：

```bash
cargo fmt --all -- --check                                    通过
cargo clippy --workspace --all-targets --offline -- -D warnings 通过
cargo test --workspace --offline                               通过（307 passed / 0 failed / 2 ignored；ignored = M5 1 GiB 手动用例 + M7 截图生成器）
cargo build --workspace --all-targets --offline                通过
```

**测试**：

- UI 22 个用例（新增 11 个）：`inbound_session_disables_mapping_actions`、`mapping_rows_label_state_origin_and_selection`、`selecting_pending_mapping_shows_accept_state`、`preview_blocks_execute_for_confirmation_and_conflicts`、`progress_and_finish_update_sync_state`、`dialog_keeps_input_on_error_and_closes_after_mappings`、`dialog_command_maps_ui_fields_to_commands`、`disconnect_clears_preview_and_connect_permission`、`preview_rows_skip_same_and_mark_destructive_actions`、`format_bytes_covers_units`、`parse_mapping_id_roundtrips_hex`；
- 启动冒烟：两个实例（不同数据目录）同时运行 8 秒，窗口无 panic、stderr 为空。

**无头布局截图**（软件渲染，非系统窗口）：

- [映射列表与详情](visual/m7d/mappings.png)
- [待接受映射](visual/m7d/pending-accept.png)
- [预演结果](visual/m7d/preview.png)
- [同步进度](visual/m7d/progress.png)
- [同步终局](visual/m7d/finished.png)
- [创建映射对话框](visual/m7d/create-dialog.png)
- [接受映射对话框](visual/m7d/accept-dialog.png)
- [640×420 映射列表紧凑模式](visual/m7d/mappings-min-640x420.png)
- [640×420 预演紧凑模式](visual/m7d/preview-min-640x420.png)

重新生成：

```bash
cargo test -p localsync-ui --offline render_m7_screenshots -- --ignored
# 输出到 target/m7-screenshots/，M7c 与 M7d 截图会一起生成
```

**布局检查中发现并修复**：

- 会话条与状态行的“已连接”信息重复，且占用 34px 高度；改为断开按钮内联在状态行，退出移入标题栏；
- 窗口 640×420 下映射详情底部操作被裁切；进入紧凑模式时隐藏副标题 / 元信息 / 预演说明并收紧间距；
- 最初用 `root.height` 条件切换紧凑布局，Slint 报告 binding loop 警告；改为 Rust 定时器维护 `compact` 属性，布局不再依赖自身高度。

**已知边界**：

- 严格首次同步（G3）与冲突需要 M7e 的确认 / 三选项，本轮只能预演不能执行；
- 不提供原生目录选择（路径手输），不提供执行期取消（宿主在 `execute_sync` 期间不处理命令，UI 仅在预演阶段提供取消）；
- 映射默认模式创建后不可修改，只能单次覆盖；撤销授权只对创建端展示，镜像映射删除由创建端发起；
- 入站会话期间不能执行本地映射 / 同步操作，需对端结束会话或本端断开；这是 M7a 串行宿主语义的体现，UI 已显式禁用并提示；
- 未在 Windows / Debian 系统内做人工视觉验收，双机真实同步（含映射创建 / 接受 / 预演 / 执行）并入 M7e；
- 无新增依赖，沿用 M7c 的 dev-dependencies。

## 二十一、M7e 门禁记录（2026-12-05）

**范围**：冲突三选项、严格删除确认、回收站撤销。复用 M7a 的命令 / 事件；`PreviewItemView` 增加 `path_key`，`engine` 重导出 `ConflictChoice`，不新增协议消息。真实双机 GUI 验收仍待执行。

**契约变更**：

- `PreviewItemView.path_key: PathKey`：逐路径冲突选择回传给 `SyncExecute`；UI 不自行编码路径。
- `localsync_engine::ConflictChoice` 重导出，UI 不必依赖 `diff` 领域 crate。
- G3 继续使用 `DeletePreviewView`；回收站继续使用 `TrashList` / `Trash` / `TrashRestore`。

**UI**：

- 「处理冲突」对话框：逐项三选项、批量选择、草稿与已提交分离；全部选择后才能保存 / 执行；保留本地会落待定。
- 严格删除确认对话框：方向、首次严格同步标记、完整待删清单；确认后才发送 `SyncExecute`，取消零写入。
- 「回收站」页签：按映射合并 `Trash` 事件，打开页签自动请求 `TrashList`；恢复按钮按 `restorable` 禁用，目标已存在时显示原因。`restorable` 的唯一判定是 `fs::restore_available`（副本存在且原路径空闲），与 `restore_from_trash` 的拒绝条件同源；CLI `trash list` 复用同一判定，状态为 `可撤销` / `目标已存在` / `缺失`。
- 冲突 / 删除确认 / 映射对话框互斥由遮罩层保证；入站会话期间回收站刷新与恢复禁用。

**门禁**：

```bash
cargo fmt --all -- --check                                    通过
cargo clippy --workspace --all-targets --offline -- -D warnings 通过
cargo test --workspace --offline                               通过（310 passed / 0 failed / 2 ignored；ignored = M5 1 GiB 手动用例 + M7 截图生成器）
cargo build --workspace --all-targets --offline                通过
```

**测试**：

- 引擎：`conflict_choices_round_trip_through_the_channel` 覆盖 `PreviewItemView.path_key` 与实际冲突执行；
- UI 24 个用例（新增 / 重写）：`preview_gates_execute_on_conflicts_and_delete_confirmation`、`conflict_rows_and_choice_mapping`、`trash_rows_show_peer_kind_size_and_time`、`trash_events_merge_per_mapping_and_reset_on_refresh`，以及原有事件序列 / 映射 / 对话框用例；
- 启动冒烟：两个实例同时运行 8 秒，窗口无 panic、stderr 为空。

**无头布局截图**（软件渲染，非系统窗口）：

- [冲突预演（待处理提示与入口）](visual/m7e/preview-conflicts.png)
- [处理冲突对话框](visual/m7e/conflicts.png)
- [严格删除预演（确认入口）](visual/m7e/preview-delete.png)
- [严格删除确认对话框](visual/m7e/delete-confirm.png)
- [回收站页签](visual/m7e/trash.png)
- [640×420 回收站](visual/m7e/trash-min-640x420.png)

重新生成：

```bash
cargo test -p localsync-ui --offline render_m7_screenshots -- --ignored
# 输出到 target/m7-screenshots/，M7c–M7e 截图一起生成
```

**已知边界**：

- **真实双机 GUI 验收未执行**：冲突三选项、严格删除确认、回收站恢复需要 Windows + Debian 真实目录验证，M7e 仍为进行中；
- 冲突必须逐项或批量选择，未选择不得执行；执行期间宿主不处理取消命令，UI 只在预演阶段提供取消；
- G3 确认对话框取消只回到预演，不发送执行命令；预演占用的严格方向租约由「取消预演」/ 切换页签释放；
- 回收站恢复目标已存在时拒绝覆盖；孤儿 `.localsync/trash` 文件不自动清理（沿用 M6 边界）；
- 回收站页签在入站会话期间不刷新（宿主串行语义），会话结束后可手动刷新；
- 无新增依赖；截图仍为无头软件渲染，不代表系统原生外观。

### 真机验收第一轮缺陷修复（2026-12-05）

真实双机（Windows 11 ↔ Debian）S0 发现、S1 配对、S2 映射完成后暂停验收，修复以下缺陷；修复后从 S1 重跑验收。

- **空闲断连**：配对短码核对、预演阅读、冲突选择期间连接无业务报文，quinn 默认 30 s 空闲超时导致点确认即报「流写入失败」。`PeerEndpoint` 统一设置 `keep_alive_interval = 5 s`、`max_idle_timeout = 60 s`，客户端与服务端共用同一 `TransportConfig`（`crates/transport/src/lib.rs`、`tls.rs`）。
- **配对不写最近连接**：`Store::pair_device` 增加 `addr` 参数，同一事务写 `last_seen_at` / `last_addr` 并保留最早 `paired_at`；宿主与 CLI 调用点同步更新。
- **状态行卡住**：接受 / 创建映射的对话框完成后，UI 按当前会话恢复「已连接：… / 对端已连接：… / 已发现 N 台设备」，不再停在「正在提交映射操作……」。
- **错误不落日志**：`HostEvent::Error` / `PairFailed` 写 stderr，GUI 错误可在 `ui.log` 中取证。

新增测试：

- `crates/transport`：`keep_alive_keeps_idle_control_stream_usable`（600 ms 空闲上限 + 100 ms 保活，空闲 1.5 s 后控制流仍可收发）；
- `crates/ui`：`mapping_dialog_completion_restores_connection_status`；
- `crates/store`：`pair_device_sets_trust_and_pairing_time_once` / `note_connection_registers_pending_device_and_keeps_trust` 覆盖最近连接字段。

门禁：

```bash
cargo fmt --all -- --check                                     通过
cargo clippy --workspace --all-targets --offline -- -D warnings  通过
cargo test --workspace --offline                                 通过（309 passed / 0 failed / 2 ignored）
cargo build --workspace --all-targets --offline                  通过
ANDROID_JAR=... ANDROID_D8_JAR=... cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline  通过
```

Windows 交叉检查未在本机执行：Debian 未安装 `x86_64-pc-windows-msvc` 目标，修复不涉及平台专属代码，由 Windows 侧构建验证。

## 二十二、M7f 门禁记录（2026-12-06）

**范围**：视觉与交互打磨，不改变同步语义、不新增协议消息或宿主命令。M7e 的 Debian 双机验收仍待执行，因此 M7f 只记为「实现完成、验收进行中」。

**主题与排版**：

- 新增 `crates/ui/ui/theme.slint`：`Theme` 全局是间距、圆角、字号层级、语义色（危险 / 警告 / 遮罩）与卡片尺寸的唯一来源；常规前景 / 背景 / 边框继续取 Slint `Palette`，深浅色由控件库统一切换。
- `crates/ui/ui/main.slint` 移除全部字面色值、字面间距 / 字号 / 圆角（`grep` 校验），`build.rs` 监听 `theme.slint`。
- 预演头部重排：标题行内联「处理冲突 / 执行同步 / 取消预演」，统计合并为单行，移除「逐项差异」说明行；完整分类与一致项放入统计行的悬停提示。紧凑窗口操作退到第二行。
- 预演差异行高 56 → 44 px，尺寸列固定 112 px 右对齐并带 tooltip；差异列表在 900×600 下由约 2 行提升到 ≥5 行（新用例按 `行高 + 行间距` 断言可用列表空间 ≥ 5 × 行距）。
- 「本次模式」由下拉框改为「宽松 / 严格」两枚切换按钮，640 宽不再出现弹层文案截断；模式说明随选择即时更新。
- 设备元信息行只在「设备」页展示，映射 / 回收站页把纵向空间留给列表；完整信息仍在标题 tooltip。
- 状态文案：空发现改为「正在搜索同一 WiFi 下的设备…」；宿主错误追加可读的下一步建议；配对失败非等待模式提示「请让对端进入等待后重试」。
- 危险操作：严格删除对话框改为危险色描边 + 「危险」徽标 + 危险色说明，待删清单左对齐；覆盖行继续用警告色，二次确认不变。

**平台与交互**：

- Windows 原生标题栏跟随深浅色：`platform::set_dark_title_bar` 调 `DwmSetWindowAttribute(DWMWA_USE_IMMERSIVE_DARK_MODE)`，旧系统回退属性号 19；UI 从 winit 句柄取原始 HWND，无原生窗口时静默跳过。
- 自定义对话框（配对 / 映射 / 冲突 / 删除确认）包 `FocusScope`：Esc 等同「取消」；配对 / 提交进行中不响应 Esc；创建 / 接受映射的路径输入框打开即聚焦，输入后 Esc 仍可取消。
- 无新增同步语义；`slint` 增加 `unstable-winit-030` 特性仅用于读取窗口句柄，`windows-sys` 增加 `Win32_Graphics_Dwm`。

**新增测试（UI 37 passed / 1 ignored；platform 26 passed）**：

- `preview_header_leaves_room_for_five_rows`：900×600 下预演列表空间 ≥ 5 × 行距，640×420 下列表空间 > 0。
- `escape_closes_custom_dialogs`：四类自定义对话框 Esc 取消；提交中 / 配对中不取消。
- `create_dialog_focuses_path_input_and_keeps_escape`：创建对话框输入框自动聚焦且 Esc 冒泡。
- `title_bar_sync_is_a_no_op_without_native_window`：测试后端无原生窗口时标题栏同步不 panic。
- `platform::window::invalid_handle_is_a_no_op`：非法句柄返回 false，不 panic。

**门禁（2026-12-06）**：

```bash
cargo fmt --all -- --check                                       通过
cargo clippy --workspace --all-targets --offline -- -D warnings   通过
cargo test --workspace --offline                                  通过（327 passed / 0 failed / 2 ignored）
cargo build --workspace --all-targets --offline                   通过
cargo ndk -t arm64-v8a --platform 30 check -p localsync-platform -p localsync-fs   通过
```

- Linux 目标交叉检查仍受本机缺少 `x86_64-linux-gnu-gcc` 限制，未执行；Windows 宿主已验证 `window.rs` 的 Windows 分支，Android 检查覆盖非 Windows 分支。

**证据**：

- 无头布局截图由 `render_m7_screenshots` 用例生成（产物不入库）；覆盖预演密集列表、640 宽严格模式与 640 宽冲突 / 删除对话框；生成命令 `cargo test -p localsync-ui --offline render_m7_screenshots -- --ignored`。
- Windows 系统内截图（本地证据）：浅色标题栏、深色标题栏与客户端、`SLINT_SCALE_FACTOR=1.5` 模拟 150% 设备页；对应日志均为 0 字节，无 panic。
- 150% 为缩放因子模拟，不是系统显示缩放；深色模式通过注册表 `AppsUseLightTheme=0` 切换，截图后已恢复为 1。

**未完成 / 待验收**：

- Debian 侧完整视觉清单（X11 / Wayland、Secret Service、系统字体缺失场景、深色 KDE）仍待执行；
- Windows 真实系统 150% DPI 未验证（本轮仍为 `SLINT_SCALE_FACTOR` 模拟）；
- 系统内逐项清单（连接 / 配对失败 / 回收站恢复 / 校验失败 / tooltip / Tab / Enter）尚未逐项截图；无头用例覆盖了布局与状态数据，不替代系统内人工验收；
- M7e Debian 双机功能验收仍待执行，M7f 不能标记为完成。

## 二十三、M8a / M8b 门禁记录（2026-12-06）

> 历史记录：当时的页签与单栏切换描述已在 2026-12-06 设备中心重构中调整（设备 / 本机 / 发现 / 回收站）；当前结构以第二十四节为准。

**范围**：Android 构建链与界面骨架（M8a）、窄屏单栏布局（M8b）。不新增协议消息 / 宿主命令；桌面行为不变。M8c 的 Kotlin 胶水（权限、前台服务、`MulticastLock`、媒体库、日志导出）与真机验收仍未开始。

**结构**：

- `crates/ui` 拆为 lib + bin：`src/lib.rs` 持有界面与宿主编排，`src/main.rs` 仅调用 `run_desktop()`；lib 产出 `cdylib` + `rlib`，Windows / Debian 仍构建同一个 `localsync-ui` 可执行文件。
- Android 入口 `android_main`：先取 `AndroidApp::internal_data_path()/localsync` 作为数据目录，再初始化 Slint Android 后端；FFI 边界用 `catch_unwind`，panic 不穿越。
- Slint 依赖按目标拆分：桌面 `backend-winit` + `renderer-software` + `unstable-winit-030`；Android `backend-android-activity-06`（自带 Skia），不把 winit / 桌面合成器打进 APK。
- `[package.metadata.android]`：`dev.localsync`、min SDK 30 / target 35、NativeActivity、`extract_native_libs`、权限（INTERNET / 网络与 Wi-Fi 状态 / 组播 / 全文件 / 通知 / 前台服务）。
- 窄屏单栏：`mobile` 由 Rust 按 `cfg(target_os = "android")` 设置；设备页隐藏右侧「已配对设备」栏，映射页在列表 / 详情之间切换（详情标题行有「‹ 映射」返回），创建映射对话框改为单列，模式按钮固定 `Theme.control-height`；窗口 `min-*` 在手机端归零。
- 紧凑判定扩展为 `mobile || 宽 < 720 || 高 < 520`，桌面 640 宽与手机端都走紧凑布局。

**测试与证据**：

```bash
cargo fmt --all -- --check                                       通过
cargo clippy --workspace --all-targets --offline -- -D warnings   通过
cargo test --workspace --offline                                  通过（329 passed / 0 failed / 3 ignored）
cargo build --workspace --all-targets --offline                   通过
cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline   通过
cargo apk build --lib -p localsync-ui --target aarch64-linux-android   通过
```

- APK 构建产物（不入库）：包名 `dev.localsync`，`android.app.lib_name=localsync_ui_app`；
- `.so` 构建产物（不入库）：4 个 `LOAD` 段 `Align 0x4000`（16 KB）；
- 新增 UI 用例：`clearing_mapping_selection_returns_to_list`、`mobile_layout_uses_single_pane`（360×760 进入紧凑、列表 / 详情切换）；
- 手机端无头截图由 `render_m8_screenshots` 用例生成（产物不入库）；生成命令 `cargo test -p localsync-ui --offline render_m8_screenshots -- --ignored`。

**Android 构建环境**（本机已验证）：

- `ANDROID_JAR` / `ANDROID_D8_JAR` 必须显式给出，否则 `android-build` 找不到平台（见第七节）；
- Skia 预编译包缓存在本机临时目录，用本地 HTTP 服务提供：`python -m http.server 8765 --directory <skia-cache>`，再设 `SKIA_BINARIES_URL`；直接 GitHub 可访问时也可省略；
- `cargo apk` 会覆盖 `.cargo/config.toml` 的 rustflags，16 KB 对齐必须用 `RUSTFLAGS` 传入；已用 `llvm-readelf` 核对；
- 本机当前未连接 Android 设备（`adb devices` 为空），APK 只完成构建与静态校验，**尚未安装启动**。

**未完成 / 待验收**：

- 真机安装、启动、日志与首屏布局（M8a / M8b 不能标记完成）；
- Kotlin 胶水与前台服务 / 通知 / `MulticastLock` / Wi-Fi 绑定 / 媒体库刷新 / 日志导出（M8c）；
- 设备侧 mDNS 发现、与桌面双向同步、国产 ROM 排障（M8d）。


## 二十四、设备中心界面重构（2026-12-06）

**范围**：把平铺的「设备 / 映射」页签改为设备中心导航；新增修改映射本机目录的能力。不新增协议消息、不改同步语义与状态机。

**导航**：

- 主界面「设备」只列已连接设备（名称、短 ID、地址、连接方向、目录映射数）；点击进入设备详情；
- 设备详情按设备展示目录映射：对方公开 / 本机公开、本机目录、双方代数与摘要、状态；点击目录对进入同步详情（预演差异、冲突、严格删除确认、执行与终局）；
- 「本机」页管理本机身份与公开目录（本端创建的映射）：选择本机目录公开给某个已配对设备，支持修改目录与停止公开；
- 「发现」页负责 mDNS 发现、短码配对与连接；连接成功后设备出现在主界面；
- 「回收站」保留；页签索引为 0 设备 / 1 本机 / 2 发现 / 3 回收站。

**修改本机目录**：

- 新增 `HostCommand::ChangeMappingRoot`、`Engine::change_mapping_root`、`Store::change_mapping_root`；
- 同事务撤销旧授权、为新目录创建 / 启用授权，更新 `mappings.local_root` / `grant_id`，清空该映射的 `hash_cache` / `sync_state` 并把本机代数与摘要归零（对端代数 / 摘要保留）；
- 待接受、授权已撤销、仍有未恢复回收站条目的映射拒绝修改；待接受仍走接受流程；
- CLI 增加 `mapping set-root <映射ID> --root <目录>`。

**测试与证据**：

```bash
cargo fmt --all -- --check                                      通过
cargo clippy --workspace --all-targets --offline -- -D warnings  通过
cargo test --workspace --offline                                 通过（354 passed / 0 failed / 3 ignored）
cargo build --workspace --all-targets --offline                  通过
ANDROID_JAR=... ANDROID_D8_JAR=... cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline  通过
```

- UI 用例 41 个（新增 `connected_device_list_opens_device_detail_and_scopes_mappings`、`published_page_lists_only_local_created_mappings`，更新预演 / 待接受 / 回收站 / 单栏用例到新页签）；
- store 用例覆盖修改目录：撤销旧授权、清空缓存与基线、拒绝待接受 / 已撤销 / 目录冲突；
- engine 夹具用例 `changing_local_root_switches_the_target_directory`：换目录后旧目录保留、新目录重新同步；
- 截图回归由 `render_m7_screenshots` / `render_m8_screenshots` 用例生成（产物不入库）；
- 未做真实双机 GUI 复验；M7e 的 Debian 双机与视觉清单仍待执行。

## 二十五、M7h 设备主页视觉重设计（2026-12-06）

**范围**：只改 `crates/ui` 的主页信息架构、视觉 token 与布局；不改协议、宿主命令、同步语义或数据库。

**实现**：

- 主页数据：`trusted` 模型改为持久设备行，带 `online` / `connected` / `state` / `summary` / `direction` / `hint`；`trusted_rows` 改为从 `UiState` 读取信任库、发现列表、映射与会话，已连接优先、在线其次。
- 主页布局：大标题 + 状态徽章 + 动态摘要；首次使用引导卡；设备卡片统一为 88–100px（短窗口 88px），已连接行置顶并以选中卡片强调；桌面 248px 概览侧栏，移动端单栏 + 底部导航。
- 设备详情：`peer-online` 表示已连接或已发现，`peer-connected` 单独表示会话已建立；离线 / 已发现设备在 Notice 上提供“连接 / 尝试连接”，使用 `peer-prefix` 与原始 `peer-last-addr`，不经过格式化文案。
- 视觉：新增 `font-display` / `font-display-sm` / `radius-xl`；`AppButton` 的 ghost + danger 改为透明底 + 红色前景，实心红只用于最终危险确认；按钮 / 页签 / 卡片补 `mouse-cursor: pointer`；根布局 `width: root.width; height: root.height`，修复移动端底部导航被内容收缩挤到中间的问题。
- 清理：删除旧主页专用 `ConnectedRow` / `devices` 模型、`other-device-count` 与对应测试 setter。

**测试与门禁（2026-12-06）**：

```bash
cargo fmt --all -- --check                                      通过
cargo clippy --workspace --all-targets --offline -- -D warnings  通过
cargo test --workspace --offline                                 通过（358 passed / 0 failed / 3 ignored）
cargo build --workspace --all-targets --offline                  通过
ANDROID_JAR=... ANDROID_D8_JAR=... cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline  通过
```

- UI 45 passed / 2 ignored；新增 `home_keeps_offline_trusted_devices_without_a_session`、`home_device_rows_track_connection_online_and_pending`；`connected_device_list_opens_device_detail_and_scopes_mappings` 改为断言持久设备行与详情 `peer-connected`。
- 截图：`render_m7_screenshots` / `render_m8_screenshots` 重新生成；新增 `m7d-devices-min-640x420.png` 与 `m8-mobile-empty-360x760.png`。

**已知限制**：

- 主页设备列表还没有虚拟化 / 滚动；设备数量多或 640×420 最小窗口时，第二张以后的卡片可能超出窗口，需要后续替换为可滚动的虚拟化列表；
- 未做 Windows / Debian 系统内人工视觉验收；M7e Debian 双机验收与 M7f 完整视觉清单仍待执行，因此 M7f / M7 不能标记完成。

## 二十六、M7i 本机页 UI 对齐（2026-12-06）

**范围**：只改 `crates/ui/ui/main.slint` 的本机页与一个 `SelfDetails` 明细组件；不改协议、宿主命令、同步语义与数据库。

**实现**：

- 页头：`本机` 标题 + 退出入口；不再使用大段说明，减少纵向占用。
- 身份卡：统一使用 `SelfDetails` 三行明细，固定 76px 标签列；“设备 ID / 监听地址 / 私钥保护”在桌面与移动端共用同一列起点，修复双列布局造成的标签和数值偏移；卡片高度随内容自适应，使“设备 ID”上边距与“私钥保护”下边距一致。短窗口不渲染身份卡，避免把共享目录挤出窗口。
- 共享目录：标题、数量、说明与主操作归入同一区块；无已配对设备时主按钮变为“去配对”，避免全宽 Notice 的动作按钮漂到最右侧；卡片改为文件夹图标 + 名称 / 路径 + 状态徽章，底部元数据左对齐、操作按钮右对齐；空态压缩 padding。
- 顺序：共享列表移到 Notice / EmptyState 之前，减少隐藏条件元素对列表位置的干扰。

**测试与门禁（2026-12-06）**：

```bash
cargo fmt --all -- --check                                      通过
cargo clippy --workspace --all-targets --offline -- -D warnings  通过
cargo test --workspace --offline                                 通过（358 passed / 0 failed / 3 ignored）
cargo build --workspace --all-targets --offline                  通过
ANDROID_JAR=... ANDROID_D8_JAR=... cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline  通过
```

- UI 45 passed / 2 ignored；截图新增 `m7d-self-min-640x420.png`、`m7d-self-empty-900x600.png`、`m7d-self-no-peer-900x600.png`、`m8-mobile-self-no-peer-360x760.png`，并重新生成 `m7d-self-900x600.png` / `m8-mobile-self-360x760.png`。

**已知限制**：

- 共享目录列表仍是非滚动的纵向布局，目录较多时页面会溢出；
- 640×420 下共享卡片底边可能被裁切，操作按钮仍可见；
- 未做 Windows / Debian 系统内人工视觉验收，M7f / M7 仍保持进行中。

## 二十七、M7j 最大化后切换页签的窗口尺寸稳定（2026-12-06）

**现象**：窗口最大化 / 全屏后切换页签，窗口宽度回跳到接近最小尺寸。

**原因**：`MainWindow` 只有 `min-width/min-height`，没有显式 `max-width/max-height`。winit 后端会从当前页布局推导窗口约束；布局约束把窗口钳在最小尺寸，页签切换重新应用约束时触发 winit 调整窗口大小。

**修复**：

- `crates/ui/ui/main.slint` 的 `MainWindow` 显式增加 `max-width: 10000px; max-height: 10000px;`，避免窗口上限随当前页内容变化；
- 窗口仍按 `preferred-width/height` 打开，最小尺寸保持 640×420，缩放与最大化不受影响。

**测试与证据（2026-12-06）**：

- 新增 UI 用例 `switching_tabs_keeps_window_size`：1600×1000 下依次切换 1 / 2 / 3 / 0 页签，断言窗口尺寸不变；
- Windows 实际窗口（DPI 96）：初始 976×679（client 960×640）；`SetWindowPos` 1200×800 生效；最大化 1928×1040（client 1920×1009）；点击“本机”后 rect 不变；
- UI 46 passed / 2 ignored；workspace 359 passed / 0 failed / 3 ignored；fmt / clippy `-D warnings` / build / Android NDK arm64 check 全绿。

**已知限制**：Debian 与 Windows 真实 150% DPI 仍需系统内复验；`max-*` 取 10000px，覆盖常见 4K / 8K 逻辑尺寸。

## 二十八、M7k 全屏 / 宽屏 UI 布局（2026-12-06）

**范围**：只改 `crates/ui` 的宽屏布局与发现页卡片对齐；不改协议、宿主命令与同步语义。

**实现**：

- `Theme` 新增 `content-max-width: 1200px`；
- 页头内层、连接条内层使用 `min(parent.width, content-max-width)` 并水平居中；
- 页签内容用居中容器承载，内容列最大 1200px，背景仍由窗口铺满；
- 发现页设备卡片的操作行增加 `cross-axis-alignment: center`，修复全屏下“连接 / 配对”按钮被拉成卡片高度；同时移除与状态徽章重复的“已连接”操作徽标；
- 新增 `render_wide_screenshots` 用例，覆盖 1920×1080 的设备 / 本机 / 发现 / 回收站。

**测试与门禁（2026-12-06）**：

```bash
cargo fmt --all -- --check                                      通过
cargo clippy --workspace --all-targets --offline -- -D warnings  通过
cargo test --workspace --offline                                 通过（359 passed / 0 failed / 4 ignored）
cargo build --workspace --all-targets --offline                  通过
ANDROID_JAR=... ANDROID_D8_JAR=... cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline  通过
```

- UI 46 passed / 3 ignored；截图输出 `target/m7k-screenshots/m7k-fullscreen-*.png`（产物不入库）。

**已知限制**：

- 宽屏截图为无头软件渲染，不代表 Windows / Debian 真实系统外观；
- 真实 150% / 200% 缩放、多显示器与超宽屏仍未系统内验收；
- M7f / M7 仍保持进行中。

## 二十九、M7l 发现改为设备页子窗口（2026-12-06）

**范围**：只改 `crates/ui` 的导航与发现入口；协议、宿主命令、同步语义不变。

**实现**：

- 顶部页签与移动端底部导航移除“发现”，保留设备 / 本机 / 回收站；
- 新增 `discovery-open` 状态与居中子窗口：最大 720×640，按 peer 数量收缩；标题行包含“开始配对 / 关闭”，Esc 关闭；
- 设备页“添加设备”、本机页“去配对”改为打开子窗口；配对浮层、Toast、对话框仍在其上层；
- `Connected`、`Ready`、`Shutdown` 自动收起子窗口；断开连接不强制收起；
- 子窗口内继续使用现有 peer 列表、连接 / 配对按钮与空态。

**测试与门禁（2026-12-06）**：

```bash
cargo fmt --all -- --check                                      通过
cargo clippy --workspace --all-targets --offline -- -D warnings  通过
cargo test --workspace --offline                                 通过（360 passed / 0 failed / 4 ignored）
cargo build --workspace --all-targets --offline                  通过
ANDROID_JAR=... ANDROID_D8_JAR=... cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline  通过
```

- UI 47 passed / 3 ignored；新增 `discovery_modal_closes_on_connect_and_ready`；
- 截图更新：`m7c-discovered-900x600.png`、`m7c-discovered-min-640x420.png`、`m8-mobile-discover-360x760.png`、`m7k-fullscreen-discover-1920x1080.png`。

**已知限制**：

- 子窗口不是独立原生窗口，仍为应用内浮层；
- Android 系统返回键尚未接入关闭该子窗口；
- 真实 Windows / Debian / Android 真机视觉验收仍待执行，M7f / M7 保持进行中。

## 三十、M7m 侧边导航与界面交互整理（2026-12-07）

**范围**：只改 `crates/ui` 的导航结构、页面排版与交互；协议、宿主命令 / 事件、同步语义与数据库不变。

**导航**：

- 顶部页签与连接条移除，桌面改用左侧 `Sidebar`：品牌、三个导航项（图标 + 文字 + 计数徽标）、当前会话卡片、本机短 ID 与退出；窄窗口（宽度 < 860）收成 64px 图标栏，文字改由 Tooltip 提供；移动端保持底部导航并补上图标；
- 导航项始终可点：同步 / 预演进行中由 `on_switch_tab` 提示「请先完成当前同步或退出检查」，不再静默禁用；
- 导航项支持上下方向键（设备 → 本机 → 回收站 首尾相接）与 Enter / 空格激活；
- 再次点击「设备」回到设备列表（`nav_pops_to_root` + `leave_device_detail`），与详情页返回按钮共用同一份实现，需要时向宿主发 `SyncCancel` 释放预演租约；
- 会话信息从顶部连接条移到侧边导航的会话卡片（已连接 / 正在连接 / 未连接 + 地址 + 方向徽标 + 断开）；移动端仍用顶栏下的连接条。

**界面**：

- 新增 `PageHeader`（大标题 + 徽标位 + 副标题 + 右侧操作）与 `SideNavItem` / `BrandMark` 组件，三页共用同一套页头排版；本机页的退出入口移到侧边导航；
- 设备页去掉右侧概览侧栏，改为页头下的三块统计（已配对 / 共享目录 / 待接受，移动端与短窗口收起）；设备列表与本机共享目录列表改为虚拟化 `ListView`，解决「设备 / 目录多时页面溢出」的已知限制；
- 设备详情左栏收窄到 264px，把宽度让给预演面板；预演行高 42px，两行文字不再被裁切；
- 布局断点集中到 `apply_layout_flags`（`NARROW_WIDTH` / `COMPACT_*` / `SHORT_HEIGHT`），运行期轮询与测试夹具共用；
- 布局度量改为绑定（`content-height` / `preview-pane-height`）：Slint 的 change tracker 只在值变化后触发，初始值恰好等于最终尺寸时会漏报；
- 修掉 std-widgets `HorizontalBox` / `VerticalBox` 默认 8px 内边距造成的错位（页签视口、列表行、详情两栏、对话框固定行），并给 `AppButton` 加 `max-height`：布局里唯一可伸展的单元会把多余高度全给按钮。

**测试与门禁（2026-12-07）**：

```bash
cargo fmt --all -- --check                                      通过
cargo clippy --workspace --all-targets --offline -- -D warnings  通过
cargo test --workspace --offline                                 通过（363 passed / 0 failed / 4 ignored）
cargo build --workspace --all-targets --offline                  通过
ANDROID_JAR=... ANDROID_D8_JAR=... cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline  通过
```

- UI 50 passed / 3 ignored；新增 `sidebar_navigation_switches_pages_by_pointer_and_keys`、`sidebar_width_follows_layout_breakpoints`、`device_nav_pops_detail_back_to_list`；`preview_actions_respond_to_pointer` / `accept_path_input_focuses_on_click` 的扫描区域随新布局更新；
- 截图：`render_m7_screenshots` / `render_m8_screenshots` / `render_wide_screenshots` 全部重新生成（产物不入库）。

**已知限制**：

- 窄窗口图标栏下的导航项只保留图标，文字依赖悬停 Tooltip，触屏设备上不可见（触屏走移动端底部导航）；
- 侧边导航没有分组与折叠动画；窗口宽度在 860px 附近切换时导航形态会跳变；
- 未做 Windows / Debian / Android 真机视觉验收，M7f / M7 保持进行中。
