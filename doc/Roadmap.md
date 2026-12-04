# 项目路标

## 一、总览

三个交付层次：

- **v0.1 引擎可用**（M0–M6）：纯命令行，两端可完成一次正确的严格 / 宽松同步；
- **v0.2 桌面可用**（M7）：Slint 桌面 UI 接入；
- **v1.0 三端可用**（M8–M9）：Android 适配完成，发布就绪。

关键路径：M0 → M1 → M2 → M3 → M4 → M5 → M6 → M7 → M8 → M9
并行轨道：T1 Android 前置验证（M0 起）、T2 测试基建（M1 起，持续）

| 里程碑 | 主题 | 关键交付 | 规模（参考） | 状态 |
|---|---|---|---|---|
| M0 | 规格定稿 | 协议消息表、状态机、DB schema | S | 已完成（2026-12-03） |
| M1 | 协议与发现 | quinn 建连、mDNS 发现、仲裁 | M | 已完成（2026-12-04） |
| M2 | 配对与信任 | 短码配对、安全存储、信任库 | S | 已完成（2026-12-04） |
| M3 | 映射与清单 | 映射镜像、代数、流式清单 | M | 已完成（2026-12-04） |
| M4 | 差异引擎 | 扫描、哈希缓存、基线、监听 | L | 未开始 |
| M5 | 传输引擎 | 续传、原子写、校验、进度 | M | 未开始 |
| M6 | 同步模式 | 严格 / 宽松、冲突、回收站 | M | 未开始 |
| M7 | 桌面 UI | Slint 三平台构建与界面 | L | 未开始 |
| M8 | Android | 胶水层、前台服务、存储模型 | L | 未开始 |
| M9 | 发布准备 | 许可、打包、文档 | S | 未开始 |

> 规模为数量级估算（S ≈ 数天，M ≈ 1–2 周，L ≈ 数周），用于排序而非承诺。

## 二、里程碑

### M0 规格定稿（S）

**目标**：把设计文档变成可执行的规格，避免边写边改协议。

**交付**：协议消息表（请求 / 响应 / 事件）与 `proto_version`、能力位；差异状态机（四类差异 × 两模式 × 冲突三选项）；SQLite 七张表的 schema；清单条目结构与路径编码规则。

**退出标准**：两个空实现按规格完成一次握手与清单交换的桩测试。

**注意**：只定消息与状态，不定内部结构，避免规格过细拖慢节奏。

**证据（2026-12-03，已完成）**：

- 规格：`doc/Protocol.md`（消息表 / 版本与能力位 / 路径编码 / 分块上限 / 校验归属）、`doc/StateMachine.md`（分类 / 动作矩阵 / 冲突终局 / 会话状态机 / 不变量）、`doc/Database.md`（七张表 DDL 与事务边界）；
- 代码：`crates/proto`（16 条控制消息、`u32` 长度分帧、bincode 解码即校验的路径、能力位协商），未引入后续里程碑实现；
- 退出门槛：`cargo test -p localsync-proto --offline`，含 `tests/m0_stub_handshake_manifest.rs` 的 3 个桩用例（握手 + 清单流式交换 + 代数跳过、版本不兼容、必需能力缺失）与 39 个单元测试；
- 门禁：`doc/Dev.md` 第八节记录 fmt / clippy `-D warnings` / test / build 全绿。

### M1 协议与发现（M）

**目标**：两台设备在同一 WiFi 下自动发现并建立加密连接。

**交付**：quinn 建连（自签证书 + SPKI 固定）；mdns-sd 注册、发现、接口变化重注册；连接仲裁（设备 ID 小者为 client）；会话恢复（PSK，1-RTT）；手动 IP 兜底；双 CLI 联调工具。

**退出标准**：自动发现并在数秒内建连；断开后免手动重连；两端同时发起只保留一条连接。

**决策点**：目标网络 UDP 实测结果决定是否降级 TCP + TLS（此时传输层需抽成可替换接口）。

**进度（2026-12-03，进行中）**：

- 已完成：
  - `crates/identity`：Ed25519 自签证书、证书 SPKI 提取、设备 ID = BLAKE3(SPKI)；
  - `crates/transport`：单端口双栈端点、TLS 1.3 双向认证 + SPKI 固定、控制流对称握手、连接仲裁 `keep_connection`、重连退避 `Backoff`；
  - `crates/discovery`：`_localsync._udp.local.` 注册与浏览，TXT 只含协议版本 / 设备 ID 前缀 / 端口，TXT 不合规即拒绝，接口地址增删由 `DaemonEvent::IpAdd/IpDel` 观测并支持显式重注册；
  - `crates/cli`：`discover` / `serve` / `connect` 三个子命令，支持 mDNS 前缀发现与 `ip:port` 手动兜底，断线按指数退避自动重连；
- 已验证（本机双进程 + 127.0.0.1 真实 QUIC）：两端握手交换设备名与能力交集；期望 SPKI 不符时**建连即失败**；双方同时发起时两端各保留同一条连接；mDNS 前缀发现后建连；对端退出后自动重连；
- **局域网实测（2026-12-04，双向）**：
  - Windows → Debian：`connect --to <前缀>` 经 mDNS 自动发现并建连，对端名 `debian`，证书推导的完整设备 ID 与发现前缀一致，能力交集 `STREAMING_MANIFEST / MANIFEST_SKIP / DIRTY_HINTS`；
  - Debian → Windows：Windows 侧 `serve` 打印"入站握手成功"，证明 Windows 入站 UDP 与防火墙放行正常；
- **退出标准对照**：自动发现并在数秒内建连 ✅（双向）；断开后免手动重连 ✅（对端退出后打印断开并按退避重连）；两端同时发起只保留一条连接 ✅（`keep_connection` 单测 + 回环集成测试，判定只依赖设备 ID）；
- **收尾**：`transport` 公共 API 已去除 `quinn` 类型（自有 `Side`、`Session::wait_closed()`、错误变体内置原因字符串），引擎与 CLI 不再依赖 QUIC 具体实现。

**0-RTT early data 评估结论（2026-12-04）：v1 不启用。**

- early data 在服务端确认对端身份之前抵达，可被重放，只能承载幂等请求，且需要应用层去重窗口；
- 会话恢复（PSK）时服务端不再重新验证客户端证书，身份由票据背书，票据存储必须与信任库同等保护（M2 之后才有条件）；
- 局域网 RTT < 1 ms，收益是亚毫秒级；而当时每次拨号都新建 TLS 配置、每次运行都是临时身份（M2 已改为持久身份），连会话恢复本身都尚未启用；
- 因此顺序是：先在 M2 之后做会话恢复（PSK，1-RTT，省掉证书交换），确实出现高延迟弱网需求时再评估 early data，且只对只读消息启用。

### M2 配对与信任（S）

**目标**：首次配对可信，此后免打扰。

**交付**：短码由 `HKDF(TLS exporter ‖ 双方公钥)` 派生并在双端展示比对；未配对设备只能触发配对，限速并设冷却；私钥写入系统安全存储（Keystore / DPAPI / Secret Service）；信任库持久化。

**退出标准**：首次配对成功；重启后免配对；模拟中间人时双端短码不一致；错误短码触发限速。

**进度（2026-12-04，已完成）**：

- 交付落地：
  - `crates/proto`：只追加 tag 16 `PairConfirm { code_hash: Digest }`，`proto_version = 1` 不变；
  - `crates/pairing`：`derive_short_code`（HKDF-SHA256：exporter + 排序后的双方 SPKI，取 8 字节 `mod 10^6` → 6 位短码）、`ShortCode::to_digest`（BLAKE3 域分隔）、`AttemptGate`（连续 5 次失败进冷却，30 秒起指数增长、封顶 15 分钟，成功清零）；
  - `crates/identity`：`Identity::from_key_der` 从 PKCS#8 重建身份；`Debug` 隐藏私钥（`<redacted>`），修掉 M1 的密钥泄漏隐患；
  - `crates/platform`：数据目录（`LOCALSYNC_DATA_DIR` → `%LOCALAPPDATA%\LocalSync` / `XDG_DATA_HOME` / `~/.local/share/localsync`）、`IdentityStore`（Windows DPAPI 当前用户；Unix `0700` 目录 + `0600` 文件）、损坏密钥拒绝静默重建；
  - `crates/transport`：握手后控制流保持打开（`send_message` / `recv_message`）、`export_keying_material`、`SessionInfo.peer_public_key`、重复握手拒绝；
  - `crates/store`：`note_connection`（未配对设备先入库，刷新最近连接，不改写信任）、`pair_device`（同一事务写 `Trusted` + `paired_at`）；
  - `crates/cli`：`pair --to`（拨号）与 `pair`（等待入站）两种模式、短码展示 + 双端 y/N 确认、互发 `PairConfirm` 与 `Bye` 收尾；`serve` / `connect` 对未配对设备回 `Fault{Unauthorized}` + `Bye`；`--data-dir` 隔离测试实例。
- 退出标准证据（2026-12-04，本机双进程 + 127.0.0.1 真实 QUIC）：
  - 首次配对成功：`pair --wait`（ls-a）与 `pair --to 127.0.0.1:47001`（ls-b）双端显示同一短码 `127275`，两端都打印“配对成功”；一端取消时对端收到 `Fault{Aborted}`、不写信任库；
  - 重启后免配对：同一 `--data-dir` 重启设备 ID 不变（`4d6f0556…`），`connect` 直连 `serve` 打印“已连接：waiter”；
  - 信任闸门：未配对设备（ls-c）连接同一 `serve` 收到“设备尚未配对”，`serve` 侧打印“拒绝未配对设备 fbe53ae0…”；
  - 中间人短码不一致：单测 `different_exporter_yields_different_code`（两条独立 TLS 连接 → 不同 exporter → 不同短码）；
  - 错误短码限速：`AttemptGate` 单测覆盖阈值、冷却递增 / 封顶、冷却内不叠加、成功清零、按设备隔离；CLI 在 `PairConfirm` 不匹配时记失败并回 `Fault{Unauthorized}`；
  - 私钥落盘：Windows 上 `identity.key` 为 310 字节 DPAPI 密文（非 PKCS#8 明文），解保护后才能重建身份；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace` / `build --all-targets` 全绿；`cargo check -p localsync-platform --target x86_64-pc-windows-msvc` 通过。
- **已知限制**：Debian 私钥目前是 `0700` 目录 + `0600` 文件，尚未接入 Secret Service（见第七节风险）。

### M3 映射与清单（M）

**目标**：映射双端一致，清单可交换。

**交付**：映射创建与删除、双端镜像（创建端拥有 `mapping_id` 与模式；对端存“待接受”，接受时选择本地目录并同时建立反向授权）；授权与映射分离、撤销后降级显示；删除映射同事务撤销本端授权；完整列表对账 + 连续两次缺失护栏；目录代数 + 清单摘要；清单流式分块（512 条 / 1 MiB）带背压，接收侧写临时表。清单内容由 `engine::ManifestSource` 提供：M3 用测试夹具 / 显式快照，真实目录扫描、哈希缓存与代数推进归 M4。

**退出标准**：一端建映射，另一端出现待接受项；接受后可双向拉取；一端删除映射，另一端在连续两次完整列表后删除镜像且本端授权已被撤销；10 万文件清单交换内存平稳（夹具快照）；代数未变时跳过清单交换（夹具快照）。

**边界**：M3 不实现目录扫描、哈希计算与代数自动递增；`ManifestSource` 在 M4 由 `fs` 的扫描结果实现，`engine` 只负责编排、校验与临时表落盘。非创建端不能单方删除或拒绝映射（镜像语义），要停止同步须由创建端删除；本地“忽略”能力如需再做，单独立项。

**进度（2026-12-04，已完成）**：

- 交付落地：
  - `crates/store`：schema v2 迁移（`origin` / `accepted` / `missing_listings`）；`create_mapping` / `accept_mapping` / `delete_mapping` / `revoke_mapping_grant` 与 `apply_listing` 按文档事务边界实现；重复本地根拒绝、列表重复 ID / 本端映射拒绝、待接受缺失即时删除、连续两次缺失删除并撤销授权；
  - `crates/engine`：`ManifestSource` + M3 夹具；`reconcile` / `serve` / `fetch_manifest`；流式接收与磁盘临时暂存（`Connection::open("")`，`(seq, ord)` 主键，不按 `path_key` 折叠）；`MANIFEST_SKIP` 只在本进程真正收到过完整清单后启用，避免拿列表摘要跳过导致内容缺失；
  - `crates/platform`：`encode_path` / `decode_path` 无损路径字节编解码；
  - `crates/cli`：`mapping list/create/accept/revoke/delete`；`serve` / `connect --fetch` 接入对账与清单交换；`--fixture-entries` / `--fixture-generation` 提供 M3 夹具；
  - `doc/Database.md` 路径编码说明、`doc/Protocol.md` 摘要边界说明已同步。
- 退出门槛证据：
  - 一端建映射、另一端待接受：`listing_reconciliation_adds_pending_and_accepts`；双进程实测 `mapping create` → `connect --once` → `mapping list` 显示待接受；
  - 接受后可双向拉取：`both_directions_can_pull_from_accepted_mapping`；双进程 A `serve --fixture-entries 10 --fixture-generation 7`，B `connect --fetch` 打印 `10 条 / 55 字节 / 代数 7 / 摘要 b3b201b5`；
  - 删除后连续两次列表删除镜像并撤销本端授权：`accepted_mirror_survives_one_miss_and_is_deleted_on_second`；双进程 A `mapping delete` 后，B 第一次 `connect --once` 保留映射，第二次后列表为空；
  - 10 万条清单交换：`hundred_thousand_entries_stream_through_staging` 回环通过；暂存落盘，Rust 侧只保留计数。**证据边界**：未做分配器峰值断言，“内存平稳”依据是暂存介质与 100k 回环，不是数值测量；
  - 代数未变跳过：`fetch_manifest_streams_and_second_fetch_skips`（首次 `Received`，第二次 `NotModified`）；
  - 授权降级：`revoking_grant_degrades_listing_without_deleting_mapping`；列表携带 `GrantRevoked`，对账结果统计 `revoked`。
- 门禁：fmt / clippy `-D warnings` / `test --workspace` / `build --all-targets` 全绿；`store` 27 个测试、`engine` 7 个单测 + 6 个集成测试。
- 已知边界：
  - M3 不扫描目录、不计算文件哈希、不做差异分类与文件传输；
  - 清单摘要由夹具提供，接收侧重算规范摘要随 M4 的 `fs` 接入；
  - 远端 `GrantRevoked` 在当轮列表中体现并在对账结果计数，但 schema 无远端状态列，不跨会话持久化；本端授权撤销用 `grants.revoked_at` 持久化；
  - 远端清单内容接收后即随会话暂存丢弃，M4 的 `diff` 需要时由 `fs` / 基线重新获取；
  - 本地根去重目前只按字节精确比较，未做 Windows 大小写折叠 / 嵌套重叠校验，M4 扫描前必须补齐；
  - M3 CLI 一次只发起一个方向的清单拉取；两端同时拉取的全双工调度归 M6 会话执行。

### M4 差异引擎（L，最高风险）

**目标**：差异判定零误判——误判等于误删文件。

**交付**：全量扫描 + BLAKE3 哈希缓存；三级判定（快速判等 → 哈希 → 基线）；基线表；文件监听 + 脏文件增量重哈希；兜底全扫；模型对照测试与收敛性测试。

**退出标准**：随机文件系统操作序列与参考模型逐项一致；重复同步零变更；监听漏报能被兜底全扫纠正。

**纪律**：本阶段不接 UI，只用 CLI 与测试夹具；未通过不进入 M5。

### M5 传输引擎（M）

**目标**：大文件可靠、可恢复、不写坏。

**交付**：断点续传（流内 offset 协商）；跨平台原子替换（Windows 用 `ReplaceFileW` / `MoveFileExW`）；mtime 保留；进度事件；拉取侧七条输入校验；落盘前哈希校验。

**退出标准**：1 GB 文件中断多次后内容完整；强制杀进程后无半文件；路径穿越与保留名 fuzz 全部拒绝。

### M6 同步模式（M）

**目标**：两种模式语义正确，删除可恢复。

**交付**：严格模式执行（删除 + 回收站 + 阈值确认 + 方向互斥）；宽松模式执行（只增不删）；冲突三选项与终局；同步后一致性校验。

**退出标准**：模式 × 差异矩阵全绿；严格模式校验差异为零；宽松模式仅本地项不计入差异；回收站可撤销。

### M7 桌面 UI（L）

**目标**：不看日志完成一次完整同步。

**交付**：Slint 三平台构建（先 Windows + Debian）；设备列表与配对；映射管理与授权；渐进式差异视图；同步进度；冲突处理；回收站与撤销。

**退出标准**：真实目录完成一次同步，冲突与删除均可在界面内处理完毕。

### M8 Android（L）

**目标**：真机与桌面互通。

**交付**：Kotlin 胶水（≤10 个接口，只传控制信息）；前台服务与通知；权限申请（全文件权限）；存储模型落地（`MANAGE_EXTERNAL_STORAGE`）；`MulticastLock`、Wi-Fi 绑定；媒体库刷新；会话日志导出。

**退出标准**：真机与桌面完成一次双向同步；国产 ROM 上可自助排障。

### M9 发布准备（S）

**目标**：可安装、合规、可支持。

**交付**：Slint 许可选定；MSI / deb / APK 打包与签名；Windows 防火墙规则预置；用户文档与排障引导。

**退出标准**：三端安装包可装可跑，许可合规。

## 三、并行轨道

### T1 Android 前置验证（M0 起，约 1 周）

Rust 构建链（cargo-ndk、NDK r27+、16 KB 页面对齐）；Slint 最小应用上真机；中文 IME、通知交互；全文件权限下的 `FileObserver` 事件可靠性与 watch 上限；fuse 层 mtime 精度与 `utimensat` 是否生效（决定能否保留源文件修改时间）。

**不在 T1 范围**：SAF —— 存储模型已定为全文件权限且不上架 Google Play（见第六节决策节点），SAF 只在将来要 Play 渠道时单独立项。

**工具链就绪（2026-12-04）**：SDK `platforms;android-35` + `build-tools;35.0.0` + `platform-tools` + `ndk;27.3.13750724`（r27d）、`cargo-ndk 4.1.2`、三个 Android target 均已装好；`cargo ndk -t arm64-v8a -t armeabi-v7a --platform 30 build -p localsync-cli` 已产出可执行 ELF（见 `doc/Dev.md`）。**最低 API 30**（`getifaddrs` 与全文件权限均自 Android 11 起）。

**待做**：真机验证 Slint 最小应用、中文 IME、通知交互、`FileObserver` 事件可靠性、fuse 层 mtime 精度与 `utimensat`、16 KB 页面对齐。

**产出**：UI 方案结论。不阻塞 M1–M6，但必须早于 M7 定案；若 Slint 不可行，仅 Android UI 层降级 Compose，核心与胶水边界不变。

### T2 测试基建（M1 起，持续）

双引擎进程内夹具（临时目录 + 可控时钟 + 故障注入）；模型对照器；崩溃注入点清单；恶意清单 fuzz corpus。

## 四、发布门槛

| 版本 | 包含 | 门槛 |
|---|---|---|
| v0.1 | M0–M6 | 双 CLI 完成一次严格同步且校验一致 |
| v0.2 | + M7 | 桌面端完成一次真实目录同步 |
| v1.0 | + M8、M9 | 三端互通；Android 真机同步通过；许可选定 |

## 五、范围守卫（本期不做）

- 自动 / 后台同步、常驻守护
- 云端中转、NAT 穿透
- Google Play 上架（v1 仅自签名 APK / F-Droid）
- SAF 存储后端（仅在需要 Play 渠道时单独立项）
- 分块增量传输（rsync 式，二期）
- USN 日志加速（二期）
- 重命名识别（二期，`file_id` 已预留）
- 多版本历史（仅回收站）
- 权限位与扩展属性同步
- iOS / macOS

## 六、决策节点

| 决策 | 截止 | 影响 |
|---|---|---|
| Android 存储模型 | 已定（2026-12-03）：全文件权限 `MANAGE_EXTERNAL_STORAGE`，不上架 Google Play | 功能范围与分发渠道 |
| UDP 实测是否可用 | 已定（2026-12-04）：Windows ↔ Debian 经 mDNS 发现后 QUIC 建连成功，UDP 可用，**不降级** TCP + TLS | 传输层是否降级 TCP + TLS |
| Slint IME / SAF 验证结论 | T1 结束 | M7 / M8 的 UI 方案 |
| 默认同步模式 | M6 结束 | 用户首启体验 |
| Slint 许可 | M7 前 | 发布合规 |

## 七、风险与缓冲

- **v1 只支持 IPv4 局域网**：发现层过滤 IPv6（端点绑定 IPv4 通配地址，link-local 无 scope id 不可拨号）；IPv6-only 网络不支持，二期再评估；
- **Debian 私钥保护**：当前仅 `0700` 目录 + `0600` 文件，未接 Secret Service；接入前不得对外宣称“系统级安全存储”，M7 前必须定案；
- **映射删除的推断风险**：创建端数据库回滚会让对端在连续两次完整列表后删除镜像映射（基线可重建，不涉及文件删除）；若真实环境出现误删事故，再改为显式墓碑消息；
- 关键路径上最可能失控的是 **M4（差异引擎）** 与 **M8（Android）**，各自预留独立缓冲；
- **M4 未通过不进入 M5**：差异引擎的错误会污染传输与 UI 的判断；
- **T1 失败不阻塞引擎期**，但必须早于 M7 决定 UI 方案；
- 每个里程碑的退出标准即验收标准，不达标不进入下一里程碑，避免问题后移。
