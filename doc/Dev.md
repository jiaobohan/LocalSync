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
| JDK | 17（AGP 8.x 要求） |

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

- 桌面包只打当前主机：Windows 为便携 zip（不提供 MSI 安装器），内含 `localsync-ui.exe`、`localsync.exe`、`setup-firewall.ps1`、`LICENSE`、`THIRD-PARTY-NOTICES.md` 与 `doc/UserGuide.md`；Linux 为 tar.gz（内含两个可执行文件与同一组文档 / 许可文件）并同时生成 deb，deb 安装到 `/usr/bin`，附带 `.desktop`、`icon.svg`，并把 `LICENSE`（作为 `copyright`）、`THIRD-PARTY-NOTICES.md` 与 `doc/UserGuide.md` 装入 `/usr/share/doc/localsync`；
- Windows 防火墙规则由随包脚本维护：解压后管理员运行 `setup-firewall.ps1`，按当前目录的 `localsync-ui.exe` / `localsync.exe` 路径写入 UDP 入站规则（覆盖 QUIC 与 UDP 5354 广播发现），`-Remove` 移除同名规则；程序移动目录后重新运行即可覆盖旧规则；
- Linux deb 由 `dpkg-deb --root-owner-group --build` 组装，需要 `dpkg-deb`；文件名 `localsync_<版本>_<amd64|arm64>.deb`，`LOCALSYNC_MAINTAINER` 可覆盖 `Maintainer` 字段，debug 包的 Debian 版本号带 `~debug`；
- 产物统一写 `dist/`（不入库），桌面包暂存目录在 `target/package/`；`--debug` 产物文件名带 `-debug`，`--no-build` 跳过重新构建，`DIST_DIR` 可覆盖输出目录；
- Android 构建需要「Android 构建」一节列出的 SDK / NDK / JDK 环境，产物命名为 `localsync-<版本>-android-arm64-v8a.apk`；Windows 原生组装由 `tools/android/build-apk.ps1` 完成，与 `tools/android/build-apk.sh` 同流程；
- Windows 的 `*.bat` 只调用系统自带的 `powershell.exe` 执行同目录 `*.ps1`，不查找或依赖 bash；
- 应用图标以 `crates/ui/assets/icon.svg` 为设计源：桌面窗口图标由 `crates/ui/ui/main.slint` 的 `MainWindow.icon` 直接引用；Windows exe 文件图标由 `assets/app.rc` + `icon.ico` 经 `build.rs` 的 `embed-resource` 嵌入（仅 Windows 主机且目标为 Windows 时执行，交叉构建 Android 等非 Windows 目标不参与链接）；Android 启动器图标在 `crates/ui/android/res`（自适应背景 / 前景 / 单色三层），构建脚本先 `aapt2 compile --dir`，再把编译包作为位置参数传给 `aapt2 link`（`-R` 是 overlay 语义，不能用于普通资源包）。

### 许可合规检查

`doc/UserGuide.md` 与 `THIRD-PARTY-NOTICES.md` 随三端产物分发；APK 由 `aapt2 link -A` 把同一组文档作为 `assets/` 条目打包。义务与产物清单见 `doc/Compliance.md`。

```bash
python scripts/check-licenses.py --offline          # 工作区许可字段与依赖表达式兼容性
python scripts/check-licenses.py --offline --list   # 追加列出全部第三方包与许可表达式
```

该脚本不进四条门禁，依赖变动或发布打包前执行；检查输出中的计数与日志不写入文档。

### Android 交叉构建

```bash
cargo ndk -t arm64-v8a -t armeabi-v7a --platform 30 build -p localsync-cli
```

- **最低 API 30**：`mdns-sd` 依赖的 `if_addrs` 需要 bionic 的 `getifaddrs`（API 30 起提供），与全文件权限的起始版本一致；
- 需要 `ANDROID_HOME` 与 `ANDROID_NDK_HOME`；`--platform` 不能写成 `-p`（`-p` 是 `--package`，cargo-ndk 会 panic）；
- 只保证 host 目标，Linux 二进制在目标机原生构建最省事。

### T1 验证据（`tools/t1-spike`，一次性）

Slint 走 Android 后端必须带 Skia 预编译包（`i-slint-renderer-skia`）。直连 GitHub 下载不可用时会退回源码构建（先下载 `skia` 源码再编译，耗时很长）；先用代理把对应 `skia-binaries-<key>.tar.gz` 取到本地缓存（目录结构 `<缓存根>/<tag>/skia-binaries-<key>.tar.gz`），再用 `SKIA_BINARIES_URL` 指向本地 HTTP 服务或直接使用 `file://` 模板。本仓库 `tools/android/build-apk.*` 在 `SKIA_BINARIES_URL` 未设时识别 `LOCALSYNC_SKIA_CACHE_DIR`（缓存根目录）并自动设置 `file://<缓存根>/{tag}/skia-binaries-{key}.tar.gz`。**不要**设 `FORCE_SKIA_BINARIES_DOWNLOAD`（它走 `git rev-parse` 分支，crates.io 源码包没有 `.git`，会退回全量编译 Skia）；`SKIA_BINARIES_URL` 的有无 / 取值变化会触发 `skia-bindings` 构建脚本重跑，固定使用同一种本地缓存方式可避免反复失效。

```bash
export ANDROID_JAR="$ANDROID_HOME/platforms/android-35/android.jar"
export SKIA_BINARIES_URL='http://127.0.0.1:8765/{tag}/skia-binaries-{key}.tar.gz'
export RUSTFLAGS='-C link-arg=-Wl,-z,max-page-size=16384'   # NDK r27 默认 4 KB
cargo apk build --lib    # → tools/t1-spike/target/debug/apk/localsync-t1.apk
```

已有本地包时可不启动 HTTP 服务：`SKIA_BINARIES_URL='file://<缓存根>/{tag}/skia-binaries-{key}.tar.gz'`（Unix 绝对路径写作 `file:///<缓存根>/...`），或对 `tools/android/build-apk.*` 只设 `LOCALSYNC_SKIA_CACHE_DIR`。Android 构建脚本只在 `RUSTFLAGS` 缺少 16 KB 页对齐参数时追加一次，不会重复追加导致 `skia-bindings` 重新编译。

`android-build` 在部分环境找不到 SDK 平台，需要显式 `ANDROID_JAR` / `ANDROID_D8_JAR`；设备侧辅助见 `tools/t1-spike/README.md`。`tools/t1-spike` 是独立 workspace，不参与主门禁。

## 二、仓库结构

分层、依赖方向与 crate 职责的唯一来源是 `AGENTS.md`「分层与模块边界」。本文件只记构建事实：`ui` 通过 `HostHandle` 的命令 / 事件通道与引擎交互，不直接触达领域层；`proto` 不依赖任何内部模块，也不含 `cfg(target_os)`。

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

### 吞吐基准（不进四条门禁）

```bash
cargo test --release -p localsync-engine --test perf_transfer --offline -- --ignored --nocapture --test-threads=1
cargo test --release -p localsync-engine --test perf_transfer --offline perf_many_small_files -- --ignored --nocapture
```

两个用例：`perf_single_large_file`（192 MiB 单文件）、`perf_many_small_files`（2000 × 32 KiB）。必须用 `--release`；只能同机前后对比（旧版 `git stash` + 另存构建产物，与新版交替跑 3–5 轮取中位），本机噪声可达 ±10%，不要用单次结果下结论；断言只检查内容与计数，不设速度下限。数据面调参在 `crates/transport/src/lib.rs` 的 `Tuning`，改参数前先跑这对用例。

### Android 构建

APK 由 `tools/android/build-apk.sh`（Unix / Git Bash）或 `tools/android/build-apk.ps1`（Windows 原生 PowerShell，不依赖 bash）组装：`cargo ndk` 出 cdylib，`javac` + `d8` 出 `classes.dex`，`aapt2` 编译 `crates/ui/android/res` 并以 `-A` 把 `LICENSE`、`THIRD-PARTY-NOTICES.md` 与 `doc/UserGuide.md` 作为 `assets/` 打入 APK，`zipalign` 做 16 KB 页面段对齐，`apksigner` 签名。清单的唯一来源是 `crates/ui/android/AndroidManifest.xml`。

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

- 发布签名：`--release` 必须设置 `ANDROID_KEYSTORE`（签名库路径）、`ANDROID_KEY_ALIAS`、`ANDROID_KEYSTORE_PASS`，`ANDROID_KEY_PASS` 可选（缺省与 KeyStore 密码相同）；`apksigner` 通过 `--ks-pass env:...` / `--key-pass env:...` 从环境变量取密码，密码不出现在命令行，密钥库与密码不入库；debug 构建仍使用 `~/.android/debug.keystore`（可用 `ANDROID_DEBUG_KEYSTORE` 覆盖），release 不会回退到调试签名；
- 清单不写死 `android:debuggable`：debug 由 `aapt2 link --debug-mode` 注入，release 保持非 debuggable；签名后执行 `apksigner verify` 校验产物；
- 不走 Gradle：`cargo-apk` 不编译 Java、清单里也没有 `<service>`，而本机 Gradle 8.2 / AGP 组合对 SDK 35 不友好；脚本沿用 T1 已验过的 build-tools 流程；
- Java 胶水源码在 `crates/platform/android/java`，Rust 入口是 `crates/platform/src/{jni,glue,foreground,network}.rs`（方法名与 JNI 签名一一对应）；
- 启动组件是 `dev.localsync.MainActivity`（继承 `NativeActivity`，只为把 Activity 交给胶水层做运行时授权），`am start -n dev.localsync/dev.localsync.MainActivity`；
- debug APK 约 535 MB（Skia 调试符号未 strip），`adb install` 约 20 s；产物与 `target/` 一样不入库；
- 改动 `ui` / `platform` / `fs` 时跑 NDK check；真机安装授权见「环境限制」。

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
| `if-addrs` | `discovery` | 枚举 IPv4 接口、掩码与定向广播地址（`mdns-sd` 同源依赖）；UDP 5354 广播发现用于选择发送目标与判定热点主机的子网首地址 |
| `pico-args` | `cli` | 极简参数解析，避免为联调工具引入 clap |
| `rusqlite` | `store` | 持久化；`bundled` 自带 SQLite C 源码，免系统依赖 |
| `ring` | `pairing`、`engine` | HKDF-SHA256 短码派生；`SystemRandom` 生成 `mapping_id`；与 rustls 同版本 |
| `windows-sys` | `platform`（`cfg(windows)`） | DPAPI、监听、原子替换、剩余空间；全仓库唯一 `unsafe` 边界 |
| `rustix` | `platform`（`cfg(unix)`） | inotify、`statvfs`；安全封装、无 `unsafe`，Linux / Android 同一实现 |
| `secret-service` | `platform`（Linux 桌面） | Secret Service 私钥存储；阻塞 API，不引入 tokio；Android / Windows 不编译 |
| `slint` / `slint-build` | `ui` | GPLv3 UI；精确版本 1.18.1，`default-features = false` + winit + software |
| `embed-resource` | `ui`（Windows 构建脚本） | 把 `assets/app.rc` 与多尺寸 `icon.ico` 编译进 `localsync-ui.exe`，供资源管理器 / 快捷方式显示应用图标；只影响 Windows 构建 |
| `localsync-testkit` | `engine` / `proto`（dev-only） | T2 夹具；`publish = false`，不进入发布产物 |

**坑位**：`rustls` 默认后端是 `aws-lc-rs`，需要 cmake / nasm，当前环境没有。`quinn` 必须这样接入：

```toml
quinn = { version = "0.11", default-features = false, features = ["runtime-tokio", "rustls-ring", "log"] }
```

不要打开 `quinn` 默认特性（会拉进 `aws-lc-rs`）。`proto::Digest` 只是 32 字节不透明值，哈希的唯一生产实现属于 `fs`。

## 五、契约冻结

`proto_version = 2` 是当前冻结契约：枚举变体与结构体字段只追加到末尾；语义变更提升 `proto_version` 并单独立项；修改 `crates/proto` 必须同步 `doc/Protocol.md` 与会话级桩测试；`proto` 里禁止业务判定与平台 `cfg`。完整规则见 `doc/Protocol.md` 开头。

## 六、环境限制

| 限制 | 影响 | 处置 |
| --- | --- | --- |
| 全局 git / cargo 代理指向未运行的本地端口 | 访问 crates.io 报 `Failed to connect ... over proxy` | 仓库根 `.cargo/config.toml` 已显式 `[http] proxy = ""`；需要代理的机器改回代理地址 |
| 只有 Windows 与 Android target，缺 Linux C 工具链 | `ring` / SQLite 交叉构建需要 `x86_64-linux-gnu-gcc`，本机无法完成 Debian 全量 check | Secret Service 适配已用独立临时 crate 编译验证；Debian 原生构建与钥匙环实测必须另机执行 |
| 仅 IPv4 | `discovery` 过滤 IPv6（端点绑定 IPv4 通配地址） | v1 只承诺 IPv4 局域网；IPv6-only 网络二期评估 |
| Android 最低 API 30 | `if_addrs` 需要 `getifaddrs`；全文件权限同样自 API 30 起 | 低于 Android 11 的设备不支持，属产品范围决定 |
| Android 真机 USB 安装 | 开发者选项未开「USB 安装」或设备锁屏时，`adb install` 报 `INSTALL_FAILED_ABORTED: User rejected permissions` | 安装前唤醒并解锁，在开发者选项授权「USB 安装」 |

## 七、门禁结果

门禁命令只在本文件第三节定义；执行结果不落文档，以本地输出为准。`ignored` 用例只在「定向回归」维护，里程碑验收结论（日期 + 结论 + 未关闭项）写 `doc/Roadmap.md`。

## 八、真机验收项

只记「哪台机器、哪些项、结论」，不附截图。机器用平台 + 系统版本标注（如「Android 16 真机」「Windows 11 桌面」），不写具体设备型号。

系统内视觉与交互清单：

| 组 | 检查项 |
| --- | --- |
| 主题与排版 | 主题 token 单一来源；中文无缺字 / 截断；长路径省略且可看全；数字与进度不抖动 |
| 状态覆盖 | 无设备 / 发现中 / 已发现 / 连接中 / 已连接 / 断开 / 未配对 / 配对失败；无映射 / 未选本机目录 / 授权撤销；预演（空 / 仅新增 / 覆盖 / 删除）/ 进度 / 完成 / 待定 / 校验失败；冲突三选项 / 严格删除确认 / 回收站各态；错误给可读原因与下一步 |
| 平台 | Windows 100% / 150%（并测 200%）DPI；Debian X11（Wayland 若支持）；深色模式；最小窗口；字体缺失回退 |
| 交互 | Tab 顺序、Enter / Esc 一致；危险操作有视觉区分与二次确认；无占位控件、假数据、未接线按钮；原生关闭不绕过退出确认；Android 返回键逐层后退（预演 → 目录 → 设备 → 页签 → 退出确认），浮层内只关浮层 |

## 九、布局与视觉回归

界面布局靠 `crates/ui` 的进程内断言回归，不做截图比对；用例名描述可见行为（侧栏断点、切页不跳窗、提示悬浮不推内容、移动端铺宽、复选框对齐等），新增断言必须能在移除对应实现时失败。
