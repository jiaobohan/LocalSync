# 开发与门禁

本文件承载构建方式、门禁命令、依赖理由与提交约定。语义、路标、仓库结构分别以 `doc/Design.md`、`doc/Roadmap.md`、`AGENTS.md` 为准。

## 一、当前骨架

```text
Cargo.toml              workspace（edition 2024，resolver 3）
crates/
├── proto/              协议契约：消息、编解码、路径编码、版本与能力协商（M0）
├── identity/           设备身份：Ed25519、自签证书、SPKI 提取、设备 ID、私钥重建（M1/M2）
├── transport/          QUIC 双栈端点、双向 TLS + SPKI 固定、对称握手、连接仲裁、重连退避、
│                       TLS exporter 导出、控制流收件箱（可取消的 recv）、每文件数据流与帧
│                       （M1/M2/M5/M7q）
├── discovery/          mDNS 注册 / 浏览 / TXT 解析（M1）
├── pairing/            短码派生（HKDF）、失败限速与冷却（M2）
├── platform/           数据目录、私钥安全存储（DPAPI / Secret Service / 0600 回退）、
│                       路径编解码、根路径归一化、mtime 容差、文件监听
│                       （inotify / ReadDirectoryChangesW）、原子替换 / mtime / 剩余空间、
│                       原生标题栏深浅色（DWM）（M2–M5、M7）
├── store/              SQLite schema、迁移、信任库、目录 / 关系 / 授权、清单暂存、
│                       哈希缓存与基线、同步记录（M2–M5、M7p）
├── fs/                 全量扫描、BLAKE3 哈希缓存、规范清单摘要、折叠碰撞、
│                       拉取临时文件 / 原子落盘 / 落盘前校验（M4/M5）
├── diff/               四类差异分类、动作矩阵、计划合并与稳定排序（M4）
├── engine/             映射对账、清单交换与扫描编排、本地快照、差异计划、
│                       文件拉取执行器与只读文件源（M3–M5）、
│                       预演 / 执行拆分、命令 / 事件宿主与常驻发现泵（M7）
├── cli/                双 CLI 联调工具：discover / serve / connect / pull / pair / mapping（M1–M5）
└── ui/                 Slint 设备中心界面：设备列表 / 设备详情 / 目录同步详情 /
                        本机公开目录 / 发现与配对 / 回收站；lib 同时产出桌面 bin 与
                        Android cdylib，视觉 token 在 `ui/theme.slint`；桌面走侧边
                        导航（窄窗口收成图标栏），移动端走底部导航 + 单栏
                        （M7b–M8b）

tools/t1-spike/          T1 真机验证据（一次性，独立 workspace，不参与主门禁）
```

`ui` 只通过 `HostHandle` 的命令 / 事件通道与引擎交互，不直接触达领域层。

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
cargo test -p localsync-fs --offline                         # 扫描 / 缓存 / 碰撞 / 落盘原语 / 跨卷拒绝
cargo test -p localsync-engine --test m4_model --offline     # 模型对照 + 幂等 / 收敛
cargo test -p localsync-engine --test m4_scanning --offline  # 代数 / 监听 / 真实清单
```

M5 的针对性回归：

```bash
cargo test -p localsync-transport --test file_stream --offline    # 数据流 / 帧 / 背压 / 缓冲复用
cargo test -p localsync-platform --offline                        # 原子替换 / mtime / 剩余空间 / 卷标识
cargo test -p localsync-engine --test m5_transfer --offline       # 端到端拉取 / 续传 / 断线
cargo test -p localsync-engine --test m5_pipeline --offline       # 预取窗口 / 栅栏 / 失败后会话可复用
cargo test -p localsync-engine --test m5_transfer --offline -- --ignored --nocapture
                                                                   # 1 GiB 中断两次验收
```

吞吐基准（不进四条门禁，手动执行）：

```bash
cargo test --release -p localsync-engine --test perf_transfer --offline -- --ignored --nocapture --test-threads=1
cargo test --release -p localsync-engine --test perf_transfer --offline perf_many_small_files -- --ignored --nocapture
                                                                   # 只跑小文件场景
```

- 两个用例：`perf_single_large_file`（192 MiB 单文件）、`perf_many_small_files`（2000 × 32 KiB）；
- 必须用 `--release`：debug 下 BLAKE3 与拷贝慢一个数量级；
- 只能同机前后对比（旧版 `git stash` + 另存构建产物，与新版交替跑 3–5 轮取中位），本机观测噪声可达 ±10%，不要拿单次结果下结论；
- 断言只检查内容与计数，不设速度下限（机械盘 / 慢机器会误报）；
- 数据面调参在 `crates/transport/src/lib.rs` 的 `Tuning`，改参数前先跑这对用例；

M8 的 Android 构建（M8a）：

```bash
export ANDROID_JAR="$ANDROID_HOME/platforms/android-35/android.jar"
export ANDROID_D8_JAR="$ANDROID_HOME/build-tools/35.0.0/lib/d8.jar"
# Skia 预编译包本地缓存（准备方式见第二节）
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
cargo test -p localsync-engine --offline discovery_pump     # 发现泵：持续抽干 / 去重 / 接口变化 / 关闭
cargo test -p localsync-discovery --offline stop_goodbye -- --ignored  # 手工验收 goodbye 时效（需多播回环）
cargo test -p localsync-discovery --test abrupt_offline --offline -- --ignored --nocapture  # 手工验收突发离线时效（~30 秒）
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
| `tokio` | 1.54.1 | `transport`、`engine`、`cli` | 异步运行时；`transport` 的控制流收件箱与 `engine` 的宿主用 `macros`，`engine` 另用 `rt-multi-thread`，`cli` 另用 `signal` |
| `mdns-sd` | 0.22.1 | `discovery` | 纯 Rust mDNS，无外部服务依赖；自带接口增删监测；0.22.1 公开 `set_host_ttl` / `set_other_ttl`，本机 SRV/A 用 30 秒 TTL 加快突发离线感知；浏览缓冲 1000 条；`shutdown` 清理阶段自动补发 goodbye |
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

`proto_version = 2` 为当前冻结契约（v1 在 v2 变更 `MappingInfo`，见 `doc/Protocol.md`）：

- 枚举变体只追加到末尾，结构体字段只追加到末尾；
- 语义变更 → 提升 `proto_version` 并单独立项，不就地改；
- 修改 `crates/proto` 必须同步 `doc/Protocol.md` 与 `crates/proto/tests/m0_stub_handshake_manifest.rs`；
- `proto` 里禁止出现业务判定（差异分类、会话终局）与平台 `cfg`。

## 六、提交清单

1. 只改当前里程碑相关文件，不提前实现后续里程碑；
2. 先写失败测试再实现，测试用临时目录、不依赖网络与真实用户目录；
3. `unwrap` / `expect` 只允许出现在测试与夹具，生产路径用类型化错误；
4. 四条门禁全绿；
5. 更新 `doc/Roadmap.md` 的状态与**证据**（没有证据不得标记完成，证据定义见 `AGENTS.md` 第 8 节）；
6. 用户可见行为变化同步 `doc/Design.md`；
7. 不提交 `target/`、数据库、密钥、Android 本地产物（`.gitignore` 已覆盖）。

## 七、已知环境限制

| 限制 | 影响 | 处置 |
| --- | --- | --- |
| 代理误配：用户全局 git 配置的 `http.proxy=127.0.0.1:7897` 指向未运行的本地代理，cargo 也会读它 | 访问 crates.io 报 `Failed to connect ... over proxy 127.0.0.1` | 仓库根 `.cargo/config.toml` 已显式 `[http] proxy = ""`；需要代理的机器删该文件或改回代理地址 |
| 本机只有 Windows 与 Android target；`x86_64-unknown-linux-gnu` std 已装，但缺少 Linux C 工具链 | `ring` / SQLite 的交叉构建需要 `x86_64-linux-gnu-gcc`，本机无法完成 Debian 全量 check | `platform` 的 Secret Service 适配已用独立临时 crate 对 `secret-service` API 做过编译验证；M7b / M7e 必须在 Debian 原生环境构建并做钥匙环实测 |
| 仅 IPv4 | `discovery` 过滤 IPv6（端点绑定 IPv4 通配地址，link-local 无 scope id 不可拨号） | v1 只承诺 IPv4 局域网；IPv6-only 网络列入二期评估 |
| Android 最低 API 30 | `if_addrs` 需要 `getifaddrs`（API 30+），全文件权限同样自 API 30 起 | 低于 Android 11 的设备不支持，属产品范围决定 |

## 八、最近门禁结果

只保留最近一次全量门禁；历史结果在提交说明里，出现回归时重跑并覆盖下表。

| 日期 | 范围 | fmt | clippy `-D warnings` | test | build `--all-targets` |
| --- | --- | --- | --- | --- | --- |
| 2026-12-11 | workspace | 通过 | 通过 | 512 passed / 0 failed / 10 ignored | 通过 |

- UI 包单独计数：103 passed / 4 ignored；4 个 ignored 是 `#[ignore]` 的截图生成器，只在需要人工看图时手动执行；
- ignored 另含 1 个 1 GiB 传输手工验收、1 个 mDNS goodbye 时效验收、2 个 mDNS 突发离线验收（后者含 1 个子进程 helper，需多播回环）与 2 个吞吐基准（`perf_transfer`，命令见第三节）；
- Android NDK arm64 check 不在四条门禁内（需要显式 `ANDROID_JAR` / `ANDROID_D8_JAR`），改动 `ui` / `platform` / `fs` 时单独执行，命令见第三节；
- **证据是命令 + 用例名，不是产物**：截图写 `target/`（已被 `.gitignore` 覆盖），不入库、不进文档、不作为验收依据；真机与系统内验收以执行记录（哪台机器、哪些项、结论）为准。

### 布局与视觉回归

界面布局靠进程内断言回归，不做截图比对：

| 断言 | 覆盖 |
| --- | --- |
| `sidebar_width_follows_layout_breakpoints` | 侧边导航在 900 / 640 / 移动端的形态与宽度 |
| `switching_tabs_keeps_window_size` | 最大化后切页签窗口尺寸不跳变 |
| `device_nav_pops_detail_back_to_list` | 再次点击「设备」回退到列表 |
| `notice_overlay_does_not_shift_page_content` | 提示是悬浮层：出现 / 关闭都不改变页面内容位置（改前会把页头与列表整体推下去） |
| `long_status_keeps_sidebar_footer_visible` | 长错误只占侧栏状态摘要一行，不把本机信息与退出入口挤出侧栏 |
| `notice_icon_and_text_share_a_vertical_center` | 通知条图标与文字共用一条中线（图标曾贴顶差 3.5px；同规则覆盖 Toast 与预演提示行） |
| `summary_error_notice_fills_the_preview_pane` | 预演失败摘要铺满右栏，不因缺少统计卡片被挤成窄列 |
| `preview_header_leaves_room_for_five_rows` | 900×600 下预演列表可见行数 ≥ 5 |
| `local_page_scrolls_all_shares_as_one_page` | 本机页多个共享目录计入整页内容高度，滚动条属于整页 |
| `device_page_scrolls_all_devices_as_one_page` | 设备列表页多个设备计入整页内容高度，滚动条属于整页 |
| `device_avatar_initial_is_centered_in_its_block` | 设备列表首字母头像的字符在方块内水平 / 垂直居中 |
| `mobile_column_fills_window_width` / `mobile_top_bar_centers_content` / `discover_action_button_stays_inside_card_on_phone` | 移动端单栏铺宽、顶栏居中、配对行按钮不越界 |
| `preview_actions_respond_to_pointer` / `accept_path_input_focuses_on_click` | 进程内指针点击与焦点 |
| `pair_request_dialog_renders_without_pairing_overlay` | 入站请求只进「添加设备」分组，不弹配对浮层 |
| `pair_request_hint_stays_compact_and_steps_aside_for_dialog` / `pair_request_dialog_fits_minimum_windows` | 入站请求提示条单行紧凑、打开子窗口后让位；子窗口正文整块滚动，640×420 / 320×640 下面板不越界、溢出内容交给滚动条 |
| `discovery_dialog_grows_and_shares_one_scrollbar` | 「添加设备」子窗口放大到 800 宽并取可用高度上限；附近设备超出可视区时由正文共享滚动条承载 |
| `peer_rows_hide_paired_devices` / `paired_device_connects_from_detail_after_leaving_discovery` | 已配对设备不出现在「添加设备」；设备详情地址行的连接按钮发出连接请求 |

提示语约定：页面副标题、空态正文、说明性 Notice、对话框副标题等静态提示语已移除；只保留错误 / 状态反馈、配对请求入口与删除 / 退出安全确认。`error_status_keeps_detail_without_verbose_suffix` 锁定错误状态只展示原因。

需要人眼看渲染时手动跑 `render_m7_screenshots` / `render_m8_screenshots` / `render_wide_screenshots` / `render_remote_ignore_screenshots`（`--ignored`），产物写 `target/`、不入库。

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

## 十、双机功能验收清单（Windows 11 + Debian）

目标：在真实局域网里用双 CLI 完成严格 / 宽松同步、冲突、回收站与一致性校验。**只用临时测试目录**；严格模式会删除目标端独有文件（先入回收站），不要把真实数据目录当目标。

> 本清单从 M6 起沿用，双 CLI 手工矩阵不再单独执行；M7 起按 GUI 跑同一批用例，必须使用真实目录覆盖严格删除、覆盖、冲突、回收站与反向同步。

### 1. 拓扑与目录

| 主机 | 角色 | 数据目录 | 测试根目录 |
| --- | --- | --- | --- |
| Windows 11 | 创建映射 / 目标 / 反向源 | `<Windows 数据目录>` | `<Windows 测试根>` |
| Debian | 接受映射 / 源 | `<Debian 数据目录>` | `<Debian 测试根>` |

以上目录均为占位符，使用时替换为自选临时目录。

- 两台机器同一网段，Windows 网络配置文件为“专用”；
- 关闭 VPN / 确保路由器未开 AP 隔离；
- 两端使用同一提交（两端 `git log -1` 确认一致）；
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

## 十一、视觉验收清单（待执行）

在 Windows 11 + Debian 各跑一轮，不改变同步语义。M7b / M7f 已在本机覆盖部分项（主题单一来源、中文、最小窗口、深色客户端、键盘焦点、Esc 关闭），**系统内逐项验收尚未执行**，下列复选框保持未勾选。

### 1. 主题与排版

- [ ] 主题（Slint Fluent / Material / Cosmic 或自定义 token）在两端一致，颜色 / 圆角 / 间距 / 字号层级只有一个来源；
- [ ] 中文标题、正文、按钮无缺字、无截断；长路径在列表中省略，悬停可看完整路径；
- [ ] 字节数、条目数、百分比等数字对齐，进度更新时不抖动。

### 2. 状态覆盖

- [ ] 无设备、发现中、已发现、连接中、已连接、断开、未配对、配对短码、配对失败；
- [ ] 无映射、对方共享目录未选本机目录、授权撤销；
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
