# 开发与门禁

本文件承载工具链、构建方式、门禁命令、依赖理由、环境限制与真机验收项。语义、路标、仓库结构分别以 `doc/Design.md`、`doc/Roadmap.md`、`AGENTS.md` 为准；测试夹具与注入点的语义见 `doc/Testing.md`。

## 一、工具链与构建

| 项 | 现状 |
| --- | --- |
| rustc / cargo | 1.99.1 |
| edition | 2024（`rust-version = 1.92`，Slint 1.18 的 MSRV） |
| 已装 target | `x86_64-pc-windows-msvc`、`aarch64-linux-android`、`armv7-linux-androideabi`、`x86_64-linux-android`、`x86_64-unknown-linux-gnu`（std；无 Linux C 工具链） |
| Android SDK | `ANDROID_HOME` 指向 SDK 安装目录 |
| Android 包 | `cmdline-tools;19.0`、`platform-tools;37.0.3`、`platforms;android-35`、`build-tools;35.0.0`、`ndk;27.3.13750724`（r27d） |
| `ANDROID_NDK_HOME` | `%ANDROID_HOME%\ndk\27.3.13750724` |
| cargo-ndk / cargo-apk | 4.1.2 / 0.10.0 |
| JDK | 17（Android 构建链的 `javac` / `d8` / `apksigner`） |

### 构建与打包脚本

`scripts/` 提供统一入口：Linux / Git Bash 走 `*.sh`，Windows 原生走 `*.bat` + `*.ps1`（PowerShell 5.1，系统自带，不依赖 bash）；底层调用 Cargo 与 Android 组装脚本：

```bash
# Linux / Git Bash
scripts/check.sh
scripts/build.sh --offline
scripts/build.sh --target android --release
scripts/package.sh --offline
scripts/package.sh --target android --offline

# Windows cmd / PowerShell
scripts\check.bat
scripts\build.bat --offline
scripts\build.bat --target android --release
scripts\package.bat --offline
scripts\package.bat --target android --offline
```

- 桌面包只打当前主机：Windows 为便携 zip（不提供 MSI 安装器），Linux 为 tar.gz 并同时生成 deb（安装到 `/usr/bin`，附带 `.desktop`、`icon.svg`）；各产物必须携带的合规文件与 `README.md` / `README.en.md` / `doc/` 文档目录约定见 `doc/Compliance.md`「分发产物与义务」；
- Windows 防火墙脚本随包分发，维护与用法见 `doc/UserGuide.md`「安装、升级与卸载」；
- Linux deb 由 `dpkg-deb --root-owner-group --build` 组装，需要 `dpkg-deb`；文件名 `localsync_<版本>_<amd64|arm64>.deb`，`LOCALSYNC_MAINTAINER` 可覆盖 `Maintainer` 字段，debug 包的 Debian 版本号带 `~debug`；
- 产物统一写 `dist/`（不入库），桌面包暂存目录在 `target/package/`；`--debug` 产物文件名带 `-debug`，`--no-build` 跳过重新构建，`DIST_DIR` 可覆盖输出目录；
- Android 构建需要「Android 构建」一节列出的 SDK / NDK / JDK 环境，产物命名为 `localsync-<版本>-android-arm64-v8a.apk`；Windows 原生组装由 `tools/android/build-apk.ps1` 完成，与 `tools/android/build-apk.sh` 同流程；
- Windows 的 `*.bat` 只调用系统自带的 `powershell.exe` 执行同目录 `*.ps1`，不查找或依赖 bash；
- 应用图标以 `crates/ui/assets/icon.svg` 为设计源：桌面窗口图标由 `crates/ui/ui/main.slint` 的 `MainWindow.icon` 直接引用；Windows exe 文件图标由 `assets/app.rc` + `icon.ico` 经 `build.rs` 的 `embed-resource` 嵌入（仅 Windows 主机且目标为 Windows 时执行，交叉构建 Android 等非 Windows 目标不参与链接）；Android 启动器图标在 `crates/ui/android/res`（自适应背景 / 前景 / 单色三层），构建脚本先 `aapt2 compile --dir`，再把编译包作为位置参数传给 `aapt2 link`（`-R` 是 overlay 语义，不能用于普通资源包）；
- 界面文案多语言：英文是源文与默认回退，简体中文在 `crates/ui/i18n/zh-CN/LC_MESSAGES/localsync-ui.po`；Slint 静态文案用 `@tr(...)`，Rust 文案用 `t!(...)`，`build.rs` 同时生成 Slint 打包翻译与 Rust 静态表。新增文案必须走这两者，并更新 zh-CN 翻译；缺失文案由 `crates/ui/src/i18n.rs` 的目录覆盖测试拦截。只覆盖应用界面，CLI、会话日志与文档不本地化；
- Windows 桌面入口 `localsync-ui.exe` 在 release 下用 GUI 子系统链接（`crates/ui/src/main.rs` 的 `windows_subsystem` 属性）：双击只打开应用窗口，不附带控制台终端；启动失败（数据目录 / 宿主初始化失败等窗口未创建的错误）用原生对话框提示原因后以失败码退出。debug 构建保留控制台子系统，便于从终端查看日志与 panic；`localsync.exe` 是命令行工具，始终是控制台子系统。

### 许可合规检查

命令如下（不进四条门禁，依赖变动或发布打包前执行；检查输出中的计数与日志不写入文档）：

```bash
python scripts/check-licenses.py --offline          # 工作区许可字段与依赖表达式兼容性
python scripts/check-licenses.py --offline --list   # 追加列出全部第三方包与许可表达式
```

许可口径、检查器规则与三端合规文件清单见 `doc/Compliance.md`。

### Android 交叉构建

```bash
cargo ndk -t arm64-v8a -t armeabi-v7a --platform 30 build -p localsync-cli
```

- **最低 API 30**：平台约束见 `doc/Design.md`「平台要点」；`mdns-sd` 依赖的 `if_addrs` 需要 bionic 的 `getifaddrs`（API 30 起提供）；
- 需要 `ANDROID_HOME` 与 `ANDROID_NDK_HOME`；`--platform` 不能写成 `-p`（`-p` 是 `--package`，cargo-ndk 会 panic）；
- 只保证 host 目标，Linux 二进制在目标机原生构建最省事。

## 二、仓库结构

分层、依赖方向与 crate 职责见 `AGENTS.md`「分层与模块边界」；本文件不重复维护。

## 三、门禁命令

改动代码时先跑与改动范围相关的定向检查；合并 / 里程碑前四条全绿，纯文档改动不跑 Rust 门禁：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline
cargo build --workspace --all-targets --offline
```

以上四条也可用 `scripts/check.sh` 顺序执行（Windows 为 `scripts\check.bat` / `check.ps1`；默认带 `--offline`，`--online` 去掉离线参数；可只传要跑的阶段）。

平台专属代码（`platform` 的 DPAPI / `ReadDirectoryChangesW` / inotify）在其它主机上默认被 `cfg` 剪掉，修改后额外跑交叉检查，避免只在一边编译通过：

```bash
cargo check -p localsync-platform --target x86_64-pc-windows-msvc
cargo ndk -t arm64-v8a --platform 30 check -p localsync-platform -p localsync-fs
```

`--offline` 只避免解析时回源，依赖已在缓存时更快；去掉同样可行（代理问题见「环境限制」）。

### 定向回归

常规回归直接用 `cargo test -p <crate> --offline`，只跑单个目标时加 `--test <name>`（例如 `cargo test -p localsync-engine --test t2_crash --offline`）。测试目标见各 crate 的 `src` 与 `tests/`，不在文档中逐条维护。以下只列需要特殊参数或人工执行的用例：

| 用例 | 命令 |
| --- | --- |
| 1 GiB 中断两次 | `cargo test -p localsync-engine --test m5_transfer --offline -- --ignored --nocapture` |
| goodbye 时效 | `cargo test -p localsync-discovery --offline stop_goodbye -- --ignored` |
| 突发离线（约 30 s） | `cargo test -p localsync-discovery --test abrupt_offline --offline -- --ignored --nocapture` |

`ignored` 用例只在上表维护，新增 / 删除时更新表，不记录数量。吞吐基准见「吞吐基准（不进四条门禁）」，Android NDK 检查见「Android 构建」。

### GitHub Actions 工作流

- `.github/workflows/ci.yml`：`push` 到 `main`、`pull_request` 与手动触发；在 `ubuntu-latest` / `windows-latest` 上执行许可检查与四条门禁，并在 `ubuntu-latest` 上组装 Android debug APK 作为产物。
- `.github/workflows/release.yml`：推送 `v*` 标签或手动触发；先执行同样的桌面门禁，再打包 Windows zip、Linux tar.gz + deb 与 Android release APK，标签触发时创建 GitHub Release，发布说明取自 `CHANGELOG.md` 对应版本段（缺失时失败）。
- Android release 签名由仓库 Secrets 提供：`ANDROID_KEYSTORE_BASE64`（签名库文件的 Base64 内容）与 `ANDROID_KEYSTORE_PASS`；签名别名固定为 `localsync`，密钥密码与 KeyStore 密码相同；签名库与密码不入库，工作流只在 `RUNNER_TEMP` 解码临时文件。

### 吞吐基准（不进四条门禁）

```bash
cargo test --release -p localsync-engine --test perf_transfer --offline -- --ignored --nocapture --test-threads=1
cargo test --release -p localsync-engine --test perf_transfer --offline perf_many_small_files -- --ignored --nocapture
```

两个用例：`perf_single_large_file`（192 MiB 单文件）、`perf_many_small_files`（2000 × 32 KiB）。必须用 `--release`；只能同机前后对比（旧版 `git stash` + 另存构建产物，与新版交替跑 3–5 轮取中位），本机噪声可达 ±10%，不要用单次结果下结论；断言只检查内容与计数，不设速度下限。数据面调参在 `crates/transport/src/lib.rs` 的 `Tuning`，改参数前先跑这对用例。

### Android 构建

APK 由 `tools/android/build-apk.sh`（Unix / Git Bash）或 `tools/android/build-apk.ps1`（Windows 原生 PowerShell，不依赖 bash）组装：`cargo ndk` 出 cdylib，`javac` + `d8` 出 `classes.dex`，`aapt2` 编译 `crates/ui/android/res` 并把合规文件作为 `assets/` 打入 APK，`zipalign` 做 16 KB 页面段对齐，`apksigner` 签名。APK 清单的唯一来源是 `crates/ui/android/AndroidManifest.xml`；合规文件组成见 `doc/Compliance.md`「分发产物与义务」。

```bash
export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"
export ANDROID_NDK="$ANDROID_NDK_HOME"          # skia-bindings 只认这两个变量，缺了直接 panic
export ANDROID_PLATFORM="android-35"
export ANDROID_JAR="$ANDROID_HOME/platforms/android-35/android.jar"
export ANDROID_D8_JAR="$ANDROID_HOME/build-tools/35.0.0/lib/d8.jar"
export RUSTFLAGS='-C link-arg=-Wl,-z,max-page-size=16384'

cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline   # 定向检查，不进四条门禁
tools/android/build-apk.sh            # → target/apk/localsync.apk（加 --release 出 release 包）
```

Windows 下使用 `scripts\build.bat --target android --release`（或 `scripts\package.bat --target android --release`），底层调用 `tools/android/build-apk.ps1`；环境变量用 `set` 或 `$env:` 设置，不需要 Git Bash。

- Skia 预编译包：`tools/android/build-apk.*` 在 `SKIA_BINARIES_URL` 未设时识别 `LOCALSYNC_SKIA_CACHE_DIR`（缓存根目录）并自动设置 `file://<缓存根>/{tag}/skia-binaries-{key}.tar.gz`；也可直接设置 `SKIA_BINARIES_URL`。**不要**设 `FORCE_SKIA_BINARIES_DOWNLOAD`（它走 `git rev-parse` 分支，crates.io 源码包没有 `.git`，会退回全量源码编译 Skia）；`SKIA_BINARIES_URL` 的有无 / 取值变化会触发 `skia-bindings` 构建脚本重跑，固定使用同一种本地缓存方式可避免反复失效；
- 发布签名：`--release` 必须设置 `ANDROID_KEYSTORE`（签名库路径）、`ANDROID_KEY_ALIAS`、`ANDROID_KEYSTORE_PASS`，`ANDROID_KEY_PASS` 可选（缺省与 KeyStore 密码相同）；`apksigner` 通过 `--ks-pass env:...` / `--key-pass env:...` 从环境变量取密码，密码不出现在命令行，密钥库与密码不入库；debug 构建仍使用 `~/.android/debug.keystore`（可用 `ANDROID_DEBUG_KEYSTORE` 覆盖），release 不会回退到调试签名；
- 清单不写死 `android:debuggable`：debug 由 `aapt2 link --debug-mode` 注入，release 保持非 debuggable；签名后执行 `apksigner verify` 校验产物；
- 构建链不使用 Gradle；Java 胶水源码在 `crates/platform/android/java`，Rust 入口是 `crates/platform/src/{jni,glue,foreground,network}.rs`（方法名与 JNI 签名一一对应），打包链决策见 `doc/Roadmap.md`「决策节点」；
- 启动组件是 `dev.localsync.MainActivity`（继承 `NativeActivity`，只为把 Activity 交给胶水层做运行时授权），`am start -n dev.localsync/dev.localsync.MainActivity`；
- 产物与 `target/` 一样不入库；改动 `ui` / `platform` / `fs` 时跑 NDK check；真机安装授权见「环境限制」；一次性真机探针 `tools/t1-spike` 是独立 workspace，不参与主门禁。

## 四、依赖与理由

生产依赖只允许出现在其归属 crate，新增必须写明理由；版本以 `Cargo.toml` / `Cargo.lock` 为准。

| 依赖 | 归属 | 理由 |
| --- | --- | --- |
| `serde` | `proto` | 消息与路径序列化；字段顺序即线上顺序 |
| `bincode` | `proto` | 紧凑、稳定的 varint 编码；用 `bincode::serde` API，关闭 `derive` |
| `thiserror` | 全部领域层 | 类型化错误 |
| `blake3` | `identity`、`pairing`、`fs` | 设备 ID、短码派生值、内容哈希与清单摘要（唯一生产实现） |
| `rcgen` | `identity` | Ed25519 密钥与自签证书；`from_key_der` 重建身份 |
| `quinn` | `transport` | QUIC；必须关默认特性改用 `rustls-ring` |
| `rustls` | `transport` | TLS 1.3 双向认证；`ring` 后端，`default-features = false` |
| `rustls-pki-types` | `transport` | 证书 / 私钥 DER 类型 |
| `socket2` | `transport`、`discovery` | `transport` 显式设置 UDP 收发缓冲（Windows 默认 64 KB 会卡吞吐）；`discovery` 为 UDP 5354 广播发现设置广播与端口复用 |
| `tokio` | `transport`、`discovery`、`engine`、`cli` | 异步运行时；`discovery` 用于同时等待 mDNS 与广播公告并处理公告过期，`engine` 用多线程 rt，`cli` 用 `signal` |
| `mdns-sd` | `discovery` | 纯 Rust mDNS，自带接口增删监测；公开 `set_host_ttl` 压广告 TTL |
| `if-addrs` | `discovery` | 枚举 IPv4 接口、掩码与定向广播地址（`mdns-sd` 同源依赖）；UDP 5354 广播发现用于选择发送目标并判定热点主机（子网首地址或不承载默认路由的接口） |
| `pico-args` | `cli` | 极简参数解析，避免为联调工具引入 clap |
| `rusqlite` | `store` | 持久化；`bundled` 自带 SQLite C 源码，免系统依赖 |
| `ring` | `pairing`、`engine` | HKDF-SHA256 短码派生；`SystemRandom` 生成 `mapping_id`；与 rustls 同版本 |
| `windows-sys` | `platform`（`cfg(windows)`） | DPAPI、监听、原子替换、剩余空间；全仓库唯一 `unsafe` 边界 |
| `rustix` | `platform`（`cfg(unix)`） | inotify、`statvfs`；安全封装、无 `unsafe`，Linux / Android 同一实现 |
| `secret-service` | `platform`（Linux 桌面） | Secret Service 私钥存储；阻塞 API，不引入 tokio；Android / Windows 不编译 |
| `slint` / `slint-build` | `ui` | GPLv3 UI；精确版本 1.18.1，`default-features = false` + winit + software |
| `embed-resource` | `ui`（Windows 构建脚本） | 把 `assets/app.rc` 与多尺寸 `icon.ico` 编译进 `localsync-ui.exe`，供资源管理器 / 快捷方式显示应用图标；只影响 Windows 构建 |
| `sys-locale` | `platform` | 读取当前系统首选语言标签（Windows / Debian / Android）；界面语言协商的唯一系统入口 |
| `rspolib` | `ui`（构建脚本） | `build.rs` 解析 `crates/ui/i18n/zh-CN/LC_MESSAGES/localsync-ui.po` 生成 Rust 文案表；与 Slint 打包翻译共用同一份 `.po`（Slint 编译器已依赖） |
| `localsync-testkit` | `engine` / `proto`（dev-only） | T2 夹具；`publish = false`，不进入发布产物 |

**坑位**：`rustls` 默认后端是 `aws-lc-rs`，需要 cmake / nasm，当前环境没有。`quinn` 必须这样接入：

```toml
quinn = { version = "0.11", default-features = false, features = ["runtime-tokio", "rustls-ring", "log"] }
```

不要打开 `quinn` 默认特性（会拉进 `aws-lc-rs`）。`proto::Digest` 只是 32 字节不透明值，哈希的唯一生产实现属于 `fs`。

## 五、环境限制

产品平台约束见 `doc/Design.md`「平台要点」；本表只记录开发机 / 构建测试环境限制。

| 限制 | 影响 | 处置 |
| --- | --- | --- |
| 全局 git / cargo 代理指向未运行的本地端口 | 访问 crates.io 报 `Failed to connect ... over proxy` | 仓库根 `.cargo/config.toml` 已显式 `[http] proxy = ""`；需要代理的机器改回代理地址 |
| 只有 Windows 与 Android target，缺 Linux C 工具链 | `ring` / SQLite 交叉构建需要 `x86_64-linux-gnu-gcc`，本机无法完成 Debian 全量 check | Debian 原生构建与钥匙环实测在 Debian 主机执行（验收见 `doc/Roadmap.md`） |
| Android 真机 USB 安装 | 开发者选项未开「USB 安装」或设备锁屏时，`adb install` 报 `INSTALL_FAILED_ABORTED: User rejected permissions` | 安装前唤醒并解锁，在开发者选项授权「USB 安装」 |

## 六、门禁结果

执行结果不落文档，以本地输出为准；里程碑验收结论写 `doc/Roadmap.md`，证据与记录格式约定见 `AGENTS.md`。

## 七、真机验收项

只记「哪台机器、哪些项、结论」，不附截图。机器用平台 + 系统版本标注（如「Android 16 真机」「Windows 11 桌面」），不写具体设备型号。

系统内视觉与交互清单：

| 组 | 检查项 |
| --- | --- |
| 主题与排版 | 主题 token 单一来源；中文无缺字 / 截断；长路径省略且可看全；数字与进度不抖动 |
| 状态覆盖 | 无设备 / 发现中 / 已发现 / 连接中 / 已连接 / 断开 / 未配对 / 配对失败；无映射 / 未选本机目录 / 授权撤销；预演（空 / 仅新增 / 覆盖 / 删除）/ 进度 / 完成 / 待定 / 校验失败；冲突三选项 / 严格删除确认 / 回收站各态；错误给可读原因与下一步 |
| 平台 | Windows 100% / 150%（并测 200%）DPI；Debian X11（Wayland 若支持）；深色模式；最小窗口；字体缺失回退 |
| 交互 | Tab 顺序、Enter / Esc 一致；危险操作有视觉区分与二次确认；无占位控件、假数据、未接线按钮；原生关闭不绕过退出确认；Android 返回键逐层后退（层级见 `doc/UI.md`「交互契约」） |
