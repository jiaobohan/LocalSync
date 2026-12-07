# 项目路标

## 一、总览

三个交付层次：

- **v0.1 引擎可用**（M0–M6）：纯命令行，两端可完成一次正确的严格 / 宽松同步；
- **v0.2 桌面可用**（M7）：Slint 桌面 UI 接入；
- **v1.0 三端可用**（M8–M9）：Android 适配完成，发布就绪。

关键路径：M0 → M1 → M2 → M3 → M4 → M5 → M6 → M7 → M8 → M9
并行轨道：T1 Android 前置验证（M0 起）、T2 测试基建（M1 起，已完成 2026-12-06）

| 里程碑 | 主题 | 关键交付 | 规模（参考） | 状态 |
|---|---|---|---|---|
| M0 | 规格定稿 | 协议消息表、状态机、DB schema | S | 已完成（2026-12-03） |
| M1 | 协议与发现 | quinn 建连、mDNS 发现、仲裁 | M | 已完成（2026-12-04） |
| M2 | 配对与信任 | 短码配对、安全存储、信任库 | S | 已完成（2026-12-04） |
| M3 | 映射与清单 | 映射镜像、代数、流式清单 | M | 已完成（2026-12-04） |
| M4 | 差异引擎 | 扫描、哈希缓存、基线、监听 | L | 已完成（2026-12-04） |
| M5 | 传输引擎 | 续传、原子写、校验、进度 | M | 已完成（2026-12-04） |
| M6 | 同步模式 | 严格 / 宽松、冲突、回收站 | M | 已完成（2026-12-04） |
| M7 | 桌面 UI | Slint 三平台构建与界面 | L | 进行中（2026-12-04） |
| M8 | Android | 胶水层、前台服务、存储模型 | L | 进行中（2026-12-06 起；M8a 构建与界面骨架） |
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
  - `crates/platform`：数据目录（`LOCALSYNC_DATA_DIR` 或平台默认数据目录）、`IdentityStore`（Windows DPAPI 当前用户；Unix `0700` 目录 + `0600` 文件）、损坏密钥拒绝静默重建；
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
- **已知限制（M2 当时）**：Debian 私钥是 `0700` 目录 + `0600` 文件。已于 2026-12-04 接入 Secret Service（见 M7b 前置定案与 `doc/Dev.md` 第十六节）。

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

**进度（2026-12-04，已完成）**：

- 交付落地：
  - `crates/fs`：全量扫描（根下 `.localsync/` 排除、符号链接不跟随、路径经 `platform` 无损编码）、BLAKE3 哈希（1 MiB 分块、按 CPU 并行、文件在哈希期间变化则重试）、`hash_cache` 判定（`size` + `mtime_ns` 完全一致才命中）、规范清单摘要（`proto::encode_canonical_entry` + `fs::ManifestDigest`）、折叠碰撞检测与剔除；
  - `crates/diff`：`classify` / `attribute` / `plan` 与 `plan_mapping`（合并两侧、跨侧折叠碰撞、稳定排序：创建目录 → 拉取 → 删除文件 → 删除目录 → 无副作用）；
  - `crates/platform`：`path_style()`、根路径归一化键与嵌套重叠判定、mtime 容差（FAT 2 秒 / 其余 1 秒）、相对路径无损编解码、文件监听（Linux / Android `inotify`，Windows overlapped `ReadDirectoryChangesW`，不可用时降级全扫）；
  - `crates/store`：`hash_cache` 批量 upsert / 修剪、`sync_state` 基线读写与待定标记、`set_local_manifest`（代数与摘要同一条语句）；
  - `crates/engine`：`LocalManifestSource` 快照、`refresh_local`（扫描 → 缓存写回 → 代数推进 → 发布）、清单服务前强制刷新、接收侧按规范序列重算摘要、`baselines` / `plan`、监听启停与 `refresh_dirty`、本地根归一化去重与嵌套预检；
  - `crates/proto`：清单规范编码与域分隔串（只增不改，`proto_version` 不变）；`PathKey::from_bytes` 供持久化键还原；
  - `crates/cli`：`--scan` 让 `serve` / `connect` 使用真实目录扫描，`mapping scan <id> [--force]` 打印条目 / 代数 / 摘要 / 缓存统计，`mapping list` 增加本机摘要与待定计数。
- 退出门槛证据：
  - 随机操作序列与参考模型逐项一致：`engine/tests/m4_model.rs::random_operations_match_reference_model_and_converge`（8 个种子 × 24 步，含双方同时改、删除文件 / 目录；每一步同步前逐路径比对分类，独立参考实现见测试文件）；类型变化另有 `type_change_is_a_conflict_and_resolves_with_keep_remote`；
  - 重复同步零变更：同一测试在每个种子末尾断言第二轮 `effects() == 0` 且无冲突；`loose_sync_does_not_delete_and_converges_to_union` 断言宽松模式 `trashes == 0`、仅本地项保留、第二轮零动作；
  - 监听漏报能被兜底全扫纠正：`m4_scanning.rs::watcher_reports_dirty_paths_and_full_scan_is_the_floor`（先在不消费事件的情况下全扫并断言摘要变化，再验证事件到达与 `refresh_dirty`）；
  - 判定用例矩阵 14 行：`diff/tests/matrix.rs`（严格 / 宽松两列 + 冲突三选项终局）；
  - 折叠碰撞：`diff` 单测（同侧 / 跨侧 / 敏感与不敏感风格）、`fs` 集成测试（大小写敏感文件系统上 `A.txt` / `a.txt` 整键剔除）；
  - 真实目录清单交换：`m4_scanning.rs::manifest_over_quic_comes_from_real_scan`（双端真实 QUIC，服务端扫描真实目录，接收侧重算摘要并与发送端一致；排除区不计入）；
  - 扫描失败拒绝服务：`incomplete_scan_refuses_to_serve_manifest`（根目录消失 → `Fault{Internal}`，不发空清单）；
  - 代数与缓存：`generation_advances_only_when_content_changes`（内容不变代数不动、哈希复用；内容变化代数 +1、重算 1 个文件）、`newly_created_file_advances_generation`；
  - 根路径预检：`nested_and_duplicate_roots_are_rejected`（子目录、同目录、跨设备重叠均拒绝，兄弟目录允许）。
- 门禁：`cargo fmt --check` / `clippy --workspace --all-targets -D warnings` / `test --workspace` / `build --workspace --all-targets` 全绿；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-platform -p localsync-fs` 通过。
- 已知边界：
  - **哈希缓存命中要求 `size` 与 `mtime_ns` 完全一致**（`doc/Database.md` 第 4 表）。mtime 容差（FAT 2 秒 / 其余 1 秒）保留给 M5/M6 的跨设备 mtime 比较与保留，不参与本地缓存命中——同大小且 mtime 接近的改写必须重算，否则会把变化漏判成一致；
  - 目录遍历每次刷新仍是全量（v1），"增量"体现在重哈希只发生在变化文件；按子树的增量遍历留待性能需要时再做，兜底全扫因此与正常路径同源；
  - 扫描不完整（不可读目录 / 文件、无法表示的路径）时**两种模式都拒绝发布清单与生成计划**，比 `doc/Design.md` 允许宽松模式继续更保守；已记录为待 M6 复核；
  - 类型变化（文件 ↔ 目录）在 `diff` 里一律 `Conflict`，执行器先移除旧类型的行为属于 M6，M4 只用测试执行器模拟；
  - 拉取落盘、`sync_state` 写入、回收站与回收站索引是 M5/M6；M4 已提供 `store` 接口与 `diff` 计划；
  - 远端清单仍随会话丢弃（M3 边界未变）；M4 的 `Engine::plan` 接受调用方传入的远端条目，M6 负责从暂存表取出；
  - 文件监听：Linux / Android 为 inotify（后台线程 50ms 轮询，非阻塞 fd），Windows 为 overlapped `ReadDirectoryChangesW`（`CancelIoEx` 停止）；队列溢出、watch 上限、目录不可读都靠全扫兜底；未实现 macOS。

### M5 传输引擎（M）

**目标**：大文件可靠、可恢复、不写坏。

**交付**：断点续传（流内 offset 协商）；跨平台原子替换（Windows 用 `ReplaceFileW` / `MoveFileExW`）；mtime 保留；进度事件；拉取侧七条输入校验；落盘前哈希校验。

**退出标准**：1 GB 文件中断多次后内容完整；强制杀进程后无半文件；路径穿越与保留名 fuzz 全部拒绝。

**进度（2026-12-04，已完成）**：

- 交付落地：
  - `crates/proto`：数据面帧常量与编解码（`u32` 大端、单帧 1 MiB、零长度与超限拒绝）；
  - `crates/transport`：`DataStream`，每文件一条双向流，帧读写、FIN、帧边界 EOF 与截断检测；
  - `crates/platform`：`atomic_replace`（Unix `rename`；Windows `ReplaceFileW`，失败退回 `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)`）、`set_mtime`、`available_space`（`statvfs` / `GetDiskFreeSpaceExW`）；
  - `crates/fs`：`PullTarget` 路径校验与父目录链、`FileSink` 临时文件 / 续传前缀重哈希 / 落盘前 BLAKE3 / 原子替换 / mtime、过期临时文件清理、`file_stamp`；
  - `crates/store`：`sync_log` 开始 / 计数 / 终局 / 启动补记，`commit_pull` 把基线 upsert 与日志计数放进同一事务；
  - `crates/engine`：`pull_file` / `pull_mapping` / `serve_file`，`FileOpen/Accept/Done/Abort` 编排、续传协商、剩余空间检查、进度回调；成功拉取写基线，源端按快照与文件戳拒绝已变化文件；
  - `crates/cli`：`pull` 子命令、`RESUME_OFFSET` 能力位、启动时把进行中会话补记为 `interrupted`。
- 退出门槛证据：
  - 1 GB 中断多次：`one_gib_interrupted_twice_then_completes` 在 64 MiB / 128 MiB 两次断开，第三次从临时文件续传至 1 GiB，`cmp` 与源文件一致；自动化用时 8.5s；
  - 强制杀进程：双进程 CLI 实测，传输约 223 MiB 时 `kill -9` 拉取端 → 目标路径不存在，临时文件 225 MiB 保留 → 重启 `pull` 从该长度续传，`cmp` 通过；下次启动把上次 `sync_log` 补记为 `3 / interrupted`；
  - 路径穿越与保留名：2000 条伪随机路径 + 结构非法路径 + 符号链接父目录 + Windows 保留名 / ADS / 尾随点 + 根级 `.localsync/`，全部拒绝或落在映射根内，无一逃逸；
  - 数据面：帧顺序、1 MiB 帧、独立流、零长度 / 超限拒绝；
  - 原子落盘：目标存在 / 不存在、哈希不符删除临时文件且保留旧目标、mtime 往返、续传前缀重哈希；
  - 端到端：新增文件 / 空文件 / 目录 / mtime / 基线正确，第二轮零拉取；断线后目标无半文件、临时文件保留并续传成功。
- 门禁：`cargo fmt --check` / `clippy --workspace --all-targets -D warnings` / `test --workspace`（240 passed / 1 ignored）/ `build --all-targets` 全绿。
- 已知边界：
  - M5 只执行安全的 `Pull`（源端有、本机无）；覆盖、严格删除、冲突三选项需要回收站，归 M6，CLI 打印 `deferred_*` / `pending`，不静默覆盖；
  - 文件传输串行执行（单文件一条流）；任务队列与有限并发归 M6 会话调度；
  - `pull_mapping` 在暂存校验后把条目一次性交给 `diff`（M6 改按批从暂存表取）；
  - 临时文件固定放在 `.localsync/tmp`，与目标跨卷时替换失败（目标保持旧内容、临时文件保留）；
  - 目录条目不保留 mtime，只保证文件 mtime；
  - 真实强杀是手工 CLI 验收，自动化测试用断开连接模拟同一磁盘状态。

### M6 同步模式（M）

**目标**：两种模式语义正确，删除可恢复。

**交付**：严格模式执行（删除 + 回收站 + 阈值确认 + 方向互斥）；宽松模式执行（只增不删）；冲突三选项与终局；同步后一致性校验。

**退出标准**：模式 × 差异矩阵全绿；严格模式校验差异为零；宽松模式仅本地项不计入差异；回收站可撤销。

**进度（2026-12-04，已完成）**：

- 交付落地：
  - `crates/fs`：`trash` 模块（`.localsync/trash/<时间戳>[-序号>/<相对路径>` 移动、冲突归档、恢复、过期清理、符号链接 / 排除区拒绝）；
  - `crates/store`：`trash_index` 读写（移动成功后写索引、删旧基线、`sync_log.deleted_items + 1` 同事务）、待定基线 upsert、待定键查询、过期行、严格同步成功判据；
  - `crates/diff`：`Baseline.pending` 让待定项继续按冲突处理；删除目录按深度倒序排序；
  - `crates/engine`：`sync_mapping` 会话执行（严格 / 宽松、覆盖前入回收站、`KeepBoth` 归档、类型变化、`KeepLocal` / 未决策冲突落待定）、G2 方向租约、G3 首次 / 100 条 / 10% 确认、G1 全扫前提、同步后重扫 + 重取源端清单校验、终局三态与 `sync_log` 计数；
  - `crates/cli`：`pull --conflict` / `--yes`、严格模式展示待删清单并确认、`Busy` 自动退让为服务模式、`trash list` / `trash restore`。
- 退出门槛证据（`crates/engine/tests/m6_modes.rs`，18 个用例）：
  - 模式 × 差异：`strict_sync_trashes_local_only_and_verifies_zero`、`loose_sync_never_deletes_and_ignores_local_only_in_verify`、`overwrite_trashes_the_old_version_first`、`local_single_side_change_is_overwritten_and_trashed`、`strict_sync_trashes_nested_local_only_entries_files_first`；
  - 严格模式校验差异为零：上述严格用例均断言 `terminal == Consistent && verify_diff == 0`；
  - 宽松模式仅本地项不计入差异：`loose_sync_never_deletes_and_ignores_local_only_in_verify`（`retained_local == 1`、`verify_diff == 0`）；
  - 回收站可撤销：`trash_can_be_restored_with_original_content`（原内容恢复、标记 `restored_at`）、`expired_trash_is_cleaned_on_next_sync`（30 天到期先删文件后删索引）；
  - 冲突三选项：`conflict_keep_remote_trashes_local_and_converges`、`conflict_keep_both_archives_local_version`、`conflict_keep_local_is_pending_and_never_overwritten`、`unresolved_conflict_is_pending_and_not_overwritten`；
  - G2 方向互斥：`simultaneous_strict_sync_keeps_only_the_smaller_device_direction`（两端同时发起，小设备 ID 保留方向，败方退让并继续服务，文件状态证明只有一方执行）；
  - G3：`first_strict_sync_confirms_direction_even_without_deletions`、`g3_cancel_aborts_before_any_write`、`g3_thresholds_use_first_sync_and_deletion_counts`（101 条触发；首次即使 0 删除也确认）；
  - 类型变化：`type_change_keep_remote_replaces_file_with_directory`、`type_change_keep_remote_trashes_directory_before_writing_file`、`type_change_keep_local_leaves_the_directory_pending`；
  - 汇总：`cargo test --workspace --offline` 通过（270 passed / 0 failed / 1 ignored；M6 新增 18 个集成用例、`fs` 6 个回收站单测、`store` 4 个索引单测）。
- 门禁：`cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets --offline -- -D warnings` / `cargo test --workspace --offline` / `cargo build --workspace --all-targets --offline` 全绿；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-platform -p localsync-fs` 通过（见 `doc/Dev.md` 第十三节）。
- 已知边界：
  - **G2 未新增协议消息**：严格会话在进程内持有映射租约；收到反向 `ManifestOpen` / `FileOpen` 时按阶段与设备 ID 仲裁，执行阶段一律回 `Busy`。同时发起由 `m6_modes` 的引擎级测试覆盖；CLI 的 `pull` 不 accept 入站连接，两个 `pull` 进程不能直接互连，CLI 的 `Busy` 退让分支为后续全双工会话预留；
  - **待定语义**：`KeepLocal` / 未决策冲突写 `sync_state.status = 1`，分类时 `Baseline.pending` 一律按 `Different(Both)`，直到重新选择并成功拉取 / 归档；目录没有哈希，用全零摘要占位（不参与判定）；待定项不计入 `verify_diff`；
  - **校验终局**：`verify_diff > 0` 记为 `Failed / verify_diff=N`（`doc/StateMachine.md` 第六节“校验不过 → Failed”）；mtime 不参与差异计数；
  - **类型变化**：文件 ↔ 目录按 `Conflict` 处理；`KeepRemote` / `KeepBoth` 先按用户选择移走旧类型再落新类型，宽松模式的目录→文件同样会整体入回收站 / conflicts（显式选择，不是静默删除）；
  - **回收站路径**：数据库存平台编码的**相对路径**（Unix 原始字节 / Windows UTF-16LE），由 `platform` 解码；没有独立编码列，恢复时按平台原生路径还原；
  - **清理范围**：过期清理由索引行驱动；没有索引行的 `.localsync/trash` 孤儿文件不自动清扫；
  - `pull_mapping` 保留为 M5 兼容入口，**跳过 G3**；CLI 必须使用 `sync_mapping`；
  - 文件传输仍串行；`sync_mapping` 在清单接收完成后一次性把条目交给 `diff`，按批从暂存表取仍是后续性能项；
  - 同一数据目录仍不支持并发 CLI 进程；`sync_log.status = 0 → 3 / interrupted` 仍在每次打开数据库时执行。

### M7 桌面 UI（L）

**目标**：不看日志完成一次完整同步。

**交付**：Slint 三平台构建（先 Windows + Debian）；设备列表与配对；映射管理与授权；渐进式差异视图；同步进度；冲突处理；回收站与撤销。

**退出标准**：真实目录完成一次同步，冲突与删除均可在界面内处理完毕。

**切片**（顺序即依赖）：

| 切片 | 内容 | 前置 | 状态 |
|---|---|---|---|
| M7a | 引擎用户面：预演 / 执行拆分、命令 / 事件通道、会话宿主 | — | 已完成（2026-12-04） |
| M7b | `crates/ui` Slint 骨架，Windows + Debian 构建跑通 | M7a | 已完成（2026-12-05；Windows 真实 150% DPI、深色标题栏转入 M7f） |
| M7c | 设备列表、发现、配对与信任展示 | M7b | 进行中（自动化门禁通过；待视觉验收，双机 GUI 验收并入 M7e） |
| M7d | 映射管理 / 授权、差异预演视图、同步进度 | M7c | 进行中（自动化门禁通过；待系统内视觉与双机验收，并入 M7e） |
| M7e | 冲突三选项、严格删除确认、回收站撤销、真实双机验收 | M7d | 进行中（本机 A+B 验收与 S9 缺陷修复通过；Debian 双机完整重跑待执行） |
| M7f | 视觉与交互打磨：主题、状态设计、中文排版、高 DPI、深色模式 | M7e | 进行中（2026-12-06；实现与 Windows 本机部分验证通过，Debian 视觉轮待执行） |

**M7a 边界**：命令 / 事件通道的契约写在 `doc/Design.md` 第五节；会话状态机新增 `Prepared`（`doc/StateMachine.md` 第六节）。宿主负责独占引擎、发现、端点、连接与会话状态，CLI 与 UI 都只发命令收事件，不再各自持有会话。M7a 不引入 Slint 依赖，用无界面集成测试驱动完整会话。

**进度（2026-12-04，M7a 已完成）**：

- 契约：`doc/Design.md` 第五节补命令 / 事件边界与确认往返；`doc/StateMachine.md` 第六节把 `Plan` 之后拆为 `Prepared`，确认与冲突选择改成事件 / 命令往返。
- 代码：
  - 预演 / 执行拆分：`Engine::prepare_sync`（全扫 → 取清单 → 计划，零用户数据写入）与 `Engine::execute_sync`（按预演快照 + 用户选择执行 + 校验）；`cancel_sync` 释放严格方向；`sync_mapping` 保留为 CLI 兼容入口（Prepare → 同步确认回调 → Execute）；`restore_trash` 收敛回收站撤销，CLI 与宿主共用。
  - 用户面宿主 `engine::host`：`HostHandle` + `HostCommand` + `HostEvent`，线程内独占身份、Store、端点、mDNS、会话与预演结果；覆盖连接、配对（短码事件 + 确认命令）、对账、映射增删 / 授权、预演、执行、进度、回收站列表 / 撤销；信任闸门与拒绝逻辑与 CLI 一致。
- 证据：
  - `crates/engine/tests/m7_preview.rs`（3 个用例）：预演不写用户数据与回收站；取消释放严格租约后可重新预演；执行时传入的冲突选择生效；宽松模式不删除；第二轮预演不确认、执行零动作。
  - `crates/engine/tests/m7_host.rs`（3 个用例）：两个宿主经命令 / 事件通道完成配对（两端短码一致）、映射创建 / 对账 / 接受、预演、执行与断开；未配对设备被拒绝；严格删除后可列出回收站并撤销恢复。
  - 门禁：`cargo fmt --check` / `clippy --workspace --all-targets -D warnings` / `test --workspace`（283 passed / 0 failed / 1 ignored）/ `build --all-targets` 全绿，记录见 `doc/Dev.md` 第十五节；M6 的 18 个模式用例保持全绿。
- 已知边界：同一时刻只处理一条会话；出站连接期间不服务对端反向请求（与 CLI `pull` 一致）；宿主不内置自动重连；入站服务期间不处理 UI 命令；进度事件逐条转发、由 UI 合并；严格删除确认以 `Preview.confirmation` + 显式 `Execute` 为准，宿主不二次弹窗。

**M7b 前置定案（2026-12-04）**：

- Slint 许可：**GPLv3**。仓库添加 `LICENSE`（GNU GPL v3）与 `license = "GPL-3.0-only"`；`slint` 依赖在 M7b 按 GPLv3 引入。
- Debian 私钥保护：**Secret Service**。Linux 桌面走登录钥匙环（静态加密）；没有可用钥匙环时回退 `0700` + `0600` 并由调用方告警，保护级别通过 `IdentityStore::protection()` / `HostEvent::Ready.key_protection` 暴露。
- 实现与证据见 `doc/Dev.md` 第十六节。

**进度（2026-12-04，M7b 进行中）**：

- `crates/ui`：Slint 骨架，显示设备 ID、监听地址、私钥保护级别、发现列表与状态行；通过 `HostHandle` 命令 / 事件通道启动宿主，100ms 定时器非阻塞取事件，退出时停止 mDNS / 端点并等待宿主线程收尾。
- 依赖：`slint = "=1.18.1"`（`backend-winit` + `renderer-software`，与 T1 真机验证版本一致），workspace MSRV 由 1.85 上调到 1.92。
- 证据：`cargo build -p localsync-ui` / `cargo test -p localsync-ui`（3 个用例）通过；`LOCALSYNC_DATA_DIR=<临时目录> localsync-ui.exe` 运行 6 秒无 panic；全量门禁 286 passed / 0 failed / 1 ignored，见 `doc/Dev.md` 第十七节。
- 当时待完成：Windows 人工视觉验收；Debian 原生构建与视觉验收已于 2026-12-05 完成，见下。

**进度（2026-12-05，M7b Debian 构建与视觉验收）**：

- Debian 13 原生构建 `cargo build -p localsync-ui --offline` 通过（`target/debug/localsync-ui`），Slint 1.18.1 winit 后端在 Wayland / X11 均可启动；
- 视觉验收覆盖空态、发现态（1–2 台设备）、100% / 200%、X11 / Wayland、深色模式、640×420 最小窗口、tooltip、Tab / Enter / Esc 与标题栏关闭；
- 验收中修复：窗口被 `width` / `height` 锁定为固定尺寸；元信息行溢出；发现卡片撑满整页；`Mappings` 事件覆盖状态行；硬编码颜色在深色模式下对比度不足；界面残留内部里程碑字样。常规颜色改用 `Palette`（错误红按深浅色单独取值），设备 ID 缩短并提供完整 tooltip；
- 证据：全量门禁通过（Debian 286 / Windows 289，0 failed / 1 ignored）；UI 单测 5 个；截图与逐项记录见 `doc/Dev.md` 第十七节；
- Windows（2026-12-05，部分）：构建与 289 个测试通过；100% 空态 / 发现态、640×420、最大化、中文、字体回退、深色客户端、Tab / Enter / Esc、窗口关闭均通过；
- 收尾（2026-12-05）：骨架范围确认为完成；Windows 真实系统 150% DPI 与深色原生标题栏不再阻塞 M7b，转入 M7f 统一验收。

**进度（2026-12-05，M7c 实现与自动化门禁通过）**：

- 契约：新增 `HostEvent::Trusted(Vec<TrustedDeviceView>)`，在宿主启动、配对成功与会话建立后下发，带完整 `DeviceId`、展示名、配对时间、最近连接时间与地址；不新增协议消息，发现列表仍只有 8 字节前缀，界面按前缀标注「已配对」。事件说明已补入 `doc/Design.md` 第五节。
- UI：发现卡片显示信任徽标与「配对 / 连接」动作；「等待对端配对…」入口；配对浮层显示按 3 + 3 分组的 6 位短码，确认 / 取消后按钮进入进行中状态；右侧「已配对设备」列表显示短 ID、配对与最近连接时间；连接后出现会话条与「断开」；配对期间发现事件不覆盖短码状态行；等待模式失败后保留浮层继续等待。
- 证据：
  - `crates/engine/tests/m7_host.rs` 新增 `trusted_devices_are_reported_at_startup_and_after_pairing`：启动时双端信任列表为空，配对后各收到一条含完整对端 ID、名称与配对时间的记录；
  - `crates/ui` 11 个单测：无头 Slint 后端真实创建组件，按 `Ready → Peers → PairCode → Paired → Trusted → Connected → Disconnected` 顺序断言浮层、短码分组、状态行保护、信任徽标与连接条；等待模式失败保留浮层 / 取消关闭、前缀匹配、相对时间边界、标签全分支；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（296 passed / 0 failed / 2 ignored）/ `build --all-targets` 全绿，记录见 `doc/Dev.md` 第十九节；
  - 无头软件渲染布局截图：900×600 空态 / 发现态 / 配对浮层，与 640×420 最小窗口两张（链接见 `doc/Dev.md`）；
  - Windows 冒烟：两个实例（不同数据目录）同时运行 8 秒，无 panic、无 stderr 输出。
- 已知边界：没有解除配对 / 撤销信任命令，信任列表只读；配对仍需一端先进入等待模式（沿用 M7a 宿主语义）；配对浮层与信任列表已做无头布局截图，但尚未做 Windows / Debian 系统内人工视觉验收；双机真实 GUI 配对与端到端操作并入 M7e；配对后未再连接时「最近连接」为空；相对时间为固定中文文案。

**进度（2026-12-05，M7d 实现与自动化门禁通过）**：

- 契约：`ConnectionView` 增加 `outbound`（本端主动拨号 / 对端发起），UI 据此在入站服务期间禁用本地映射与同步操作；不新增协议消息。
- 范围：页面拆为「设备」「映射」两个页签；映射创建 / 接受 / 删除 / 撤销授权；按映射默认模式或单次覆盖模式预演；预演统计与逐项差异；执行同步、进度与终局汇总。冲突三选项、严格删除确认与回收站撤销仍属 M7e。
- UI：
  - 映射列表显示对端名、根目录、默认模式、创建端与状态（待接受 / 已就绪 / 授权已撤销）；选中后在右侧显示代数、摘要与操作。
  - 创建映射：已配对设备下拉、本机目录、默认模式；接受映射：为镜像选择本机目录；删除 / 撤销授权走确认对话框；失败时保留输入并在对话框内显示原因。
  - 预演：模式选择（宽松 / 严格），显示总数、四类差异、拉取 / 覆盖 / 删除 / 保留 / 冲突 / 待定，以及逐项差异（一致项折叠）；触发 G3 或有冲突时禁止执行并给出 M7e 提示。
  - 执行：仅在无需确认且无冲突时开放；进度条 + 当前文件字节 + 续传起点；终局显示拉取 / 新建 / 删除 / 冲突 / 校验差异。
  - 布局：会话条并入状态行（断开按钮随状态显示），退出移入标题栏；窗口逻辑高度 < 520px 时进入紧凑模式（隐藏副标题 / 元信息、收紧卡片与预演说明）。紧凑状态由 Rust 按窗口尺寸驱动，避免 Slint 布局绑定循环。
- 证据：
  - `crates/ui` 22 个用例（新增 11 个）：映射行状态与选中详情、预演执行门禁（G3 / 冲突）、进度与终局、对话框错误保留与成功关闭、UI 字段到命令映射、断开清理预演、字节格式化、MappingId 解析等；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（307 passed / 0 failed / 2 ignored）/ `build --all-targets` 全绿，见 `doc/Dev.md` 第二十节；
  - 无头布局截图：映射列表、待接受、预演、进度、终局、创建 / 接受对话框与 640×420 紧凑模式（`doc/visual/m7d/`）；
  - Windows 双实例冒烟 8 秒无 panic / stderr 输出。
- 已知边界：执行需要无 G3 确认且无冲突，严格首次同步在本轮不能直接执行（M7e）；不提供原生目录选择器（路径手输）；映射默认模式创建后不可修改，只能单次覆盖；撤销授权只对创建端展示，镜像删除由创建端发起；执行期间宿主不处理取消命令，UI 只在预演阶段提供取消；双机真实同步验收并入 M7e。

**进度（2026-12-05，M7e 实现与自动化门禁通过）**：

- 契约：`PreviewItemView` 增加 `path_key`（归一化键，冲突选择回传用）；`engine` 重导出 `ConflictChoice`；不新增协议消息。G3 删除清单继续使用 `DeletePreviewView`，回收站继续使用 `Trash` / `TrashList` / `TrashRestore`。
- UI：
  - 冲突：预演面板显示待决策数量；「处理冲突」对话框逐项三选项（保留对方 / 两边都留 / 保留本地），支持批量选择；全部选择前禁止执行，保存后才写回选择。
  - 严格删除：预演面板提示待删数量；「确认删除…」打开确认对话框，展示源端 → 本机方向、首次严格同步标记与完整待删清单，确认后才发送执行命令，取消零写入。
  - 回收站：新增「回收站」页签，列出原路径、对端、类型、大小与删除时间；恢复按原路径，目标已存在时按钮禁用；打开页签自动刷新，支持手动刷新。
  - 执行按 `path_key` 回传逐路径冲突选择；终局显示冲突处理 / 待定 / 校验差异。
- 证据：
  - `crates/engine/tests/m7_host.rs` 新增 `conflict_choices_round_trip_through_the_channel`：预演取得冲突 `path_key`，按 `KeepRemote` 执行后冲突解决、内容一致；
  - `crates/ui` 24 个用例：冲突选择门禁与草稿行、删除确认对话框、回收站行 / 按映射合并 / 刷新重置、`path_key` 与 UI 行映射等；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（310 passed / 0 failed / 2 ignored）/ `build --all-targets` 全绿，见 `doc/Dev.md` 第二十一节；
  - 无头布局截图：冲突预演与处理对话框、严格删除预演与确认对话框、回收站页签与 640×420 紧凑模式（`doc/visual/m7e/`）；
  - Windows 双实例冒烟 8 秒无 panic / stderr 输出。
- 已知边界：真实双机 GUI 验收（含冲突、严格删除、回收站恢复）仍待执行，M7e 不能标为完成；冲突必须逐项选择或批量选择，未选择不得执行；回收站恢复目标已存在时拒绝覆盖，孤儿回收站文件不自动清理（沿用 M6 边界）；执行期间不可取消；G3 取消确认只回到预演，不视为会话失败。

**进度（2026-12-05，M7e 真机验收第一轮：缺陷修复）**：

- 双机（Windows 11 ↔ Debian）S0 发现、S1 配对、S2 映射已完成；暂停验收修复以下缺陷，修复后从 S1 重跑：
  - 配对 / 会话等待用户确认时无报文，quinn 默认 30 s 空闲超时导致点确认即报「流写入失败」：传输层统一启用 5 s 保活、60 s 空闲上限（`crates/transport`）。
  - 配对成功后 `last_seen_at` / `last_addr` 为空，与手册 S1 预期不符：`Store::pair_device` 同事务写入最近连接地址与时间，宿主与 CLI 同步更新。
  - 接受映射后状态行停在「正在提交映射操作……」：UI 在对话框完成后按当前会话恢复状态行。
  - UI 错误未落日志：`HostEvent::Error` / `PairFailed` 写 stderr，便于验收现场取证。
- 证据：
  - `crates/transport` 新增 `keep_alive_keeps_idle_control_stream_usable`：600 ms 空闲上限下空闲 1.5 s 后控制流仍可收发；
  - `crates/ui` 新增 `mapping_dialog_completion_restores_connection_status`，UI 用例 25 个；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（309 passed / 0 failed / 2 ignored）/ `build --all-targets` 全绿，见 `doc/Dev.md` 第二十一节。

**进度（2026-12-05，M7e 真机验收第二轮：回收站判定与最小窗口布局修复）**：

- 缺陷与修复（来自 Debian 侧 S6.2 / S9 现场）：
  - 回收站「目标已存在」失效：`restorable` 原先用 `trash_exists(回收站副本)` 判定，副本存在即为真，导致恢复按钮永不禁用、界面永不显示原因。新增 `fs::restore_available(root, original, trash)`（副本存在且原路径空闲），`engine` 的 `TrashView.restorable` 与 CLI `trash list` 共用该判定；`restore_from_trash` 的拒绝条件不变。
  - 640×420 映射详情被裁剪且无滚动：右侧详情面板外包 `ScrollView`（`content-width = 窗口宽度`，不产生横向滚动），预演 / 终局统计、差异列表与按钮在矮窗口下可通过滚轮到达。
  - 640×420 预演按钮行横向溢出（「取消预演」右缘被裁）：`compact`（高度 < 520）下按钮改为纵向排列，宽窗口保持原横向行布局不变。
  - 卡片固定高度导致文字压线 / 溢出边框（Debian 侧肉眼发现）：设备卡、已配对设备卡、映射卡、预演差异行、回收站行、冲突对话框行由 `height` 改为 `min-height`，内容更高时卡片随内容增长，长路径与三行文案不再越过边框。
- 证据：
  - `crates/fs` 新增 `restorable_tracks_the_restore_target`（副本存在 / 目标占用 / 目标移走 / 副本丢失四态）；
  - `crates/engine/tests/m7_host.rs::strict_sync_trash_can_be_listed_and_restored_over_the_channel` 增加「重建同名文件 → `restorable == false` → 移走 → `restorable == true`」断言；
  - 真机复验：回收站两行由「恢复」变为「目标已存在」；640×420 下详情面板出现滚动条且滚轮可达「预演」；1200×820 布局无回归；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（310 passed / 0 failed / 2 ignored）/ `build --all-targets` 全绿。
- 遗留（未在本轮修）：640×420 下「本次模式」下拉项文案在弹层内被省略（「严格（与源端一…）」）；自定义对话框 Esc 不关闭（M7f 项）；A 侧复验与双机完整重跑待执行，M7e 仍不能标为完成。

**进度（2026-12-05，M7e 真机验收第三轮：A 侧 S0–S10 复验与布局收尾）**：

- A（Windows）侧按手册跑完 S0–S10：S0–S8 功能全部通过（发现 / 配对 / 映射 / 只读源端 / 宽松首次同步 / 覆盖 / 严格删除由 B 执行 / 反向拉取 7 文件 110 B / 冲突三选项在 B 落地且未回写 A），S9 发现下述缺陷，S10 干净退出。
- 本轮修复（A 侧 S9 现场 + 拉取 `9cbda5a` 后复验）：
  - 页签内容未参与根 `VerticalBox` 的纵向伸展：整页按内容高度撑出窗口，`ScrollView` 拿到的是无界视口，矮窗口下底部按钮被窗口边缘裁掉、滚动条也盖不到底部。修法：三个页签内容包一层 `vertical-stretch: 1` 容器，`ScrollView` 视图有界。
  - 640 宽下「本次模式」行把「预演」挤出面板右缘：宽度 < 720 px 时模式行纵排、`ComboBox` 伸展占满，宽窗口保持原横向行。
  - 状态行被「回收站」页提示覆盖后不恢复：新增页内 `trash-notice`，全局状态行只由会话事件驱动，`refresh_trash_notice` 在事件与切页签时重算。
  - 主动断开文案重复「已断开：已断开」：`HostCommand::Disconnect` 的 `detail` 改为「本机主动断开」（对端结束仍为「对端结束会话」）。
  - 预演差异列表在 `ScrollView` 内嵌套 `ListView`：列表被压成一条并吞滚轮事件。改为普通行，由面板统一滚动（单层滚动条）。
- 证据：
  - `crates/ui` 新增 `trash_tab_keeps_connection_status_and_uses_page_notice`、`disconnected_status_names_the_local_initiator`，UI 用例 27 个；
  - `crates/engine/tests/m7_host.rs::hosts_pair_and_sync_over_the_channel` 增加「主动方 `detail = 本机主动断开` / 对端 `detail = 对端结束会话`」断言；
  - 无头截图：`m7d-mappings-min-640x420`（卡片三行完整、模式行纵排）、`m7d-preview-min-640x420`（面板有界、内容可滚）；
  - 真机复验（Windows 11，100%，客户区 640×420）：卡片三行完整、模式行纵排、面板滚轮可达「撤销授权 / 删除映射」；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（315 passed / 0 failed / 2 ignored）/ `build --all-targets` 全绿。
- 遗留：预演差异列表可视行数仍受头部信息密度限制（900×600 客户区下头部约占 214 px，列表仅余约 104 px ≈ 2 行），需 M7f 重排统计 / 操作行；640×420 下下拉项文案省略；自定义对话框 Esc 不关闭。

**进度（2026-12-06，M7e 真机验收第三轮：待接受语义、卡片高度与进程内交互测试）**：

- 缺陷与修复：
  - 待接受映射误显示「授权已撤销：该映射不能预演或同步」：`MappingRecord.grant_revoked` 原为 `grant_id.is_none() || revoked_at.is_some()`，镜像行在接受前本就没有授权。改为 `accepted && (grant_id.is_none() || revoked_at.is_some())`；引擎各处本就先判 `accepted`，授权门禁不变。CLI `mapping list` 的授权列区分 `未接受` / `有效` / `已撤销`。
  - 预演差异行、映射卡、设备卡等卡片内容压边框：卡片 `min-height` 不随内容增高，改为按内容留足余量的固定高度（设备卡 98/80、已配对卡 72/60、映射卡 88、差异行 56、回收站行 72、冲突行 100，单位为逻辑像素）。
- 验收结论修正：S5/S8 期间记录的「面板内按钮点击无效」「路径输入框点击不聚焦」确认为自动化脚本坐标换算误差（按钮行随内容移动），产品无缺陷；改为进程内驱动后两项均通过。
- 测试方式调整（参考 chain-note）：不再使用 xdg-desktop-portal RemoteDesktop 合成系统输入，改为 `i-slint-backend-testing` + `WindowEvent` 在进程内点击/输入；视觉证据用无头快照（`render_m7_screenshots`）。新增两个交互用例：`preview_actions_respond_to_pointer`（点击预演面板按钮触发 `leave-preview`）、`accept_path_input_focuses_on_click`（点击路径输入框后可直接键入）。
- 证据：
  - `crates/store` 新增 `pending_mirror_is_not_reported_as_revoked`（待接受/已接受/已撤销三态）；
  - `crates/ui` 交互用例 2 个（总数 29，含 1 个截图生成器忽略项）；
  - 无头快照复验：`m7d-preview-900x600.png` 差异行说明文字回到卡片内、`m7d-mappings-min-640x420.png` 映射卡三行完整；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（315 passed / 0 failed / 2 ignored）/ `build --all-targets` 全绿。
- 遗留：640×420 下「本次模式」下拉项文案在弹层内仍被省略（M7f 项）；自定义对话框 Esc 不关闭（M7f 项）；双机完整重跑待执行，M7e 仍不能标为完成。

**进度（2026-12-06，M7e 本机 A+B 验收与 S9 缺陷修复）**：

- 验收方式：本机两个 Windows 实例（A / B 各自独立数据目录与映射根），真实 Slint UI 与真实 QUIC；S1–S8 功能全部通过，S9 发现 D1–D3。B 不是 Debian，Secret Service / X11 / Wayland / ufw / 跨机发现未覆盖。
- 修复：
  - D1 空映射页标题行被拉伸：空态提示 `Text` 增加 `vertical-stretch: 1` + `vertical-alignment: top`；新增 `create-button-height` 布局回归属性与 UI 用例（900×600 / 640×420 按钮高度 ≤ 40 逻辑像素）。
  - D2 回收站事件覆盖全局状态行：`HostEvent::Trash` 不再写「回收站 N 条」，刷新 / 恢复后回落 `default_status`；新增 `trash_list_keeps_connection_status`。
  - D3 / D4 冲突选择后警告、状态行、逐项文案不刷新，执行后操作行残留：新增 `preview_warning` / `preview_status` / `refresh_preview_state` / `save_conflict_choices`，保存后重算并显示「已选：保留对方 / 两边都留 / 保留本地」；`Finished` / `Error` 清空警告与删除确认，Slint 在 `summary-open` 时隐藏预演操作行；新增 `saving_conflict_choices_refreshes_warning_and_rows`。
  - D5 入站服务期间显示「去连接」提示：新增 `selected-hint`，由 Rust 按连接方向计算；新增 `connect_hint_is_hidden_during_inbound_service`。
  - 测试健壮性：`accept_path_input_focuses_on_click` 改为纵向扫描命中输入框，避免固定坐标随布局漂移误报。
- 证据：
  - `crates/ui` 新增 4 个用例（33 passed / 1 ignored）；真实 GUI 复验覆盖空映射页、回收站状态行、冲突保存 / 执行与入站提示；
  - D1 修复前按钮高度 144.5，修复后 900×600 与 640×420 均 ≤ 40；
  - 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（322 passed / 0 failed / 2 ignored）/ `build --all-targets` 全绿；release UI 重建后复验，日志 0 字节。
- 遗留：完整 Debian 双机验收（Secret Service / X11 / Wayland / ufw / 跨机 mDNS）仍待执行；640×420 预演按钮首次点击偶发无响应未复现为稳定产品缺陷，保留观察；M7e 仍不能标为完成。

**M7f 视觉与交互打磨（S–M，进行中：2026-12-06）**：

**目标**：在 M7e 功能验收之后统一视觉与交互细节，不改变同步语义、不新增协议。

**范围**：

- Slint 主题 / token：颜色、圆角、间距、字号层级有单一来源；Windows 与 Debian 观感一致；
- 状态设计：空态、发现 / 连接 / 配对、错误、同步预演与进度、冲突、回收站、校验失败都有明确呈现；
- 中文与排版：断行、长路径省略 + 悬停完整路径、数字对齐、系统字体回退；
- 平台：Windows / Debian 高 DPI、深色模式、最小窗口尺寸、缩放后布局不重叠；
- 交互：键盘焦点顺序、危险操作（严格删除 / 覆盖）的视觉区分与二次确认；
- 明确不做：自定义动画框架、主题编辑器、无障碍完整合规、品牌设计。

**已知问题（2026-12-05 收尾状态）**：

- 预演差异列表可视行数受头部信息密度限制：900×600 客户区下头部（标题 / 两行统计 / 操作行 / 分隔线 / 说明行）约占 214 px，列表仅余约 104 px（≈2 行），7 项条目仍要滚面板才能逐条核。M7f 方向：重排头部——统计合并为单行、操作按钮并入标题行、去掉冗余说明行，目标常规窗口 ≥5 行可见；不改预演数据与统计口径。**已修（2026-12-06）**：操作并入标题行、统计单行、行高 44 px；900×600 列表空间 316 px（≈6.5 行），新增布局回归用例按行距断言 ≥5 行。
- 640×420 下「本次模式」下拉弹层内文案省略（「严格（与源端一…）」）。**已修（2026-12-06）**：改为「宽松 / 严格」两枚切换按钮，无弹层。
- 自定义对话框 Esc 不关闭（沿用 Debian 侧记录，不作为 M7e 失败项）。**已修（2026-12-06）**：配对 / 映射 / 冲突 / 删除确认四个对话框 Esc 取消，提交中与配对中不响应。
- 已修（保留以便复查，不重复进 M7f 范围）：页签未纵向伸展导致矮窗口底部按钮被窗口边缘裁掉；640 宽模式行挤出「预演」；状态行被回收站提示覆盖后不恢复；主动断开文案重复「已断开：已断开」；卡片固定高度导致三行文案压线；回收站「目标已存在」恒不生效。

**退出标准**：Windows 11 + Debian 各一轮视觉清单（截图留档）通过；功能回归全绿；无占位控件。清单见 `doc/Dev.md` 第十八节。

**进度（2026-12-06，M7f 实现完成、验收进行中）**：

- 范围：视觉 token（`crates/ui/ui/theme.slint` 单一来源）、预演头部重排（≥5 行）、640 宽模式按钮、设备元信息按页签收纳、状态与错误文案、危险操作视觉、Windows 深色原生标题栏、自定义对话框 Esc 与初始焦点。不新增协议消息 / 宿主命令，不改同步语义。
- 证据：`doc/Dev.md` 第二十二节；无头截图与更新后的 `m7d-*` / `m7e-*`；Windows 系统内截图（本地证据），日志 0 字节。
- 门禁：fmt / clippy `-D warnings` / `cargo test --workspace`（327 passed / 0 failed / 2 ignored）/ `build --all-targets` / Android NDK check 全绿。
- 遗留：Debian 视觉清单（X11 / Wayland、KDE 深色、系统字体缺失）、Windows 真实 150% 系统缩放、系统内逐项状态截图；M7e Debian 双机功能验收仍待执行。M7f 不能标为完成。

**进度（2026-12-06，M7g 设备中心界面重构）**：

- 背景：原「设备 / 映射」平铺页签把发现、信任、映射与同步混在一起；按用户要求改为设备中心导航。
- 交付：
  - 主界面只列已连接设备，点击进入设备详情；详情按设备展示「对方公开 / 本机公开」目录映射与双方代数 / 摘要，点击目录对进入同步详情（预演差异、冲突、严格删除确认、执行、回收站）；
  - 「本机」页管理身份与公开目录：选择本机目录公开给已配对设备，支持修改本机目录与停止公开；
  - 「发现」页负责发现、短码配对与连接；连接成功后设备出现在主界面；
  - 新增修改映射本机目录：`HostCommand::ChangeMappingRoot` + `Store::change_mapping_root`，同事务撤销旧授权、启用新授权、清空旧目录缓存 / 基线并归零本机代数（对端摘要保留）；待接受 / 已撤销 / 有未恢复回收站条目时拒绝；
  - CLI 增加 `mapping set-root`。
- 证据：UI 用例 41 个（新增设备列表 / 详情 / 公开目录用例）、store 修改目录用例、engine 夹具 `changing_local_root_switches_the_target_directory`；`cargo test --workspace --offline` 354 passed / 0 failed / 3 ignored；fmt / clippy `-D warnings` / build / Android NDK check 全绿；UI 截图回归用例 `render_m7_screenshots` / `render_m8_screenshots` 通过（产物不入库）。
- 边界：不改协议与同步语义；对端公开目录的绝对路径仍不跨设备共享，界面按 `mapping_id` 展示。
- 遗留：真实双机 GUI 复验未执行；M7e Debian 双机功能验收与 M7f 视觉清单仍待执行，M7 / v0.2 门槛不视为通过。

**进度（2026-12-06，M7f 续作：视觉系统与体验闭环）**：

- 目标：把设备中心从“功能可用”推进到“可读、可操作、可回归”；不改协议与同步语义。
- 视觉系统：`theme.slint` 收敛为语义色 / 间距 / 字号 / 控件 token；新增 `components.slint`（AppButton、NavTab、Badge、Notice、Card、ClickableCard、Segmented、StatChip、EmptyState、DialogShell、Icon）。危险操作统一 danger，主操作、选中态与次要操作分层。
- 导航与状态：顶部页签改为下划线选中；桌面移除“退出”页签，退出移到本机页并在同步 / 检查中确认；移动端改用底部导航；连接状态从全局状态行拆成连接条 + Toast + 页内 Notice；发现与已配对列表合并，按在线 / 离线给出“配对 / 连接 / 已连接”。
- 目录与文案：映射 / 公开 / 预演 / 源端 / 代数 / 摘要等术语替换为用户语言；标题改为共享目录名，ID / 代数 / 摘要收进“技术详情”；待接受映射直接内联选择目录并接受，不再二次弹窗；删除确认文案明确“移入回收站”。
- 预演：标题行 + 筛选 + 冲突提示 + 固定底栏；桌面 ≥5 行，移动端筛选改 ComboBox；差异行改用 `ListView` 虚拟化；冲突行桌面三选项、移动端“选择”进入完整冲突对话框；过滤按全部 / 待处理 / 新增 / 更新 / 删除 / 冲突；执行前置原因与删除确认。
- 进度与终局：`PullProgress` / `ProgressView` 增加整体文件数、字节数、已完成字节；UI 显示总进度、文件计数、字节、平均速度与 ETA；完成态改为统计 chip + 终局提示 + 回收站 / 返回操作。
- 目录选择：桌面接入 `rfd 0.17.2`（Windows IFileDialog，Linux xdg-desktop-portal，不引入 GTK）；Android / 测试后端使用内置目录浏览器（上级目录、路径、选择当前目录）；显示路径去掉 Windows `\\?\` 前缀。
- 布局与可访问：对话框去固定高度，内容区滚动 + 底部操作条；640×420 与移动端单栏；触控目标 ≥44dp；卡片 / 按钮 / 页签键盘可达，焦点环与 accessible-label；遮罩拦截底层点击。
- 证据：
  - UI 用例 43 passed / 2 ignored（新增目录选择器、筛选、整体进度、终局统计断言；预演 ≥5 行、640×420、移动端布局回归保留）；
  - `cargo test --workspace --offline` 356 passed / 0 failed / 3 ignored；engine 增加整体进度断言；
  - fmt / clippy `-D warnings` / build --all-targets / Android NDK arm64 check 全绿；
  - 无头截图：`target/m7-screenshots`（m7c / m7d / m7e / m7f 与 `m7f-picker-900x600.png`）、`target/m8-screenshots`（含 `m8-mobile-picker-360x760.png`），产物不入库。
- 修复（2026-12-06，状态与窗口恢复）：
  - 回收站刷新改用 Toast 反馈，不再写全局状态行；“正在刷新”不会再卡在顶部，也不会沿用上一条错误的红色；
  - 配对取消改为中性提示并清空顶部消息；只有真实配对失败才进入警告 / 错误色；
  - Windows 任务栏最小化 / 恢复时，关闭 winit 透明窗口，并在可见性、最小化或焦点切回后连续交替一个极低透明度的全屏覆盖层，强制整窗进入 damage 区域，避免软件渲染器按旧 damage 局部重绘后留下透明区域。
- 已知限制：
  - 原生标题栏关闭事件在 Slint 1.18 无回调，仍可能绕过“退出确认”；显式退出与同步中断开已拦截；
  - 执行期间无法取消（宿主 `execute` 阻塞命令循环）；UI 只在检查阶段提供取消；
  - 解除配对 / 自动重连 / 历史记录不在本轮，需要 host / store / transport 变更；
  - Debian 视觉清单、Windows 150% DPI、真实系统深色模式、Android 真机目录选择仍未验收；M7 / v0.2 不视为通过。

**进度（2026-12-06，M7h 设备主页视觉重设计）**：

- 背景：设备页原先只列当前会话，重启或断开后为空；信任库与映射已由宿主在启动时下发，但主页没有使用。
- 交付：
  - 主页改为持久设备中心：信任库设备常驻（在线 / 离线 / 已连接），已连接置顶；卡片显示首字母头像、状态徽章、共享目录 / 待接受摘要与最近连接；悬停显示短 ID、配对时间、最近连接与最近地址；
  - 顶部改为大标题 + 状态徽章 + 动态摘要 + 添加设备；桌面增加概览侧栏（已配对 / 共享目录 / 待接受）与“管理我的共享 / 打开回收站”入口，窄屏隐藏侧栏；
  - 首次使用改为引导卡（同一 WiFi、配对一次、只读共享与凭据提示），不再使用空白状态；短窗口隐藏副标题、分组标题与卡片第三行，卡片降为 88px；
  - 设备详情区分已连接 / 在线 / 离线；已发现或离线设备可从详情 Notice 直接连接，复用现有 `connect-trusted` 与最近地址兜底；
  - 视觉 token 增加 `font-display` / `font-display-sm` / `radius-xl`；修复 `AppButton` 的 `danger + ghost` 仍为实心红的问题；按钮 / 页签 / 卡片补指针光标；根布局显式填满窗口，修复移动端底部导航随内容收缩；
  - 移除仅服务旧主页的 `ConnectedRow` / `devices` 模型与未使用属性。
- 证据：
  - UI 45 passed / 2 ignored；新增 `home_keeps_offline_trusted_devices_without_a_session`、`home_device_rows_track_connection_online_and_pending`；原设备列表用例改为断言持久设备；
  - `cargo test --workspace --offline` 358 passed / 0 failed / 3 ignored；fmt / clippy `-D warnings` / build / Android NDK arm64 check 全绿；
  - 无头截图 `target/m7-screenshots/m7d-devices-900x600.png`、`m7d-devices-min-640x420.png`、`m7c-empty-900x600.png` 与 `target/m8-screenshots/m8-mobile-devices-360x760.png`、`m8-mobile-empty-360x760.png` 生成通过（产物不入库）。
- 已知限制：
  - 主页设备列表仍是纵向布局，未接虚拟化 / 滚动；设备数量多或 640×420 最小窗口下，第二张以后的卡片会超出窗口，需要后续换成可滚动的虚拟化列表；
  - 未做 Debian / Windows 系统内视觉验收；M7f 与 M7 仍保持进行中。

**进度（2026-12-06，M7i 本机页 UI 对齐）**：

- 目标：把“本机”页从技术信息堆叠改成可读、对齐的身份与共享目录管理页，不改协议、宿主命令与同步语义。
- 交付：
  - 页头改为大标题 + 退出按钮；不再放大段说明，把空间留给身份卡与共享目录。
  - 身份卡改为固定 76px 标签列的三行明细（设备 ID / 监听地址 / 私钥保护），桌面与移动端共用同一列起点，消除两列布局导致的标签与数值偏移；卡片高度随内容自适应，上下内边距保持一致；短窗口收起身份卡，避免把共享列表挤出窗口。
  - 共享目录区把标题、数量、说明与主操作分组；无已配对设备时主按钮自动变为“去配对”，不再把“去配对”放在全宽 Notice 的远端；卡片统一为文件夹图标 + 名称 / 路径 + 状态徽章 + 底部左元数据 / 右操作，操作行右对齐。
  - 空态缩小内边距；共享列表放在 Notice / EmptyState 之前，避免条件元素把列表推离页头。
- 证据：
  - UI 45 passed / 2 ignored；workspace 358 passed / 0 failed / 3 ignored；fmt / clippy `-D warnings` / build / Android NDK arm64 check 全绿；
  - 截图 `target/m7-screenshots/m7d-self-900x600.png`、`m7d-self-min-640x420.png`、`m7d-self-empty-900x600.png`、`m7d-self-no-peer-900x600.png` 与 `target/m8-screenshots/m8-mobile-self-360x760.png`、`m8-mobile-self-no-peer-360x760.png` 生成通过（产物不入库）。
- 已知限制：
  - 共享目录列表仍是纵向堆叠，未接滚动 / 虚拟化；目录较多时页面会溢出，需要后续统一处理；
  - 640×420 下共享卡片底边仍可能被窗口裁切，但操作按钮可见；
  - 未做 Windows / Debian 系统内人工视觉验收，M7f / M7 仍不视为通过。

**进度（2026-12-06，M7j 最大化后切换页签的窗口尺寸稳定）**：

- 现象：窗口最大化 / 全屏后，点击顶部页签切换界面，窗口会跳回接近最小宽度的尺寸。
- 原因：`MainWindow` 只声明了 `min-width/min-height`，没有显式上限；winit 后端从当前页布局推导 max 约束，初始被 `min-width` 钳住，切换页签重新应用布局约束时触发窗口尺寸跳变。
- 修复：`MainWindow` 显式声明足够大的 `max-width: 10000px; max-height: 10000px`，让窗口按 `preferred-width/height` 打开并保持可缩放 / 最大化；布局约束不再把窗口锁在最小尺寸。
- 证据：
  - Windows 实测（DPI 96）：初始窗口 976×679（client 960×640）；`SetWindowPos` 到 1200×800 生效；最大化后 1928×1040（client 1920×1009）；点击“本机”页签后窗口 rect 不变；
  - 新增 UI 用例 `switching_tabs_keeps_window_size`：1600×1000 下依次切换 1 / 2 / 3 / 0 页签，窗口尺寸不变；
  - UI 46 passed / 2 ignored；`cargo test --workspace --offline` 359 passed / 0 failed / 3 ignored；fmt / clippy / build / Android NDK arm64 check 全绿。
- 已知限制：Debian / Windows 真实 150% DPI 的系统内复验仍待执行；`max-*` 取 10000px，覆盖常见 4K / 8K 逻辑尺寸。

**进度（2026-12-06，M7k 全屏 / 宽屏 UI 布局）**：

- 目标：窗口放大到全屏后内容不再横向拉满，保持可读列宽和居中的视觉轴线。
- 交付：
  - 新增 `Theme.content-max-width: 1200px`；页头内容、连接条、页签内容统一限制在该宽度并居中，背景仍铺满窗口；
  - 宽屏下页签内容不再被强拉到两侧，设备 / 本机 / 发现 / 回收站共用同一条内容轴线；
  - 发现页设备卡片改为交叉轴居中，避免全屏下“连接 / 配对”按钮被拉成整卡高度；同时移除与状态徽章重复的“已连接”操作徽标；
  - 新增全屏截图回归 `render_wide_screenshots`（1920×1080）。
- 证据：
  - `target/m7k-screenshots/m7k-fullscreen-{devices,self,discover,trash}-1920x1080.png`；
  - UI 46 passed / 3 ignored；workspace 359 passed / 0 failed / 4 ignored；
  - fmt / clippy `-D warnings` / build / Android NDK arm64 check 全绿。
- 已知限制：全屏截图为无头软件渲染，Windows / Debian 真实系统下的 150% / 200% 缩放与多显示器仍需人工复验。

**进度（2026-12-06，M7l 发现改为设备页子窗口）**：

- 导航：移除顶部页签与移动端底部导航中的“发现”；设备页“添加设备”、本机页“去配对”改为打开发现子窗口。
- 子窗口：居中面板（最大 720×640，按设备数量收缩高度）；标题 + 开始配对 + 关闭；Esc 关闭；遮罩拦截底层操作；配对浮层仍显示在其上方。
- 状态：连接成功、宿主重启、关闭宿主时自动收起；断开连接不强制关闭，便于继续添加设备。
- 证据：
  - UI 47 passed / 3 ignored（新增 `discovery_modal_closes_on_connect_and_ready`）；workspace 360 passed / 0 failed / 4 ignored；
  - 截图 `m7c-discovered-900x600.png`、`m7c-discovered-min-640x420.png`、`m8-mobile-discover-360x760.png` 与 `m7k-fullscreen-discover-1920x1080.png` 已更新为子窗口形态；
  - fmt / clippy / build / Android NDK arm64 check 全绿。
- 已知限制：子窗口内列表仍使用现有 `ListView`；未做独立原生窗口；Android 系统返回键仍沿用全局行为，未专门关闭该子窗口。

**进度（2026-12-07，M7m 侧边导航与界面交互整理）**：

- 背景：顶部页签 + 连接条占用纵向空间，页头与各页排版不统一；设备列表与本机共享目录列表不可滚动（设备 / 目录多时页面溢出）。
- 交付：
  - 导航：桌面改为左侧导航（品牌、三个入口带计数徽标、会话卡片、本机短 ID 与退出），窄窗口收成图标栏，移动端底部导航补图标；导航项支持方向键；同步 / 预演中点击导航改为提示而非静默禁用；再次点击「设备」回到设备列表；
  - 界面：三页共用 `PageHeader`；设备页概览改为页头下的统计块；设备列表与共享目录列表改为虚拟化 `ListView`；设备详情左栏收窄、预演行不再裁切文字；
  - 交互：会话信息常驻侧边导航；布局断点集中到 `apply_layout_flags`；布局度量改为绑定，修复 change tracker 漏报；修掉 std-widgets 默认内边距造成的错位与按钮被拉高的问题。
- 证据：
  - UI 50 passed / 3 ignored（新增 `sidebar_navigation_switches_pages_by_pointer_and_keys`、`sidebar_width_follows_layout_breakpoints`、`device_nav_pops_detail_back_to_list`）；`cargo test --workspace --offline` 363 passed / 0 failed / 4 ignored；fmt / clippy `-D warnings` / build / Android NDK arm64 check 全绿；
  - `render_m7_screenshots` / `render_m8_screenshots` / `render_wide_screenshots` 全部重新生成（产物不入库），已逐张核对桌面 900×600、640×420、1920×1080 与移动端 360×760 的布局。
- 已知限制：
  - 图标栏下导航文字只靠悬停 Tooltip，触屏不可见（触屏走底部导航）；
  - 导航形态在 860px 宽度附近直接跳变，没有过渡；
  - 未做 Windows / Debian / Android 真机视觉验收，M7f / M7 仍保持进行中。

### M8 Android（L，进行中：2026-12-06）

**目标**：真机与桌面互通。

**交付**：Kotlin 胶水（≤10 个接口，只传控制信息）；前台服务与通知；权限申请（全文件权限）；存储模型落地（`MANAGE_EXTERNAL_STORAGE`）；`MulticastLock`、Wi-Fi 绑定；媒体库刷新；会话日志导出。

**切片**（顺序即依赖）：

| 切片 | 内容 | 状态 |
|---|---|---|
| M8a | Android 构建链与界面骨架：`crates/ui` 拆 lib / bin、`android_main`、内部数据目录、APK 元数据与权限、16 KB 对齐 | 构建完成（2026-12-06）；真机启动待验证 |
| M8b | 窄屏单栏布局：设备 / 本机 / 发现 / 回收站一屏一栏，目录详情与对话框全宽 | 单栏布局完成（2026-12-06，无头 360×760）；真机待验证 |
| M8c | Kotlin 胶水：全文件权限、前台服务与通知、`MulticastLock` / Wi-Fi 绑定、媒体库刷新、日志导出 | 未开始 |
| M8d | 真机 ↔ 桌面双向同步与国产 ROM 排障验收 | 未开始 |

**退出标准**：真机与桌面完成一次双向同步；国产 ROM 上可自助排障。

### M9 发布准备（S）

**目标**：可安装、合规、可支持。

**交付**：MSI / deb / APK 打包与签名；Windows 防火墙规则预置；用户文档与排障引导；GPLv3 合规检查（许可已于 2026-12-04 选定，`LICENSE` 与各 crate 的 `license.workspace` 已就位）。

**退出标准**：三端安装包可装可跑，许可合规。

## 三、并行轨道

### T1 Android 前置验证（M0 起，已完成 2026-12-04）

Rust 构建链（cargo-ndk、NDK r27+、16 KB 页面对齐）；Slint 最小应用上真机；中文 IME、通知交互；全文件权限下的 `FileObserver` 事件可靠性与 watch 上限；fuse 层 mtime 精度与 `utimensat` 是否生效（决定能否保留源文件修改时间）。

**不在 T1 范围**：SAF —— 存储模型已定为全文件权限且不上架 Google Play（见第六节决策节点），SAF 只在将来要 Play 渠道时单独立项。

**工具链就绪（2026-12-04）**：SDK `platforms;android-35` + `build-tools;35.0.0` + `platform-tools` + `ndk;27.3.13750724`（r27d）、`cargo-ndk 4.1.2`、三个 Android target 均已装好；`cargo ndk -t arm64-v8a -t armeabi-v7a --platform 30 build -p localsync-cli` 已产出可执行 ELF（见 `doc/Dev.md`）。**最低 API 30**（`getifaddrs` 与全文件权限均自 Android 11 起）。

**真机验证（2026-12-04，已完成）**：

- 设备：vivo V2352A（PD2352），Android 16 / API 36 / arm64-v8a / 系统页大小 4096 / SELinux Enforcing；
- 验证据：`tools/t1-spike`（Slint 探针，独立 workspace，不参与主门禁）与 `tools/t1-spike/notify-app`（Java 通知 / 前台服务探针，javac + d8 + aapt2 直接打包，不经 Gradle）；
- 结果：
  - **Slint 最小应用上真机**：APK 安装启动，窗口与日志正常，中文渲染无缺字；
  - **中文 IME**：输入法正常弹出并获得输入连接，中文（`中文输入测试`）与 ASCII 均能回传 Rust，报告随输入落盘；
  - **通知交互**：`POST_NOTIFICATIONS` 授予后通知正常展示，通知带 `contentIntent`，点击回到应用；
  - **前台服务**：`dataSync` 类型 `startForegroundService` 成功（`isForeground=true`），常驻通知存在，45 秒后自行停止并移除通知；
  - **mtime / `utimensat`**：`/sdcard/LocalSyncT1` 上整秒 / 毫秒 / 纳秒三个目标值全部 `0 ns` 差，FUSE **未截断**，源文件修改时间可保留；
  - **全文件权限**：`MANAGE_EXTERNAL_STORAGE` 生效，应用直接写入 `/sdcard` 成功；
  - **inotify（即 `platform::watch`）**：10 秒内捕获应用自身与 `adb shell` 跨进程的 create / rename / mkdir / delete 事件；1000 个子目录下三处深层写入仍全部命中，建立监听耗时 2452 ms；
  - **16 KB 页面对齐**：`.so` 的 4 个 `LOAD` 段全部 `Align 0x4000`（APK 内产物已核对）；
- 已知边界：
  - 本机页大小 4 KB，**只验证了 ELF 对齐，未在 16 KB 页设备上运行**；
  - inotify 的 `max_user_watches` 被 SELinux 挡住不可读，绝对上限未测；`platform::watch` 对子目录添加失败本就静默跳过，设计上以全扫兜底，结论不受影响；
  - 通知 / 前台服务用 Java 验证系统行为，**Kotlin 胶水的实际接入留到 M8**；
  - 复现步骤与构建坑见 `doc/Dev.md`「T1 真机验收」。

**产出（2026-12-04）**：Slint 在 Android 真机可用（Windows 桌面已跑通，Debian 留到 M7 首轮构建验证），三端统一 Slint，不启用 Compose 降级；SAF 仍不在范围内。不阻塞 M1–M6，但必须早于 M7 定案——现已定案。

### T2 测试基建（M1 起，已完成 2026-12-06）

双引擎进程内夹具（临时目录 + 可控时钟 + 故障注入）；模型对照器；崩溃注入点清单；恶意清单 fuzz corpus。

**交付（2026-12-06，已完成）**：

- 双引擎夹具：`crates/testkit`（dev-only，不发布）提供 `DualEngine` / `Peer`（两个真实引擎 + 真实 QUIC 回环 + 临时目录 + 信任库 + 已接受映射）、`TempDir`、`TestClock`、`FaultScript`；`sync_a_to_b` / `sync_b_to_a` 在同进程内驱动服务端与客户端。
- 可控时钟：`engine::Clock` / `SystemClock` 注入（`Engine::set_clock`），所有记录型时间戳改走时钟；`TestClock` 固定 / 推进 Unix 毫秒。
- 故障注入：`EngineHooks` / `HookPoint` / `NoHooks`（`Engine::set_hooks`）在扫描、清单收发、文件替换、回收站、校验前共 10 个持久化边界可中止操作；`FaultScript` 记录命中并支持一次 / 多次 / 永远失败。
- 崩溃注入点清单：`doc/Testing.md` 逐点记录中止后的持久化状态与重跑恢复；**10 个点全部有对应崩溃测试**。
- 回收站崩溃恢复：`fs::move_to_trash` 移动前写磁盘元数据（`.localsync/trash/<时间戳>/.localsync`）；`Engine::recover_trash_index()` 在宿主启动与每轮同步开头补记索引，`trash.after_move` 不再产生"数据在但不可见"的孤儿。
- 模型对照器：从 `m4_model.rs` 提取到 `testkit::model`，`m4_model` 改为复用，参考实现仍独立于生产 `diff`；随机操作序列、幂等与收敛断言保留。
- 恶意清单语料：5 个清单结构语料、3 个语义攻击语料（保留前缀 / 折叠碰撞 / Windows 保留名）、14 个线缆语料 + 合法帧逐字节翻转 / 截断的确定性变异 fuzz。

**证据（2026-12-06）**：

- `cargo test -p localsync-engine --test t2_fixture --offline` 3 passed；
- `cargo test -p localsync-engine --test t2_crash --offline` 9 passed（覆盖全部 10 个注入点，含回收站元数据恢复）；
- `cargo test -p localsync-engine --test t2_corpus --offline` 4 passed（Windows 上运行，含保留前缀、折叠碰撞、`CON.txt` 拒绝）；
- `cargo test -p localsync-proto --test t2_wire_fuzz --offline` 2 passed；
- `cargo test -p localsync-fs --offline trash` 9 passed（元数据、列表、移动 / 恢复 / 清理原语）；
- `cargo test -p localsync-engine --test m4_model --offline` 4 passed；
- 全量 `cargo test --workspace --offline` 349 passed / 3 ignored；
- 门禁：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings`、`cargo build --workspace --all-targets --offline` 全绿。

**T2 之外（不阻塞完成）**：

- 真实进程强杀（`kill -9` / `TerminateProcess`）仍归 CLI 手工矩阵；当前注入点是持久化边界返回错误的模拟，覆盖残留状态，不验证文件系统缓存与 SQLite WAL 的强杀落盘行为；
- 线缆 fuzz 是随门禁运行的确定性变异，不接入需要 nightly 的 libfuzzer / cargo-fuzz；
- 无元数据的旧版回收站孤儿目录保持原状，不自动认领。

**设计与清单**：`doc/Testing.md`。

## 四、发布门槛

| 版本 | 包含 | 门槛 |
|---|---|---|
| v0.1 | M0–M6 | **引擎完成标记**：自动化测试（含真实 QUIC 回环）全绿；双 CLI 手工矩阵延后到 M7 |
| v0.2 | + M7 | GUI 用真实目录完成一次严格同步；冲突、删除、回收站撤销均可在界面内处理（覆盖原 v0.1 手工矩阵）；M7f 视觉清单通过 |
| v1.0 | + M8、M9 | 三端互通；Android 真机同步通过；许可选定 |

**验收调整（2026-12-04）**：双 CLI 手工矩阵不在 M6 之后单独执行，统一并入 M7 GUI 验收。v0.1 只作为引擎完成标记，不对外发布；首个用户可见版本为 v0.2。M7 首轮验收必须使用真实目录和真实文件系统，不得只用夹具。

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
| Slint IME / SAF 验证结论 | 已定（2026-12-04）：Slint 在 Android 16 真机通过（IME / 通知 / 前台服务 / mtime / 监听）；SAF 仍不在范围内 | M7 / M8 的 UI 方案 |
| 默认同步模式 | 已定（2026-12-04）：**宽松**（`mappings.default_mode = 0`） | 用户首启体验；严格模式需显式 `--mode strict` / 映射默认值 |
| Slint 许可 | 已定（2026-12-04）：**GPLv3**，仓库 `LICENSE` + `license = "GPL-3.0-only"` | 发布合规、依赖与分发口径 |
| Debian 私钥保护 | 已定（2026-12-04）：**Secret Service**，无钥匙环时回退 `0600` + 告警 | 私钥静态保护与 UI 展示 |
| 双 CLI 手工验收时机 | 已定（2026-12-04）：延后到 M7，与 GUI 真实目录验收合并 | v0.1 / v0.2 发布门槛 |
| M7 完整验收时机 | 已定（2026-12-06）：M7f 基本测试通过；Debian 双机与完整视觉清单延后到应用基本功能完成之后。M7 保持「进行中」，v0.2 发布门槛不视为通过；M8 先做 Android 基本功能 | M8 启动顺序与 v0.2 发布 |

## 七、风险与缓冲

- **v1 只支持 IPv4 局域网**：发现层过滤 IPv6（端点绑定 IPv4 通配地址，link-local 无 scope id 不可拨号）；IPv6-only 网络不支持，二期再评估；
- **Debian 私钥保护**：已接 Secret Service（登录钥匙环，静态加密）；无 D-Bus / 无钥匙环的环境回退 `0700` + `0600` 并告警，此时不得宣称“系统级安全存储”。真实 Debian 桌面 / SSH / 无钥匙环三条路径需在 M7e 前实机验证；
- **映射删除的推断风险**：创建端数据库回滚会让对端在连续两次完整列表后删除镜像映射（基线可重建，不涉及文件删除）；若真实环境出现误删事故，再改为显式墓碑消息；
- 关键路径上最可能失控的是 **M4（差异引擎）** 与 **M8（Android）**，各自预留独立缓冲；
- **M4 未通过不进入 M5**：差异引擎的错误会污染传输与 UI 的判断；
- **M6 的方向互斥没有引入协议消息**：租约是进程内状态，依赖 `ManifestOpen` / `FileOpen` 作为反向活动信号；若将来需要多会话并发或跨进程租约，再评估 `SyncClaim` 类消息；
- **真实双机文件同步推迟到 M7**：Windows / Debian 的文件系统差异（保留名、非 UTF-8、mtime 精度）、防火墙与 CLI 数据目录问题将在 GUI 首轮验收时集中暴露；M7 不得只用夹具验收；
- **T1 失败不阻塞引擎期**，但必须早于 M7 决定 UI 方案；
- 每个里程碑的退出标准即验收标准，不达标不进入下一里程碑，避免问题后移。
