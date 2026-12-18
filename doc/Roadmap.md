# 项目路标

本文件只记录里程碑状态、退出标准、验收结论、决策与风险。功能语义见 `doc/Design.md`，协议、差异、持久化分别见 `doc/Protocol.md`、`doc/StateMachine.md`、`doc/Database.md`；逐轮结果不做文档记录，变更原因见提交说明。

## 一、总览

三个交付层次：

- **v0.1 引擎可用**（M0–M6）：纯命令行，两端可完成一次正确的严格 / 宽松同步；
- **v0.2 桌面可用**（M7）：Slint 桌面 UI 接入；
- **v1.0 三端可用**（M8–M9）：Android 适配完成，发布就绪。

关键路径：M0 → M1 → M2 → M3 → M4 → M5 → M6 → M7 → M8 → M9。
并行轨道：T1 Android 前置验证（M0 起，已完成）、T2 测试基建（M1 起，已完成）。

| 里程碑 | 主题 | 关键交付 | 规模 | 状态 |
| --- | --- | --- | --- | --- |
| M0 | 规格定稿 | 协议消息表、状态机、DB schema | S | 已完成（2026-12-03） |
| M1 | 协议与发现 | quinn 建连、mDNS 发现、仲裁 | M | 已完成（2026-12-04） |
| M2 | 配对与信任 | 短码配对、安全存储、信任库 | S | 已完成（2026-12-04） |
| M3 | 映射与清单 | 映射镜像、代数、流式清单 | M | 已完成（2026-12-04） |
| M4 | 差异引擎 | 扫描、哈希缓存、基线、监听 | L | 已完成（2026-12-04） |
| M5 | 传输引擎 | 续传、原子写、校验、进度 | M | 已完成（2026-12-04） |
| M6 | 同步模式 | 严格 / 宽松、冲突、回收站 | M | 已完成（2026-12-04） |
| M7 | 桌面 UI | Slint 三平台构建与界面 | L | 已完成（2026-12-15） |
| M8 | Android | 胶水层、前台服务、存储模型 | L | 已完成（2026-12-17） |
| M9 | 发布准备 | 许可、打包、文档 | S | 进行中；2026-12-18 文档与合规完成 |

规模为数量级估算（S ≈ 数天，M ≈ 1–2 周，L ≈ 数周），用于排序而非承诺。

## 二、里程碑

已完成的里程碑只保留退出标准表；进行中的里程碑保留切片表，完成后折叠为一行。

### M0–M8（已完成）

交付与边界细节已固化进规格文档；下表只保留退出标准，作为验收依据。

| 里程碑 | 退出标准 | 完成 |
| --- | --- | --- |
| M0 | 两个空实现按规格完成一次握手与清单交换的桩测试 | 2026-12-03 |
| M1 | 自动发现并数秒内建连；断开后免手动重连；两端同时发起只保留一条连接 | 2026-12-04 |
| M2 | 首次配对成功；重启后免配对；模拟中间人时双端短码不一致；错误短码触发限速 | 2026-12-04 |
| M3 | 一端建映射另一端出现镜像；选择本机目录后可双向拉取；删除在连续两次完整列表后收敛；10 万条目清单交换内存平稳 | 2026-12-04 |
| M4 | 与参考模型逐项一致；重复同步零变更；监听漏报能被兜底全扫纠正 | 2026-12-04 |
| M5 | 1 GB 文件中断多次后内容完整；强杀进程无半文件；路径穿越与保留名全部拒绝 | 2026-12-04 |
| M6 | 模式 × 差异矩阵全绿；严格模式校验差异为零；宽松模式仅本地项不计入差异；回收站可撤销 | 2026-12-04 |
| M7 | 真实目录完成一次同步，冲突与删除均可在界面内处理完毕 | 2026-12-15 |
| M8 | 真机与桌面完成一次双向同步；国产 ROM 上可自助排障 | 2026-12-17 |

M0–M8 期间的关键决策见「决策节点」；M1 的 UDP 实测结论见「决策节点」的 UDP 一行。

### M5 性能基线（2026-12-10）

命令与用法见 `doc/Dev.md`「门禁命令」的吞吐基准；`--release`，同机交替跑 3–5 轮取中位。本节是一次性专项基线，不随提交更新，只有重做性能专项时才覆盖数值。本机（Windows / NTFS，进程内回环）：

| 场景 | 本轮开始前 | 本轮之后 | 结论 |
| --- | --- | --- | --- |
| 2000 × 32 KiB | 424–434 文件/s | 614–628 文件/s | +46%（中位 429 → 627）；其中 fsync 批量化单独量到 447 → 626 |
| 192 MiB 单文件 | 475–494 MiB/s | 428–472 MiB/s | 无变化（噪声内） |

每文件固定成本实测（2000 × 32 KiB）：约 2.0 ms，其中 `PullTarget::prepare` 0.18 ms、`FileSink::finish` 1.03 ms（含 fsync 0.46 ms）、基线事务 0.04 ms。

数据面调参（单流收窗口 4 MiB、连接窗口 16 MiB、MTU 1452、初始 RTT 50 ms）与 fsync 批量化、预取流水线的依据在 `transport::Tuning` 注释与 `doc/Design.md`「传输与执行」。待真机验证：流水线收益随 RTT 增长，回环只能看到 +0～3%；断电自愈与 1 MiB 进度粒度只能在真机复测。没有真机数据前不得宣称“小文件快 N 倍”。

### M9 发布准备（S，进行中：2026-12-18）

**目标**：可安装、合规、可支持。

**交付**：Windows 便携 zip / deb / APK 打包与签名；Windows 防火墙规则脚本；应用图标；用户文档与排障引导；GPLv3 合规检查（许可已于 2026-12-04 选定，`LICENSE` 与各 crate 的 `license.workspace` 已就位）。

| 切片 | 内容 | 状态 |
| --- | --- | --- |
| 应用图标 | `crates/ui/assets/icon.svg` 设计源；桌面窗口图标、Windows exe 资源、Android 自适应 / 单色启动器图标 | 接入完成（2026-12-18）：Windows exe 图标提取与 Android 资源编译 / 链接通过 |
| 打包与签名 | Windows 便携 zip 与 `setup-firewall.ps1`、Linux tar.gz / deb、Android 发布签名与非 debuggable release、APK / 桌面打包链 | 脚本完成（2026-12-18）：Windows zip 产物与 Android 发布签名已验证；Debian 原生 deb 构建待执行 |
| 文档与合规 | 用户文档与排障引导、GPLv3 合规检查 | 完成（2026-12-18）：用户文档与排障引导、许可合规检查与三端产物的文档 / 许可文件接入 |

**证据（应用图标，2026-12-18）**：`cargo build -p localsync-ui --offline` 编译 `Window.icon` 与 Windows 资源，从产物 `localsync-ui.exe` 提取到 32×32 图标；`aapt2 compile --dir crates/ui/android/res` 与 `aapt2 link`（清单 + 编译资源包）通过，`aapt2 dump resources` 列出 `color/ic_launcher_background`、`drawable/ic_launcher_foreground`、`drawable/ic_launcher_monochrome`、`mipmap/ic_launcher`；按 `doc/Dev.md`「T1 验证据」配置 Skia 预编译包后执行 `tools/android/build-apk.sh` 重建 APK 通过，`aapt2 dump resources target/apk/localsync.apk` 列出同一组图标资源，`aapt2 dump xmltree target/apk/localsync.apk` 确认 `icon` / `roundIcon` 指向 `@mipmap/ic_launcher`。

**证据（打包与签名，2026-12-18）**：未设置 `ANDROID_KEYSTORE` 等发布签名变量时，`tools/android/build-apk.ps1 --release --offline` 与 `tools/android/build-apk.sh --release --offline` 均在构建前失败，不回退调试签名；使用临时 release 密钥库执行两者 `--release --offline` 均通过，`aapt2 dump xmltree target/apk/localsync.apk --file AndroidManifest.xml` 无 `debuggable`，`apksigner verify --print-certs` 显示临时证书 DN；debug 构建由 `aapt2 link --debug-mode` 注入 `debuggable=true`。`scripts/package.ps1 --no-build` 与 `scripts/package.sh --no-build` 生成的 Windows zip 含 `localsync-ui.exe`、`localsync.exe`、`LICENSE` 与 `setup-firewall.ps1`；Linux deb 分支以临时 `dpkg-deb` 桩验证产物命名与 `DEBIAN/control` 生成。

**证据（文档与合规，2026-12-18）**：`python scripts/check-licenses.py --offline` 通过，工作区各 crate 许可字段均为 `GPL-3.0-only`，Cargo 解析到的第三方依赖许可表达式均含允许选项；`scripts/package.ps1 --no-build` 生成的 Windows zip 列出 `LICENSE`、`THIRD-PARTY-NOTICES.md`、`doc/UserGuide.md` 与 `setup-firewall.ps1`，`scripts/package.sh --no-build` 的 Linux 分支以临时 `dpkg-deb` 桩验证 tar.gz 与 deb 的文档 / 版权文件布局；`tools/android/build-apk.ps1 --release --offline` 与 `tools/android/build-apk.sh --release --offline`（临时 release 密钥库）重建 APK 后 `unzip -l target/apk/localsync.apk` 列出 `assets/LICENSE`、`assets/THIRD-PARTY-NOTICES.md`、`assets/doc/UserGuide.md`，内容与仓库一致；用户文档与合规声明见 `doc/UserGuide.md`、`doc/Compliance.md`、`THIRD-PARTY-NOTICES.md`。

**退出标准**：三端发布产物齐备，许可合规。

## 三、并行轨道

### T1 Android 前置验证（已完成 2026-12-04）

**结论**（Android 16 真机）：Slint 上真机、中文 IME、通知与前台服务、`utimensat` 纳秒精度、`MANAGE_EXTERNAL_STORAGE`、跨进程 inotify、16 KB ELF 对齐全部通过；三端统一 Slint，不启用 Compose 降级。

**边界**：本机页大小 4 KB，只验证 ELF 对齐、未在 16 KB 页设备运行；inotify 的 `max_user_watches` 被 SELinux 挡住不可读，漏报依赖全扫兜底；通知 / 前台服务用 Java 验证系统行为，Kotlin 胶水留到 M8。

工具 `tools/t1-spike`（Slint 探针）与 `notify-app`（Java 通知 / 前台服务探针）是独立 workspace，不参与主门禁；构建步骤见 `doc/Dev.md`「T1 验证据」。

### T2 测试基建（已完成 2026-12-06）

双引擎夹具、可控时钟、故障注入、模型对照器、恶意清单语料均保留为持续回归；设计与清单见 `doc/Testing.md`。`localsync-testkit` 只允许作为 `dev-dependencies`。

**边界**：注入点是持久化边界返回错误，不是真实 `SIGKILL` / `TerminateProcess`；线缆 fuzz 不接 libfuzzer；无元数据的旧版回收站孤儿目录保持原状。

## 四、发布门槛

| 版本 | 包含 | 门槛 |
| --- | --- | --- |
| v0.1 | M0–M6 | **引擎完成标记**：自动化测试（含真实 QUIC 回环）全绿 |
| v0.2 | + M7 | GUI 用真实目录完成一次严格同步；冲突、删除、回收站撤销均可在界面内处理；M7f 视觉清单通过 |
| v1.0 | + M8、M9 | 三端互通；Android 真机同步通过；许可合规 |

v0.1 只作为引擎完成标记，不对外发布。M7 首轮验收必须用真实目录与真实文件系统。

## 五、决策节点

本表是当前决策快照：同一决策域只保留最新结论，变更时覆盖原行，历史见提交说明；已被推翻的结论不并列保留。

| 决策 | 结论（日期） | 影响 |
| --- | --- | --- |
| Android 存储模型 | 全文件权限 `MANAGE_EXTERNAL_STORAGE`（2026-12-03） | 存储模型 |
| UDP 实测是否可用 | Windows ↔ Debian 经 mDNS 发现后 QUIC 建连成功，UDP 可用，**不降级** TCP + TLS（2026-12-04） | 传输层选型 |
| Slint IME 验证 | Slint 在 Android 16 真机通过（2026-12-04） | UI 方案 |
| 默认同步模式 | **宽松**（`mappings.default_mode = 0`，由接收端持有）（2026-12-04） | 创建端不设置模式 |
| Slint 许可 | **GPLv3**，`LICENSE` + `license = "GPL-3.0-only"`（2026-12-04） | 发布合规与依赖口径 |
| Debian 私钥保护 | **Secret Service**，无钥匙环时回退 `0600` + 告警（2026-12-04） | 私钥静态保护 |
| Android 打包链 | 不走 Gradle：`cargo-ndk` 出 `.so`，build-tools 直接组 APK（`javac`/`d8` + `aapt2` + `zipalign` + `apksigner`），胶水用 Java（2026-12-13） | M8c 实现语言与构建命令 |
| 0-RTT early data | v1 不启用；局域网 RTT < 1 ms，先做会话恢复（PSK）（2026-12-04） | 握手轮次 |

## 六、风险与缓冲

- **IPv4 only**：发现层过滤 IPv6（端点绑定 IPv4 通配地址，link-local 无 scope id 不可拨号），IPv6-only 网络二期再评估；
- **Debian 私钥保护**：真实桌面 / SSH / 无钥匙环三条路径需在 Debian 实机验证；未验证前不得宣称“系统级安全存储”；
- **极端丢包下的同时配对**：双方同时发起时，极端丢包可能让两端各保留一条连接，需要重试；不在本轮做跨连接收敛；
- **映射删除靠推断**：创建端数据库回滚会让对端在连续两次完整列表后删除镜像（基线可重建，不涉及文件删除）；若出现误删事故，再改为显式墓碑消息；
- **关键路径风险**：M9 发布准备留独立缓冲；每个里程碑不达退出标准不进入下一个；
- **热点发现边界**：UDP 5354 广播公告与热点主机中继只解决发现；AP 完全隔离客户端互访时仍无法直连同步。热点主机与双客户端三方向真机验收已通过（2026-12-17，热点主机无 Wi-Fi / 移动数据）；实测部分热点主机接口地址不是子网首地址（非 `x.x.x.1`），当前中继按子网首地址判定热点主机，在真正屏蔽客户端互播的热点上仍需确认中继是否触发并调整判定。
