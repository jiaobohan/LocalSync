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
| M7 | 桌面 UI | Slint 三平台构建与界面 | L | 进行中（2026-12-07） |
| M8 | Android | 胶水层、前台服务、存储模型 | L | 进行中（2026-12-06 起；M8a 构建与界面骨架） |
| M9 | 发布准备 | 许可、打包、文档 | S | 未开始 |

> 规模为数量级估算（S ≈ 数天，M ≈ 1–2 周，L ≈ 数周），用于排序而非承诺。

## 二、里程碑

### M0 规格定稿（S，已完成 2026-12-03）

**目标**：把设计文档变成可执行的规格，避免边写边改协议。

**交付**：协议消息表（请求 / 响应 / 事件）与 `proto_version`、能力位；差异状态机（四类差异 × 两模式 × 冲突三选项）；SQLite 表 schema（当前八张）；清单条目结构与路径编码规则。

**退出标准**：两个空实现按规格完成一次握手与清单交换的桩测试。

**注意**：只定消息与状态，不定内部结构，避免规格过细拖慢节奏。

### M1 协议与发现（M，已完成 2026-12-04）

**目标**：两台设备在同一 WiFi 下自动发现并建立加密连接。

**交付**：quinn 建连（自签证书 + SPKI 固定）；mdns-sd 注册、发现、接口变化重注册；连接仲裁（设备 ID 小者为 client）；会话恢复（PSK，1-RTT）；手动 IP 兜底；双 CLI 联调工具。

**退出标准**：自动发现并在数秒内建连；断开后免手动重连；两端同时发起只保留一条连接。

**决策点**：目标网络 UDP 实测结果决定是否降级 TCP + TLS（此时传输层需抽成可替换接口）——已于 2026-12-04 定案（第六节）。

**结果**：本机双进程与 Windows ↔ Debian 双向实测通过；`transport` 公共 API 已去除 `quinn` 类型，引擎与 CLI 不依赖 QUIC 具体实现。

### M2 配对与信任（S，已完成 2026-12-04）

**目标**：首次配对可信，此后免打扰。

**交付**：短码由 `HKDF(TLS exporter ‖ 双方公钥)` 派生并在双端展示比对；未配对设备只能触发配对，限速并设冷却；私钥写入系统安全存储；信任库持久化。

**退出标准**：首次配对成功；重启后免配对；模拟中间人时双端短码不一致；错误短码触发限速。

**结果**：`proto` 只追加 `PairConfirm`（tag 16，当时 `proto_version = 1` 不变；当前版本见 `doc/Protocol.md`）；限速为连续 5 次失败进冷却、30 秒起指数增长、封顶 15 分钟、成功清零；私钥在 Windows 入 DPAPI，`Debug` 隐藏私钥。

**边界**：Debian 私钥保护当时是 `0700` + `0600`，已由 M7b 升级为 Secret Service（见第六节）。

### M3 映射与清单（M，已完成 2026-12-04）

**目标**：映射双端一致，清单可交换。

**交付**：映射创建与删除、双端镜像（创建端拥有 `mapping_id` 与共享目录名称；对端存镜像行，首次检查变化时选择本地目录、同步模式并同时建立反向授权；M7o 起界面不再单列待接受）；授权与映射分离、撤销后降级显示；删除映射同事务撤销本端授权；完整列表对账 + 连续两次缺失护栏；目录代数 + 清单摘要；清单流式分块（512 条 / 1 MiB）带背压，接收侧写临时表。

**退出标准**：一端建映射，另一端出现镜像项；选择本机目录后可双向拉取（M7o 起界面首次检查变化时隐式完成选择）；一端删除映射，另一端在连续两次完整列表后删除镜像且本端授权已被撤销；10 万文件清单交换内存平稳（夹具快照）；代数未变时跳过清单交换（夹具快照）。

**边界**：非创建端不能单方删除或拒绝映射（镜像语义），要停止同步须由创建端删除；清单内容在 M3 由 `engine::ManifestSource` 夹具提供，真实扫描归 M4。

### M4 差异引擎（L，最高风险，已完成 2026-12-04）

**目标**：差异判定零误判——误判等于误删文件。

**交付**：全量扫描 + BLAKE3 哈希缓存；三级判定（快速判等 → 哈希 → 基线）；基线表；文件监听 + 脏文件增量重哈希；兜底全扫；模型对照测试与收敛性测试。

**退出标准**：随机文件系统操作序列与参考模型逐项一致；重复同步零变更；监听漏报能被兜底全扫纠正。

**纪律**：本阶段不接 UI，只用 CLI 与测试夹具；未通过不进入 M5。

**边界**：

- 哈希缓存命中要求 `size` 与 `mtime_ns` 完全一致（`doc/Database.md` 第 4 表）；mtime 容差只用于跨设备比较与时间戳保留，不参与本地缓存命中；
- 目录遍历每次刷新仍是全量（v1），"增量"只体现在重哈希；
- 扫描不完整（不可读目录 / 文件、无法表示的路径）时两种模式都拒绝发布清单与生成计划，比 `doc/Design.md` 允许宽松模式继续更保守，留待复核；
- 文件监听：Linux / Android 为 inotify，Windows 为 overlapped `ReadDirectoryChangesW`；队列溢出、watch 上限、目录不可读都靠全扫兜底；未实现 macOS。

### M5 传输引擎（M，已完成 2026-12-04）

**目标**：大文件可靠、可恢复、不写坏。

**交付**：断点续传（流内 offset 协商）；跨平台原子替换（Windows 用 `ReplaceFileW` / `MoveFileExW`）；mtime 保留；进度事件；拉取侧七条输入校验；落盘前哈希校验。

**退出标准**：1 GB 文件中断多次后内容完整；强制杀进程后无半文件；路径穿越与保留名 fuzz 全部拒绝。

**边界**：

- M5 只执行安全的 `Pull`（源端有、本机无）；覆盖、严格删除、冲突三选项需要回收站，归 M6；
- 临时文件固定放在 `.localsync/tmp`，与目标跨卷时替换失败（目标保持旧内容、临时文件保留）；
- 目录条目不保留 mtime，只保证文件 mtime；文件数据仍按文件串行发送（不做多文件并行读盘 / 写盘），"并发"只体现在请求预取与批量持久化。

**性能基线（2026-12-10）**：

命令与用例见 `doc/Dev.md` 第三节（`perf_transfer` 两个 `#[ignore]` 用例，`--release`，同机交替跑 3–5 轮取中位）。
本机（Windows / NTFS，进程内回环）：

| 场景 | 本轮开始前 | 本轮之后 | 结论 |
|---|---|---|---|
| 2000 × 32 KiB | 424–434 文件/s | 614–628 文件/s | +46%（交替 3 轮取中位 429 → 627）；其中 fsync 批量化单独量到 447 → 626 |
| 192 MiB 单文件 | 475–494 MiB/s | 428–472 MiB/s | 无变化（在噪声内） |

每文件固定成本实测（插桩，2000 × 32 KiB）：总计约 2.0 ms，其中 `PullTarget::prepare` 0.18 ms、
`FileSink::finish` 1.03 ms（其中 fsync 0.46 ms）、基线事务 0.04 ms，其余为控制往返与落盘前的创建 / 写入。

已落地：

- 数据面调参（单流收窗口 1.25 MiB → 4 MiB、连接窗口 16 MiB、MTU 1200 → 1452、初始 RTT 333 → 50 ms），
  回环上 `send_window` 放大与 BBR 都会变慢，均保持默认；依据见 `transport::Tuning` 的注释；
- 残留临时文件清理从“每个文件”改为“每映射根 60 秒一次”，单文件接口仍按间隔兜底；
- 数据面收帧复用同一块缓冲区，不再每帧分配 / 清零 1 MiB；
- **fsync 批量化**：原子替换与基线事务仍逐文件，`fsync` 交给阻塞线程池与后续传输重叠；
  哈希缓存延后到刷盘成功后才写，校验前有持久化屏障（`doc/Design.md`「持久化时机」）。断电语义：
  最多少量最近文件的缓存行缺失、需要下一轮重算，不会把未落盘的内容当成已同步；
- **请求流水线（`PIPELINED_TRANSFER`）**：双方都声明时拉取方预取 4 条 `FileOpen`，
  源端不再逐文件等 `FileDone`；顺序即身份、续传文件为栅栏、失败时清空预取再复用会话
  （`doc/Protocol.md` 第六节「流水线拉取」）。用例：`m5_pipeline` 四个 `#[tokio::test]`。

**待真机验证**：

1. 流水线的收益受 RTT 支配，回环（RTT < 0.2 ms）只能看到 +0～3%。按每文件省 1 RTT 估算，
   WiFi（RTT 5–10 ms、2000 个小文件）应显著高于此；必须在 Windows ↔ Debian / Android 真机上
   用同一对用例复测，并把结果补到上表。没有真机数据前不得宣称“小文件快 N 倍”。
2. 哈希缓存延后写的断电语义只在注入点测试过（`t2_crash`），真实断电（NTFS 掉电、ext4 掉电）
   的下次同步自愈行为需要在真机上做一次“写文件过程中强制断电”的验证。
3. 进度回调仍按 1 MiB 一次：1 GiB 中断用例依赖这个粒度，改成按时间节流会让“收到 1 MiB
   后断开”无法触发；要省这次事件得先改用例并重新论证 UI 刷新节奏。

### M6 同步模式（M，已完成 2026-12-04）

**目标**：两种模式语义正确，删除可恢复。

**交付**：严格模式执行（删除 + 回收站 + 阈值确认 + 方向互斥）；宽松模式执行（只增不删）；冲突三选项与终局；同步后一致性校验。

**退出标准**：模式 × 差异矩阵全绿；严格模式校验差异为零；宽松模式仅本地项不计入差异；回收站可撤销。

**语义**：G2 方向互斥、G3 阈值确认、待定与校验终局见 `doc/StateMachine.md` 第六节与 `doc/Design.md`；模式 × 差异矩阵见 `crates/engine/tests/m6_modes.rs`。

**边界**：

- 严格会话的租约是进程内状态，未引入协议消息；CLI 的 `pull` 不 accept 入站连接，`Busy` 退让分支留给全双工会话；
- 过期清理由 `trash_index` 行驱动，没有索引行的孤儿文件不自动清扫；
- 同一数据目录仍不支持并发 CLI 进程。

### M7 桌面 UI（L，进行中：2026-12-07）

**目标**：不看日志完成一次完整同步。

**交付**：Slint 三平台构建（先 Windows + Debian）；设备列表与配对；映射管理与授权；渐进式差异视图；同步进度；冲突处理；回收站与撤销。

**退出标准**：真实目录完成一次同步，冲突与删除均可在界面内处理完毕。

**切片**（顺序即依赖）：

| 切片 | 内容 | 前置 | 状态 |
|---|---|---|---|
| M7a | 引擎用户面：预演 / 执行拆分、命令 / 事件通道、会话宿主 | — | 已完成（2026-12-04） |
| M7b | `crates/ui` Slint 骨架，Windows + Debian 构建跑通 | M7a | 已完成（2026-12-05） |
| M7c | 设备列表、发现、配对与信任展示 | M7b | 功能完成（2026-12-05）；系统内视觉验收并入 M7f |
| M7d | 映射管理 / 授权、差异预演视图、同步进度 | M7c | 功能完成（2026-12-05）；同上 |
| M7e | 冲突三选项、严格删除确认、回收站撤销、真实双机验收 | M7d | 本机 A+B 验收通过；Debian 双机完整重跑待执行 |
| M7f | 视觉与交互打磨：主题、状态设计、中文排版、高 DPI、深色模式 | M7e | 实现完成（2026-12-06）；系统内视觉清单待执行 |
| M7n | 入站配对请求常驻化与同时配对仲裁 | M7m | 实现完成（2026-12-07） |
| M7o | 设备详情只展示对方共享目录；去掉待接受 / 就绪状态与独立接受步骤，首次检查变化时隐式选择本机目录 | M7n | 实现完成（2026-12-08） |
| M7p | 目录 / 关系模型（schema v5）：一个目录一份扫描、哈希、快照与监听；共享目录与镜像可互相复用同一目录；授权按关系、回收站按目录；严格租约按目录 | M7o | 实现完成（2026-12-08） |
| M7q | 会话双向：出站与入站两侧都服务对端请求，任一端可在同一会话上发起预演 / 执行 | M7p | 实现完成（2026-12-09） |
| M7r | 断开收敛：对账 / 预演 / 只读服务中响应断开；所有已连接路径必发 `Disconnected`；空闲断开请求回终态 | M7q | 实现完成（2026-12-09） |
| M7s | 连接超时与失败提示：拨号与握手共 8 秒时限，离线对端回可读错误；连到非已配对设备时给出区分性提示；失败只留一条通知，不叠同文 Toast，通知可手动关闭且不被发现刷新冲掉；提示改为不占布局的悬浮卡（出现 / 关闭不推动页面），图标与文字共用中线 | M7r | 实现完成（2026-12-09） |
| M7t | 「按名称判断变化」按次开关（检查变化按钮上方）：同路径同类型即视为一致、不校验内容；不写基线、不改变删除与类型变化规则；预演面板标注口径并在切回哈希口径后重新暴露内容差异 | M7s | 实现完成（2026-12-09） |
| M7u | 按名称口径留痕与折叠碰撞安全：终局摘要标注「未校验内容」、镜像模式提示删除仍生效；`sync_log.content_verified` 记录口径（schema v6）；碰撞条目保留在清单、计划整键跳过、`FileOpen` 拒绝碰撞键 | M7t | 实现完成（2026-12-09） |
| M7v | 在线状态实时化：mDNS 事件由常驻发现泵持续消费并在变化时直接下发 `Peers`，会话 / 对账 / 预演 / 传输期间不再停更；正常退出先发 goodbye（TTL=0）再关闭发现，对端约 1 秒内看到下线 | M7u | 实现完成（2026-12-09） |
| M7w | 突发离线感知：`mdns-sd` 0.13.11 → 0.22.1，用公开的 `set_host_ttl` 把本机 SRV/A 广告 TTL 压到 30 秒（PTR/TXT 保持默认）；浏览队列 10 → 1000；`shutdown` 清理阶段自动补发 goodbye | M7v | 实现完成（2026-12-09）；三端运行时复测待执行 |
| M7x | 本机设备名可修改：本机页身份卡片显示设备名与「修改」入口；改名存本机 `settings.device_name`（schema v7），重启优先于默认值，后续握手向对端广播新名字，已建立的会话与 mDNS 实例名不变；设备列表首字母头像的字符在方块内水平 / 垂直居中 | M7w | 实现完成（2026-12-09） |
| M7y | 对方共享目录文件结构：点击设备详情中的映射行只读拉取对端清单，在目录卡片内按层级展开 / 收起；未选择本机目录也可浏览，连接 / 同步后自动刷新，读取失败只在卡片内提示 | M7x | 实现完成（2026-12-10） |
| M7z | 关系级忽略：文件结构面板逐行“忽略 / 取消”（规则落本机 `ignore_rules`，schema v8），并可按“全部 / 已忽略”过滤展示（全部不显示已忽略文件）；目录规则覆盖整棵子树，前缀按 `/` 分段；预演、执行与校验跳过命中项，被忽略条目仍留在发布清单以避免对端误删；包含忽略内容的父目录不整体删除；规则不跨设备同步 | M7y | 实现完成（2026-12-10） |
| M7aa | 文件结构卡片默认折叠：选中目录后只显示标题与清单汇总，点标题（或 Space / Return）展开 / 收起；展开后仍按根级 / 子目录逐层浏览，切换目录或离开详情回到折叠，忽略与过滤行为不变 | M7z | 实现完成（2026-12-10） |
| M7ab | 会话内共享目录列表实时化：新增 `MappingsChanged` 事件与 `MAPPINGS_NOTIFY` 能力位（协议只增不改），共享 / 映射集合、名称或授权变化提交后去抖通知对端；对端仅在设备详情可见时空闲点重新对账，不可见时延迟到进入详情，避免为不可见变更触发源端全量扫描；删除仍按连续两次完整列表缺失收敛，旧对端保持下一轮对账 | M7aa | 实现完成（2026-12-10） |
| M7ac | 跨卷边界：回收站 / 冲突归档 / 撤销恢复全部只用同卷 `rename`，探测到映射根内的嵌套挂载点时直接拒绝并点名真正在根外卷上的那一侧（条目 / 保留区 / 两侧），不做复制兜底；扫描对跨卷目录记一条 `OtherVolume` 问题但保留条目、不阻断完整性；选择本机目录时预检 `.localsync`（同名文件 / 符号链接 / 根外卷）当场给出可照做的说明；拉取在开始传输前就比对卷标识，不把整文件传完才在原子替换处失败；Windows 的目录联接 / 卷挂载点由已有的链接拒绝覆盖 | M7ab | 实现完成（2026-12-11） |
| M7ad | 文件结构多选与固定操作栏：逐行“忽略 / 取消”改为面板顶部固定的“全选 / 忽略 / 取消忽略”，行左侧勾选框支持文件与文件夹混合多选；选择只作用于当前过滤器可见行，切换过滤器或收起目录会清掉隐藏选择；批量忽略折叠被选中祖先覆盖的后代路径，已忽略视图只允许规则行取消 | M7ac | 实现完成（2026-12-11） |
| M7ae | 文件结构面板紧凑化：过滤器与“全选 / 忽略 / 恢复”合并为单行，固定动作位只显示当前过滤器对应的一个动作，已选数量并入标题汇总，卡片内边距收紧；按钮统一使用移动端短文案（忽略 / 恢复），不额外增加列表高度上限，把释放的纵向空间留给文件结构本身 | M7ad | 实现完成（2026-12-11） |
| M7af | 回收站多选批量恢复：行内“恢复”改为顶部固定“全选 / 恢复”，行左侧勾选框只允许可恢复条目勾选，不可恢复行保留“目标已存在”并说明原因；批量命令一次提交多条 `TrashRestore`，同映射内父目录覆盖的子项折叠、跨映射同名路径分别处理；页头显示已选数量，卡片内边距与行高收紧 | M7ae | 实现完成（2026-12-11） |
| M7ag | 回收站规模可用性：目录总览 → 条目列表两级结构，总览只列目录（条数、已知大小、最近删除、过期数）；7 天内 / 30 天内 / 不限 / 到期优先时间范围与路径搜索，条目列表支持“全部 / 可恢复 / 不可恢复”状态过滤与最近 / 最早 / 最大 / 剩余时间排序；列表阶段零文件系统探测，状态按当前可见行经 `TrashClassify` / `TrashStates` 回填；条目按 200 条、目录按 50 个本地分页并可“加载更多”；恢复前确认提交条数，结果按成功 / 失败数经 `TrashRestored` 反馈；进入回收站页先清理过期条目；导航徽标改用 `TrashCounts`，不依赖打开页签；页头固定高度、搜索 / 筛选入口 / 刷新并进一行，时间 / 状态 / 排序收进筛选面板，提供“到期优先”（到期升序、临期置顶），恢复与清除改为勾选后出现的底部悬浮条，目录内把根路径 / 条数 / 大小 / “N 项 7 天内到期”并入列表头，桌面条目单行、移动端两行，倒计时按剩余小时 / 天数使用分级徽标并定宽右对齐，数值槽分离；路径按父目录灰 / 文件名深分层；列表右侧留安全边距；表头全选改为与行内复选框严格对齐的复选框 + 竖分隔线；恢复确认改为标题行计数胶囊 + 固定三列明细（5 行后内部滚动、面板封顶），跳过项标黄并在标题旁警示，页脚说明与按钮同一行 | M7af | 实现完成（2026-12-11） |

**当前状态（2026-12-11）**：M7 桌面端设备中心与同步闭环可用（发现 / 配对、信任列表、共享目录、映射、预演、执行、冲突、回收站）；M7n 补齐入站配对请求常驻化、同时配对仲裁和配对后自动连接；M7o 将设备详情收敛为只展示对方共享目录，本机目录在首次检查变化时隐式选择，不再出现待接受 / 就绪状态或独立接受按钮；M7p 把持久化收敛为目录 + 关系，允许同一本机目录同时被共享和镜像，扫描 / 哈希 / 快照 / 监听按目录共享；M7q 让会话双向，连接由对方发起时本机同样可以预演与执行；M7r 收敛断开状态，修复一方断开后另一方仍显示已连接、以及界面停在「正在断开」的问题；M7s 给连接加了 8 秒时限，对端离线时不再等满 QUIC 空闲上限（60 s）才报错，失败只留一条可手动关闭的页内通知（不再同时弹 Toast，也不会被设备发现刷新冲掉）；M7t 在「检查变化」上方加了「按名称判断变化」按次开关：同名同路径且同类型按一致处理（不校验内容），该口径不写基线、不改变删除与类型变化规则，面板会明确标注，切回哈希口径后内容差异仍会重新暴露；M7u 让按名称口径的结论可追溯（预演提示、终局摘要、`sync_log.content_verified`），并修掉折叠碰撞条目被静默剔出清单、导致对端镜像误删同名文件的风险；预演面板统计改为按逐行动作归类，修掉「将变化」直接相加引擎重叠计数（`pulls` 含覆盖、`pending` 含冲突）导致的虚高；M7v 把在线状态与会话解耦：发现事件由常驻泵持续消费并在变化时直接下发 `Peers`，修复宿主在会话 / 长操作期间停读 mDNS 导致的在线状态停更与守护线程阻塞；正常退出改为先发 goodbye 再关闭发现，对端约 1 秒内看到下线（断网 / 强杀仍等 SRV/A 的 120 秒 TTL）；M7w 升级 `mdns-sd` 到 0.22.1，把本机 SRV/A 广告 TTL 压到 30 秒，突发离线实测 30.0 秒被发现，浏览队列同时从 10 条提升到 1000 条。本机设备名此前固定取系统主机名且不可改；M7x 让本机页身份卡片可以改名，名字落 `settings` 表（schema v7，只增表），重启优先于默认值，改名后后续握手广播新名字，已建立的会话与 mDNS 实例名（只含设备 ID 前缀）不变。设备列表的首字母头像此前的字符贴顶，M7x 让它在方块内水平 / 垂直居中；M7y 让设备详情里的对方共享目录可以直接展开成文件结构：点击映射行后只读拉取对端清单，不要求本机已选择目录，不写本机目标目录；连接建立与同步完成后自动刷新，读取失败只在目录卡片内提示，根级默认展开、子目录按需展开，一次最多渲染 5000 行。M7z 让文件结构面板的每一行可以“忽略 / 取消”，并可在“全部 / 已忽略”之间切换展示（“全部”不显示已忽略文件；过滤器只改列表，汇总口径不变；已忽略视图保留通向规则的父目录，只提供“取消”而不再显示“忽略”按钮）：规则按映射存在本机 `ignore_rules` 表（schema v8），目录规则覆盖整棵子树，`cache` 不会误伤 `cache2`；预演、执行与同步后校验都跳过命中条目，修改规则会作废当前预演；被忽略的本机条目仍留在发布清单里，避免对端严格模式把“清单里没有”当成源端不存在而误删；包含被忽略内容的父目录不会整体移入回收站，未忽略的兄弟项照常处理。M7aa 把“对方目录”文件结构卡片改为默认折叠：只显示标题与本次清单汇总，点标题（或 Space / Return）展开 / 收起，切换目录或离开详情回到折叠；展开后仍按根级 / 子目录逐层浏览，忽略与过滤行为不变。M7ab 让会话内的共享目录列表实时化：双方都声明 `MAPPINGS_NOTIFY` 时，共享 / 映射的集合、名称或授权变化在同事务提交后去抖发送 `MappingsChanged`，对端在设备详情可见时于空闲点重新对账；不在详情页时只置过期、进入详情再拉，避免为不可见的列表变化触发源端全量扫描；删除仍按连续两次完整列表缺失收敛（刷新会自动补齐第二轮），旧对端仍在下一轮会话对账时看到变化。M7ac 给回收站补上“同卷”这一前提：回收站、冲突归档与撤销恢复都只靠同卷 `rename`，探测到映射根内的嵌套挂载点（Unix bind mount / 单独分区）时直接拒绝并点名真正在根外卷上的那一侧，不做复制兜底；扫描对跨卷目录只记一条 `OtherVolume` 问题，既不剔除条目（否则对端严格模式会把“清单里没有”当成源端不存在而误删自己的副本），也不置 `complete = false`（否则一个无关挂载点会连带宽松模式一起失败）。选择本机目录（创建共享 / 接受镜像 / 改目录）时会先看 `.localsync`：同名普通文件、符号链接、根外卷三种情况都在选定时就说清“挡了什么、怎么办”，而不是等到第一次删除或拉取才报 `父路径不是目录`；拉取也在开始传输前比对卷标识，不把整文件传完才在原子替换处失败。Windows 本来就被链接拒绝覆盖：`symlink_metadata` 对目录联接返回 `is_symlink = true`，已实测。M7ad 把文件结构的忽略入口从逐行按钮改为顶部固定操作栏：勾选框支持文件与文件夹混合多选，“全选”只选当前可见且可操作的行，“忽略 / 取消忽略”按过滤器只启用一个；切换过滤器或收起目录会清除不再可见的选择，批量忽略会折叠被选中祖先覆盖的后代路径，避免为一个目录下的每个文件重复写规则。M7ae 继续压缩面板本身的占用：过滤器与批量按钮合并到同一行，已选数量并入“对方目录”标题汇总，卡片内边距收紧；固定动作位只显示当前过滤器对应的一个动作，文案统一为移动端短标签“忽略 / 恢复”，不增加列表高度上限，把释放的空间留给文件结构。M7af 把回收站改成同款批量交互：行内单条恢复改为顶部固定“全选 / 恢复”，可恢复条目才可勾选，目标已存在的行保留原因徽标；页头显示已选数量，批量命令一次提交多条恢复，同一映射内父目录覆盖的子项折叠、跨映射同名路径分别处理。M7ag 把回收站从一张平铺列表改成目录总览 → 目录内条目：总览只列目录与条数 / 已知大小 / 最近删除 / 过期数，进入目录后才按 200 条分页渲染，目录总览按 50 个分页；两级都支持 7 天 / 30 天 / 全部与路径搜索，条目列表另有状态过滤（全部 / 可恢复 / 不可恢复）与最近 / 最早 / 最大排序。列表阶段不再逐条 `symlink_metadata`，只对当前可见行经 `TrashClassify` 回填状态，`TrashStates` 到达后刷新徽标与可勾选数量；导航徽标改为 `TrashCounts`，启动、同步结束与恢复后即时更新。恢复前新增确认框显示提交条数，宿主用 `TrashRestored` 回报成功 / 失败数；进入回收站页会先清理过期条目，仍保持“先删文件、后删索引行”。页头改为固定高度；搜索、筛选入口、刷新图标合并到一行，时间 / 状态 / 排序全部收进筛选面板；恢复 / 清除只在勾选后以底部悬浮条出现；目录内把核心条数 / 大小、可展开的预警胶囊与公共路径前缀并入列表头，桌面条目单行、移动端两行，元数据右对齐，倒计时 <24h 显示小时并用危险色、1–7 天警告色、>7 天中性色，徽标定宽右对齐、前缀弱化且数值槽定宽；元数据去掉重复的“删除”与“文件”，路径拆成灰色父目录 / 深色文件名，右侧固定元数据与状态 / 倒计时列并留安全边距；表头全选复选框与行内复选框对齐并带竖分隔线；行改为平铺 + 发丝线，去掉圆角 / 描边 / 行间隙；移动端状态与倒计时合并到右侧同一列；窄屏隐藏竖向滚动条；恢复确认把恢复 / 跳过数压成标题行两枚小胶囊，明细固定图标 / 路径 / 结果三列，跳过项标黄并在标题旁显示警示图标；页脚安全说明与按钮同一行，仅保留“不覆盖任何现有文件”。未完成项见阻塞项。

**M7v 证据（2026-12-09）**：`cargo test --workspace --offline` 440 passed / 0 failed / 5 ignored；`cargo test -p localsync-engine --offline discovery_pump` 4 passed；`cargo test -p localsync-engine --test m7_host --offline` 22 passed；`cargo test -p localsync-discovery --offline stop_goodbye -- --ignored` 1 passed；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR`）通过。关键用例：`discovery_pump::tests::pump_drains_more_events_than_the_mdns_channel_capacity`（源通道容量 4、宿主不读事件时 32 条全部抽干，地址可查；修复前宿主在会话 / 对账 / 传输期间不读浏览通道，超过 10 条后 mdns-sd 守护线程阻塞）、`discovery_pump::tests::repeated_resolution_is_not_republished_and_removal_clears_the_peer`（同一对端重复解析不产生中间 `Peers`，移除后清空）、`discovery_pump::tests::interface_change_reregisters_without_waiting_for_a_new_peer`、`discovery_pump::tests::closed_discovery_channel_stops_the_pump`、`m7_host::shutdown_reports_terminal_event`（`Shutdown` 命令在会话 / 对账 / 配对中被消费后仍补发终态）、`discovery::tests::stop_goodbye_is_observed_by_peers_within_seconds`（`stop()` 后 5 秒内收到 `ServiceRemoved`；修复前同场景实测 120.01 秒，先 `unregister` 为 1.13 秒）。

**M7w 证据（2026-12-09）**：`cargo test --workspace --offline` 441 passed / 0 failed / 7 ignored；`cargo test -p localsync-discovery --offline` 8 passed / 3 ignored（含 `abrupt_offline` 的 2 个 ignored）；`cargo test -p localsync-discovery --test abrupt_offline --offline -- --ignored --nocapture` 2 passed（helper + 父断言；子进程注册后被强杀，观察端 **30.0026 s** 收到 `ServiceRemoved`，修复前同场景为 120.01 s）；`cargo test -p localsync-discovery --offline stop_goodbye -- --ignored` 1 passed（1.80 s）；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline` 通过。关键用例：`discovery::tests::advertisement_uses_short_host_ttl_for_fast_offline_detection`（SRV/A 30 秒、PTR/TXT 4500 秒）、`discovery::tests::stop_goodbye_is_observed_by_peers_within_seconds`（升级后 `shutdown` 清理阶段也会自动补发 goodbye，显式 `unregister` 仍保留以拿到确定发送结果）。

**M7x 证据（2026-12-09）**：`cargo test --workspace --offline` 451 passed / 0 failed / 7 ignored；`cargo test -p localsync-ui --offline` 86 passed / 3 ignored；`cargo test -p localsync-store --offline` 50 passed；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`store::settings::tests::device_name_round_trips`、`store::settings::tests::device_name_rejects_empty_long_or_control_names`、`store::settings::tests::settings_survive_reopen`（重开数据库后仍是新名字）、`store::schema::tests::v1_database_migrates_to_current_version`（v1 一路迁到 v7，表清单含 `settings`）、`store::schema::tests::v6_database_gains_the_settings_table`（v6 库补表且不写默认值）、`m7_host::device_name_change_reaches_the_peer_and_survives_restart`（对端在下一次握手拿到新名字、已建立会话不受影响、同一数据目录重启后仍是新名字）、`ui::edit_device_name_opens_the_dialog_with_the_current_name`、`ui::device_name_dialog_trims_and_rejects_invalid_input`（去掉首尾空白；空名 / 超 64 字节 / 控制字符拒绝）、`ui::device_name_event_updates_the_row_and_closes_the_dialog`、`ui::device_avatar_initial_is_centered_in_its_block`（去掉垂直居中后该用例失败：块中心 289，墨水中心 280，垂直偏 9px）。

**M7y 证据（2026-12-10）**：`cargo test --workspace --offline` 464 passed / 0 failed / 9 ignored；`cargo test -p localsync-engine --test m7_host --offline` 24 passed；`cargo test -p localsync-ui --offline` 88 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`m7_host::browse_reads_peer_tree_before_local_root_is_chosen`（未接受映射、未选择本机目录时读取到 `readme.txt` / `docs/nested/note.txt`，目标目录零写入）、`ui::remote_tree_rows_expand_collapse_and_count`（根级目录优先、默认折叠、展开后层级与计数正确）、`ui::remote_files_event_fills_the_selected_mapping_only`（当前映射的清单填充卡片，迟到的其他映射事件不覆盖）。

**M7z 证据（2026-12-10）**：`cargo test --workspace --offline` 481 passed / 0 failed / 9 ignored；`cargo test -p localsync-engine --test m7_host --offline` 25 passed；`cargo test -p localsync-ui --offline` 91 passed / 3 ignored；`cargo test -p localsync-store --offline` 54 passed；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`m7_host::ignore_rules_skip_a_subtree_and_survive_preview_execute`（忽略 `cache` 后 `cache/secret.bin` 不拉取、`cache2.txt` 不受影响；取消忽略后重新预演并拉到 `cache/secret.bin`；两次执行都校验一致）、`diff::merge::tests::ancestor_of_an_ignored_path_is_not_deleted`（规则在 `build/tmp` 时父目录 `build` 不整体入回收站，只删未忽略的兄弟文件）、`diff::merge::tests::ignored_folder_does_not_match_a_sibling_with_the_same_prefix`、`diff::ignore::tests::ancestor_is_told_apart_from_ignored_content`（祖先目录与忽略子树分开判定）、`diff::ignore::tests::nested_rules_collapse_even_with_a_sibling_between_them`（排序后仍能识别祖先规则，避免冗余子规则）、`diff::ignore::tests::covering_ancestor_is_reported_for_nested_keys`（父子规则同时存在时只按父规则生效）、`store::ignore::tests::rules_round_trip_and_are_idempotent`（同键重复添加不产生第二行）、`store::ignore::tests::rules_are_scoped_to_the_mapping_and_cascade_on_delete`、`store::schema::tests::v7_database_gains_the_ignore_rules_table`（v7 库补表且不写默认规则）、`ui::remote_tree_marks_ignored_entries_and_their_ancestors`（父目录标“含忽略项”，规则行可取消，子项继承但不可单独取消）、`ui::remote_tree_filters_by_ignored_state_and_keeps_ancestors`（“全部”隐藏规则子树、“已忽略”只留规则与父目录，汇总仍按完整清单统计）、`ui::remote_filter_drives_rows_summary_and_empty_text`（过滤器驱动行列表、汇总与空态文案）。

**M7aa 证据（2026-12-10）**：`cargo test --workspace --offline` 482 passed / 0 failed / 9 ignored；`cargo test -p localsync-ui --offline` 92 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`ui::remote_panel_defaults_collapsed_and_toggles_without_dropping_rows`（选中映射后 `remote-open` 为 false、清单仍已就绪；展开 / 收起只改可见性不重建行；离开详情后回到折叠）。

**M7ac 证据（2026-12-11）**：`cargo test --workspace --offline` 499 passed / 0 failed / 9 ignored；`cargo test -p localsync-platform --offline` 28 passed；`cargo test -p localsync-fs --offline` 28 + 13 passed（lib + 集成）；`cargo test -p localsync-engine --test m4_scanning --offline` 11 passed；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo fmt --all -- --check` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`platform::transfer::tests::volumes_differ_only_reports_two_known_different_ids`（只有两侧都拿得到卷标识且不相等才算跨卷）、`platform::transfer::tests::volume_id_is_uniform_inside_one_directory`（Unix 断言 `Some`、Windows 断言 `None`，钉住“Windows 靠链接拒绝”）、`fs::transfer::tests::volume_check_names_the_side_outside_the_root_volume`（注入卷标识逐条断言：条目在根外 → 点名条目并给忽略规则；`.localsync` 在根外 → 点名保留区；两侧都在根外 → 两个路径都点名）、`fs::transfer::tests::reserved_area_must_be_a_plain_directory`（不存在放过、同名文件拒绝并说明“改名或移走”、普通目录含 `trash/` 子区通过）、`fs::transfer::tests::reserved_area_rejects_a_symlinked_excluded_directory`（`.localsync` 是符号链接时要求换回普通目录）、`fs::transfer::tests::pull_target_explains_a_blocked_localsync_area`（拉取预检同样是可照做的说明）、`fs::trash::tests::a_file_named_localsync_is_explained_at_move_time`（移动条目时报的是 `.localsync` 占位，而不是“父路径不是目录”）、`fs::trash::tests::same_volume_entries_keep_using_rename_only`（时间戳目录里只有元数据与原路径结构，没有 `.part` 之类复制暂存）、`scan::other_volume_issue_never_blocks_completeness`、`scan::a_single_volume_root_reports_no_other_volume_issue`、`m4_scanning::choosing_a_directory_explains_a_blocked_localsync_area`（创建共享与接受镜像在选目录时就被拒绝，换成普通目录后通过）。该轮新增 5 个用例（其中符号链接那条是 `cfg(unix)`，Windows 上 4 个，故总数 495 → 499）；真实的嵌套挂载点仍只能在真机上验（见 `doc/Testing.md`「跨卷（嵌套挂载点）的测试边界」）。

**M7ag 证据（2026-12-11）**：`cargo test --workspace --offline` 512 passed / 0 failed / 10 ignored；`cargo test -p localsync-ui --offline` 103 passed / 4 ignored；`cargo test -p localsync-engine --test m7_host --offline` 30 passed；`cargo test -p localsync-store --offline` 55 passed；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo fmt --all -- --check` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`ui::trash_group_rows_aggregate_by_directory_and_filter`（按目录聚合并显示条数 / 已知大小 / 位置；列表阶段状态为“待校验”，状态过滤为“可恢复”时未校验行仍排队校验而非永久隐藏；状态回填后可勾选与原因徽标正确）、`ui::trash_pages_limit_rendered_rows_and_groups`（条目默认 200、目录默认 50，超出时“加载更多”标记为真）、`ui::trash_selection_skips_blocked_and_collapses_ancestors`（目标已存在与不在当前目录的行不可勾选；同一目录父目录覆盖子项折叠、不同目录同名路径分别保留）、`ui::trash_restore_dialog_counts_only_selectable_rows`（确认框只统计可恢复选择，明细行含“将恢复”）、`ui::trash_restore_dialog_marks_skipped_rows_and_warns`（选中行状态变化后，跳过项标黄、明细含“目标已存在 / 副本缺失”，标题警示计数正确）、`ui::trash_events_replace_the_matching_snapshot`（刷新整体替换，不与旧分组合并；`TrashCounts` 只更新徽标、不要求先加载列表）、`ui::trash_countdown_tones_track_the_retention_window`（已过期 / 不足 1 小时 / 剩 5 小时用危险色，剩 1–7 天用警告色，剩 20 天用中性色）、`ui::trash_expiring_sort_puts_urgent_rows_first`（按到期时间升序，2 小时后到期排在 5 天与 20 天之前）、`ui::trash_rows_split_path_and_countdown_columns`（路径拆成父目录 / 文件名，文件条目不含“文件”，倒计时前缀 / 数值 / 单位分离）、`ui::trash_common_prefix_collapses_repeated_directories`（公共目录前缀折叠后，行内只保留剩余路径）、`m7_host::startup_reports_trash_counts_without_listing`（启动即下发计数事件，空回收站为 0）、`engine::transfer::tests::cleanup_expired_trash_all_removes_only_expired_entries`（进入页面清理只删过期文件、保留未过期条目与索引）、`m7_host::strict_sync_trash_can_be_listed_and_restored_over_the_channel`（列表不探测、按需 `TrashClassify` 得到可恢复 / 目标已存在，批量恢复后收到 `TrashRestored` 成功数）、`store::trash::tests::directories_with_trash_and_pending_count_are_scoped`（待恢复目录 / 计数 / 批量按 ID 查询按目录隔离）。

**M7af 证据（2026-12-11）**：`cargo test --workspace --offline` 502 passed / 0 failed / 10 ignored；`cargo test -p localsync-ui --offline` 96 passed / 4 ignored；`cargo test -p localsync-engine --test m7_host --offline` 29 passed；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo fmt --all -- --check` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`ui::trash_selection_skips_unrestorable_and_collapses_ancestors`（目标已存在行不可勾选；全选只覆盖可恢复行；同映射父目录覆盖子项，跨映射同名路径分别保留）、`m7_host::strict_sync_trash_can_be_listed_and_restored_over_the_channel`（两条严格删除记录用一条 `TrashRestore` 命令批量恢复，文件内容与回收站清空均正确）。

**M7ae 证据（2026-12-11）**：`cargo test --workspace --offline` 501 passed / 0 failed / 10 ignored；`cargo test -p localsync-ui --offline` 95 passed / 4 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo fmt --all -- --check` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`ui::remote_selection_is_scoped_to_the_filter_and_visible_rows`（选择数量进入标题汇总后，全选、收起目录、切换过滤器与已忽略视图的规则选择仍按原语义工作）。

**M7ad 证据（2026-12-11）**：`cargo test --workspace --offline` 501 passed / 0 failed / 10 ignored；`cargo test -p localsync-ui --offline` 95 passed / 4 ignored；`cargo test -p localsync-engine --test m7_host --offline` 29 passed；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo fmt --all -- --check` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`ui::remote_selection_is_scoped_to_the_filter_and_visible_rows`（全部视图可勾选 / 全选、收起目录清掉后代选择、切换过滤器清空；已忽略视图祖先不可勾选，规则行可勾选且批量取消只提交规则路径）、`ui::batch_ignore_collapses_selected_descendants`（选中祖先时省略后代与重复路径）、`ui::remote_tree_marks_ignored_entries_and_their_ancestors`（`selectable` 随过滤器变化，父规则覆盖的子项不可取消）、`m7_host::ignore_rules_skip_a_subtree_and_survive_preview_execute`（批量 `SetIgnore` 仍保持忽略 / 取消后的预演与同步行为）。

**M7ab 证据（2026-12-10）**：`cargo test --workspace --offline` 489 passed / 0 failed / 9 ignored；`cargo test -p localsync-engine --test m7_host --offline` 29 passed；`cargo test -p localsync-engine --test m3_manifest --offline` 9 passed；`cargo test -p localsync-proto --offline` 49 passed（lib 44 + 集成 5）；`cargo test -p localsync-store --offline` 54 passed；`cargo test -p localsync-ui --offline` 93 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo fmt --all -- --check` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR` / `ANDROID_D8_JAR`）通过。关键用例：`m7_host::share_added_mid_session_reaches_peer_without_reconnect`（B 停在 A 设备详情时，A 新增共享在会话内到达 B，无需重连）、`m7_host::listing_change_is_pulled_lazily_when_detail_opens`（不在详情页时只置过期，1.2 秒内不产生映射事件；进入详情后补拉）、`m7_host::share_deleted_mid_session_removes_mirror_without_reconnect`（删除后两轮完整列表确认缺失，镜像在同一会话内消失）、`m7_host::mappings_notice_is_gated_by_capability`（旧对端未声明 `MAPPINGS_NOTIFY` 时不发通知，会话保持可用，下一次对账包含新共享）、`m3_manifest::mappings_changed_during_manifest_fetch_is_absorbed`（等待清单期间收到事件不打断交换，事件被记为过期）、`proto::codec::tests::every_variant_roundtrips_through_a_frame`（17 个变体，含 tag 17）、`proto::version::tests::mappings_notify_is_optional_and_negotiated_by_intersection`、`store::mappings::tests::accepted_mirror_survives_one_miss_and_is_deleted_on_second`（新增 `missing` 计数）、`ui::mappings_event_adds_remote_row_without_reconnect`（事件到达即增行 / 删行并清理选择）。

**预演统计修正证据（2026-12-09）**：`cargo test -p localsync-ui --offline` 81 passed / 3 ignored；`cargo test --workspace --offline` 435 passed / 0 failed / 4 ignored。关键用例：`ui::preview_counts_come_from_distinct_rows`（7 行差异 → 全部 7 / 将变化 6 / 新增 1 / 更新 1 / 删除 1 / 待处理 3，且与状态行、悬停口径一致；故意传入重叠且不一致的宿主统计仍以逐行数据为准）。

**M7t 证据**：`cargo test --workspace --offline` 427 passed / 0 failed / 4 ignored；`cargo test -p localsync-ui --offline` 78 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR`）通过。关键用例：`m7_preview::name_only_preview_skips_content_and_never_writes_a_baseline`（按名称预演零拉取、零基线，切回哈希口径仍是冲突）、`diff::classify::tests::name_only_treats_same_path_and_kind_as_same`、`diff::merge::tests::name_only_treats_path_variants_as_the_same_file`、`m7_host::conflict_choices_round_trip_through_the_channel`（预演按名称口径透传，冲突数为 0）、`ui::name_only_preview_is_forwarded_and_flagged_in_the_panel`、`ui::name_only_switch_aligns_with_the_preview_button`（滑块开关在左、说明在右；开关左缘与按钮左缘像素对齐，标题 / 说明左缘对齐，点击可切换）、`ui::first_preview_implicitly_selects_root_then_previews`（按名称口径随命令下发）。

**M7u 证据**：`cargo test --workspace --offline` 432 passed / 0 failed / 4 ignored；`cargo test -p localsync-ui --offline` 78 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR`）通过。关键用例：`m7_preview::name_only_strict_still_trashes_local_only_files`（按名称口径 + 镜像模式仍入回收站，`sync_log.content_verified = false`）、`scan::collision_is_reported_and_entries_are_kept`（unix 大小写 / Windows 尾随点同键两条保留在清单）、`m4_scanning::case_collision_is_kept_in_manifest_and_skipped_by_plan`（计划整键跳过，零删除零拉取）、`engine::local::tests::collided_keys_refuse_entry_lookup`、`store::log::tests::name_only_sessions_record_unverified_content`、`store::schema::tests::v1_database_migrates_to_current_version`（v6 补列，历史会话默认已校验）、`ui::name_only_preview_is_forwarded_and_flagged_in_the_panel`（镜像提示与终局摘要标注「未校验内容」）。

**M7s 证据**：`cargo test --workspace --offline` 418 passed / 0 failed / 4 ignored；`cargo test -p localsync-engine --test m7_host --offline` 21 passed；`cargo test -p localsync-ui --offline` 76 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过。关键用例：`m7_host::connecting_to_an_offline_peer_reports_timeout_before_idle_limit`（对端离线时 8.0 s 内回中文错误，修复前要等满 QUIC 空闲上限）、`m7_host::untrusted_peer_is_rejected`（旧地址连到非已配对设备仍被信任闸门拒绝）、`ui::connect_failure_uses_the_notice_bar_without_a_second_toast`（同一失败不再同时出通知条与 Toast）、`ui::dismissing_notice_restores_idle_status`（× 关闭后回到真实空闲状态）、`ui::error_notice_survives_discovery_churn`（错误不被 mDNS 设备进出冲掉）、`ui::notice_icon_and_text_share_a_vertical_center`（图标与文字共用中线，修复前图标贴顶差 3.5px）、`ui::notice_overlay_does_not_shift_page_content`（提示出现 / 关闭都不改变页面内容位置）。

**M7r 证据**：`cargo test --workspace --offline` 413 passed / 0 failed / 4 ignored；`cargo test -p localsync-ui --offline` 72 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过。关键用例：`m7_host::disconnect_during_reconcile_ends_session_and_reports_terminal_state`、`m7_host::peer_loss_during_reconcile_reports_disconnected`（两者在修复前分别超时 / 只报错不发终态）、`m7_preview::abort_prepare_releases_strict_lease_without_prepared_result`。

**M7q 证据**：`cargo test --workspace --offline` 410 passed / 0 failed / 4 ignored；`cargo test -p localsync-ui --offline` 72 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过。关键用例：`m7_host::inbound_side_can_preview_and_execute_over_the_same_session`、`ui::inbound_session_can_preview_and_execute`。

**M7p 证据**：`cargo test --workspace --offline` 396 passed / 0 failed / 4 ignored；`cargo test -p localsync-ui --offline` 65 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过。关键用例：`store::mappings::tests::share_can_reuse_a_mirror_directory`、`store::mappings::tests::share_can_move_onto_a_mirror_directory`、`store::mappings::tests::one_accepted_mirror_per_directory`、`store::schema::tests::v1_database_migrates_to_current_version`、`m4_scanning::share_and_mirror_can_use_the_same_directory`、`m4_scanning::normalized_path_variant_reuses_the_same_directory`、`m7_host::share_can_reuse_an_accepted_mirror_directory`、`m7_host::local_shares_exist_without_peers_and_follow_new_pairings`。

**M7o 证据（历史）**：`cargo test --workspace --offline` 392 passed / 0 failed / 4 ignored；`cargo test -p localsync-ui --offline` 65 passed / 3 ignored；`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`cargo build --workspace --all-targets --offline` 通过；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline`（显式设置 `ANDROID_HOME` / `ANDROID_JAR`）通过。关键用例：`ui::mapping_rows_label_state_origin_and_selection`、`ui::selecting_unset_peer_mapping_offers_local_directory`、`ui::first_preview_implicitly_selects_root_then_previews`、`ui::connected_device_list_opens_device_detail_and_scopes_mappings`。

**M7n 证据（历史）**：`cargo test --workspace --offline` 391 passed / 0 failed / 4 ignored；`cargo test -p localsync-engine --test m7_host --offline` 16 passed；`cargo test -p localsync-ui --offline` 64 passed / 3 ignored。关键用例：`m7_host::simultaneous_pair_attempts_converge_on_one_connection`、`m7_host::active_pair_reuses_pending_request_from_same_peer`、`ui::pair_request_only_hints_and_groups_into_add_device_list`、`ui::server_side_of_simultaneous_pairing_does_not_auto_connect`、`ui::pair_request_hint_stays_compact_and_steps_aside_for_dialog`、`ui::pair_request_dialog_fits_minimum_windows`、`ui::error_status_keeps_detail_without_verbose_suffix`；历史证据见提交说明。

**契约**：命令 / 事件通道见 `doc/Design.md` 第五节，`Prepared` 会话态见 `doc/StateMachine.md` 第六节，修改映射本机目录的清缓存与迁移见 `doc/Database.md`。

**阻塞项（M7 不能标为完成）**：

1. **M7e Debian 双机重跑**：Secret Service / X11 / Wayland / ufw / 跨机 mDNS，以及完整流程（发现 → 配对 → 映射 → 严格删除 → 冲突 → 回收站 → 反向同步）；
2. **M7f 系统内视觉清单**：Debian X11 + Wayland 一轮、Windows 真实 150% / 200% 缩放、系统深色模式、字体缺失回退；清单见 `doc/Dev.md` 第十一节；
3. **已知功能缺口**：执行期间不可取消；原生标题栏关闭事件在 Slint 1.18 无回调，可能绕过退出确认；解除配对 / 自动重连 / 历史记录本轮不做；窄窗口导航文字只靠 Tooltip；Android 返回键未关闭发现子窗口；会话中或本机正在配对其他设备时，配对请求回 `Busy`；宽松模式下同一会话双方同时发起同步未做协议级仲裁（严格模式由 G2 租约处理；需一端完成后再发起另一端）；极端丢包下同时发起仍可能各选一条连接，重试即可；
4. **M7w 三端运行时复测**：`mdns-sd` 0.22.1 的 Windows / Debian / Android 真实局域网发现、配对、多网卡与 Android `MulticastLock` 行为；M1 证据基于 0.13.11，升级后必须重跑。

### M8 Android（L，进行中：2026-12-06）

**目标**：真机与桌面互通。

**交付**：Kotlin 胶水（≤10 个接口，只传控制信息）；前台服务与通知；权限申请（全文件权限）；存储模型落地（`MANAGE_EXTERNAL_STORAGE`）；`MulticastLock`、Wi-Fi 绑定；媒体库刷新；会话日志导出。

**切片**（顺序即依赖）：

| 切片 | 内容 | 状态 |
|---|---|---|
| M8a | Android 构建链与界面骨架：`crates/ui` 拆 lib / bin、`android_main`、内部数据目录、APK 元数据与权限、16 KB 对齐 | 构建完成（2026-12-06）；真机启动待验证 |
| M8b | 窄屏单栏布局：设备 / 本机 / 回收站一屏一栏，目录详情与对话框全宽 | 单栏布局完成（2026-12-06）；移动端布局回归补齐（2026-12-08）；真机待验证 |
| M8c | Kotlin 胶水：全文件权限、前台服务与通知、`MulticastLock` / Wi-Fi 绑定、媒体库刷新、日志导出 | 未开始 |
| M8d | 真机 ↔ 桌面双向同步与国产 ROM 排障验收 | 未开始 |

**M8b 证据**：`cargo test --workspace --offline` 388 passed / 0 failed / 4 ignored；`cargo test -p localsync-ui --offline` 61 passed / 3 ignored；`cargo ndk -t arm64-v8a --platform 30 check -p localsync-ui --offline` 通过。关键用例：`ui::mobile_column_fills_window_width`、`ui::mobile_top_bar_centers_content`、`ui::discover_action_button_stays_inside_card_on_phone`。

**退出标准**：真机与桌面完成一次双向同步；国产 ROM 上可自助排障。

### M9 发布准备（S）

**目标**：可安装、合规、可支持。

**交付**：MSI / deb / APK 打包与签名；Windows 防火墙规则预置；用户文档与排障引导；GPLv3 合规检查（许可已于 2026-12-04 选定，`LICENSE` 与各 crate 的 `license.workspace` 已就位）。

**退出标准**：三端安装包可装可跑，许可合规。

## 三、并行轨道

### T1 Android 前置验证（M0 起，已完成 2026-12-04）

Rust 构建链（cargo-ndk、NDK r27+、16 KB 页面对齐）；Slint 最小应用上真机；中文 IME、通知交互；全文件权限下的 `FileObserver` 事件可靠性与 watch 上限；fuse 层 mtime 精度与 `utimensat` 是否生效（决定能否保留源文件修改时间）。

**结论（2026-12-04，vivo V2352A / Android 16）**：Slint 上真机、中文 IME、通知与前台服务、`utimensat` 纳秒精度、`MANAGE_EXTERNAL_STORAGE`、跨进程 inotify、16 KB ELF 对齐全部通过；三端统一 Slint，不启用 Compose 降级。

**边界**：本机页大小 4 KB，只验证了 ELF 对齐、未在 16 KB 页设备运行；inotify 的 `max_user_watches` 被 SELinux 挡住不可读，漏报依赖全扫兜底；通知 / 前台服务用 Java 验证系统行为，Kotlin 胶水留到 M8。

**不在 T1 范围**：SAF——存储模型已定为全文件权限且不上架 Google Play（见第六节决策节点）。

**工具**：`tools/t1-spike`（Slint 探针）与 `notify-app`（Java 通知 / 前台服务探针）是独立 workspace，不参与主门禁；构建步骤见 `doc/Dev.md` 第二节。

### T2 测试基建（M1 起，已完成 2026-12-06）

双引擎进程内夹具（临时目录 + 可控时钟 + 故障注入）；模型对照器；崩溃注入点清单；恶意清单 fuzz corpus。

**交付**：

- 双引擎夹具：`crates/testkit`（dev-only，不发布）提供 `DualEngine` / `Peer`（两个真实引擎 + 真实 QUIC 回环 + 临时目录 + 信任库 + 已接受映射）、`TempDir`、`TestClock`、`FaultScript`；
- 可控时钟：`engine::Clock` / `SystemClock` 注入（`Engine::set_clock`），所有记录型时间戳走时钟，`TestClock` 固定 / 推进 Unix 毫秒；
- 故障注入：`EngineHooks` / `HookPoint` 在扫描、清单收发、文件替换、回收站、校验前共 10 个持久化边界可中止操作；`FaultScript` 记录命中并支持一次 / 多次 / 永远失败；
- 崩溃注入点清单：`doc/Testing.md` 逐点记录中止后的持久化状态与重跑恢复，10 个点都有对应崩溃测试；
- 回收站崩溃恢复：`fs::move_to_trash` 移动前写磁盘元数据，`Engine::recover_trash_index()` 在宿主启动与每轮同步开头补记索引；
- 模型对照器：从 `m4_model.rs` 提取到 `testkit::model`，参考实现仍独立于生产 `diff`；
- 恶意清单语料：5 个清单结构语料、3 个语义攻击语料、14 个线缆语料 + 合法帧的确定性变异 fuzz。

**边界**：注入点是持久化边界返回错误，不是真实 `SIGKILL` / `TerminateProcess`；线缆 fuzz 不接入需要 nightly 的 libfuzzer；无元数据的旧版回收站孤儿目录保持原状，不自动认领。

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
| 默认同步模式 | 已定（2026-12-04）：**宽松**（`mappings.default_mode = 0`，由接收端持有） | 创建端不设置模式；接收端接受时或单次 `--mode strict` 显式覆盖 |
| Slint 许可 | 已定（2026-12-04）：**GPLv3**，仓库 `LICENSE` + `license = "GPL-3.0-only"` | 发布合规、依赖与分发口径 |
| Debian 私钥保护 | 已定（2026-12-04）：**Secret Service**，无钥匙环时回退 `0600` + 告警 | 私钥静态保护与 UI 展示 |
| 双 CLI 手工验收时机 | 已定（2026-12-04）：延后到 M7，与 GUI 真实目录验收合并 | v0.1 / v0.2 发布门槛 |
| M7 完整验收时机 | 已定（2026-12-06）：M7f 基本测试通过；Debian 双机与完整视觉清单延后到应用基本功能完成之后。M7 保持「进行中」，v0.2 发布门槛不视为通过；M8 先做 Android 基本功能 | M8 启动顺序与 v0.2 发布 |
| 0-RTT early data | 已定（2026-12-04）：v1 不启用——early data 可在身份确认前被重放、需幂等去重窗口，而局域网 RTT < 1 ms，先做会话恢复（PSK） | 传输层握手轮次 |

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
