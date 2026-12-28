# 差异状态机

本文件是 `diff` 与 `engine` 的可执行规格：差异分类、动作决策、冲突终局、严格模式护栏与会话状态迁移。语义来源是 `doc/Design.md`「同步语义」；协议字段见 `doc/Protocol.md`，基线表见 `doc/Database.md`。

归属：**分类与动作决策的唯一实现是 `diff`**；**终局与执行编排的唯一实现是 `engine`**。UI 与 CLI 不得自行判定四类差异。

## 一、输入

| 输入 | 来源 | 说明 |
| --- | --- | --- |
| `local` | `fs` 全扫本机映射根 | `Option<Entry>`：`None` 表示本机不存在 |
| `remote` | 对端清单（`doc/Protocol.md`「清单」） | `Option<Entry>`：`None` 表示源端不存在 |
| `baseline` | `sync_state`（`doc/Database.md`「基线」） | `Option<Baseline>`：`None` 表示无基线 |
| `mode` | 映射默认值 / 单次覆盖 | `Loose`（默认）/ `Strict` |
| `compare` | 本次检查的判等口径 | `Hash`（默认）/ `NameOnly`（界面「按名称比较」，按次生效） |
| `ignore` | 忽略规则（`ignore_rules` + 全局 `name_filters`） | 本机关系路径规则与本机全局名称过滤；在分类前按归一化键过滤，不进入清单 |
| `choice` | 用户选择 | 仅冲突时存在：`KeepRemote` / `KeepBoth` / `KeepLocal` |

`Entry` 的比较字段：`kind`、`size`、`hash`、`mtime_ns`。

比较纪律：

- **默认口径下内容是否相同只由 `hash` 裁决**；`size` 与 `mtime` 不参与一致性判定。
- `compare = NameOnly`：默认关闭、进程内保持、**不写 `sync_state`**；同路径且同类型即 `Same`，不比较 `size` / `hash`，同步后校验只覆盖路径存在性；类型不同、只有一侧存在、折叠碰撞仍按原规则。
- `mtime_ns` 的容差（FAT 2 秒、其余 1 秒）只用于跨设备 mtime 比较与时间戳保留；本地哈希缓存命中条件见 `doc/Database.md`「hash_cache」。
- 目录（`kind = Dir`）没有 `hash`：目录的一致性由子项收敛保证，目录本身不产生内容差异。

## 二、差异分类（`diff::classify` / `diff::classify_with`）

四类差异固定为：`Same`（一致）、`RemoteOnly`（仅对方）、`LocalOnly`（仅本地）、`Different`（双方均有但不同）。

```text
classify(local, remote, baseline) -> classify_with(local, remote, baseline, CompareMode::Hash)

classify_with(local, remote, baseline, compare) -> DiffClass

match (local, remote):
    (None, None)          -> Same                  // 两侧都无：无条目，不参与后续
    (None, Some(_))       -> RemoteOnly
    (Some(_), None)       -> LocalOnly
    (Some(l), Some(r))    -> if same(l, r, compare)
                             then Same
                             else Different(attribute(l, r, baseline))

same(l, r, Hash)     = l.kind == r.kind && l.size == r.size && l.hash == r.hash
                       && l.hash.is_some() == r.hash.is_some()
same(l, r, NameOnly) = l.kind == r.kind            // 只看路径键与类型，不比较大小 / 哈希
```

`attribute` 只在 `Different` 时给出归属：

| 条件 | 归属 | 说明 |
| --- | --- | --- |
| `baseline = None` | `Both` | 无基线：双方均有且不同，一律按冲突处理 |
| `l.kind != r.kind` | `Both` | 类型不同（文件 ↔ 目录）不可静默替换 |
| `l.hash == baseline.hash && r.hash != baseline.hash` | `RemoteChanged` | 单方（对端）修改 |
| `l.hash != baseline.hash && r.hash == baseline.hash` | `LocalChanged` | 单方（本机）修改 |
| 其余 | `Both` | 双方修改，或基线自相矛盾（按更保守的一侧处理） |

`hash = None`（目录）参与 `Different` 判定时沿用 `kind` 规则：目录 ↔ 目录的差异不产生冲突，只由子项差异驱动动作。

折叠碰撞：扫描结果按 `path_key` 聚合时出现两条不同 `path` 映射到同一 `key`（`A.txt` / `a.txt`），**且内容不同**时，该 `key` 下的条目一律标记 `PathCollision`、跳过本轮回合，并写 `Fault { code: PathRejected }` 事件。绝不静默覆盖。

碰撞是**跨侧**判定的：本机 `A.txt` 与源端 `a.txt` 落在同一键时，`Hash` 口径下内容不同按碰撞处理（否则拉取会静默覆盖本机另一条路径）；跨侧各一条且判等（`Hash`：内容完全一致；`NameOnly`：类型相同）时，两者是同一个文件在平台归一化规则下的路径写法差异，按 `Same` 处理（`Skip`）：不冲突、不拉取、不覆盖，本机路径写法保持不变。同一侧重复出现同一路径（损坏输入）仍按碰撞跳过。

碰撞条目**保留在清单里**：本机扫描不把同键条目剔除，对端才能在清单交换后把该键判为 `PathCollision`；`FileOpen` 命中碰撞键时直接 `FileAbort`（`PathRejected`），不做“按 key 任取一条”的猜测。

**源端共享排除**（`share_exclusions`，仅发布侧）：发布清单在完整扫描结果上剔除命中路径及其子树并重算发布摘要；对端只看到剔除后的清单，按 `LocalOnly` 处理——严格模式确认后移入回收站，宽松模式保留本机副本；本机完整快照、哈希缓存、回收站与以该目录为目标的镜像计划 / 校验仍使用完整扫描条目。规则语义与存储见 `doc/Design.md`「共享范围」与 `doc/Database.md`「share_exclusions」。

**忽略规则**（`diff::IgnoreRules`，`plan_mapping_with_ignores`）：在碰撞与分类之前按归一化键判断，包含关系级路径前缀规则与全局名称过滤（`IgnoreRules::with_names`）。

- 键等于规则或位于规则子树内（`IgnoreScope::Ignored`）→ 整条跳过，不拉取、不删除、不计入差异；
- 全局名称过滤按平台归一化的单段名称键匹配**任一路径段**：同名文件在任意层级命中，同名目录命中其整棵子树；匹配 `cache` 不命中 `cache2`；
- 键是某条规则的严格祖先，或包含命中名称过滤的后代（`IgnoreScope::AncestorOfIgnored`），且本键是目录 → 也跳过，避免严格模式移走父目录时连带删掉被忽略内容；该判定由 `IgnoreRules::scopes` 结合当前条目集合一次算出；
- 前缀必须落在 `/` 分段边界上：路径规则 `cache` 不命中 `cache2`；
- 规则不改变清单：被忽略的本机条目仍发布给对端，防止对端严格模式误删；源端共享排除是唯一会改变发布清单的规则，按上文单独处理。

## 三、动作矩阵（`diff::plan`）

| 差异 | 严格模式 | 宽松模式（默认） | 回收站 |
| --- | --- | --- | --- |
| `Same` | `Skip` | `Skip` | — |
| `RemoteOnly` | `Pull` | `Pull` | — |
| `LocalOnly` | `TrashLocal` | `KeepLocal` | 入 `.localsync/trash/<时间戳>/` |
| `Different` / `RemoteChanged` | `PullOverwrite` | `PullOverwrite` | 本机旧版先入回收站 |
| `Different` / `LocalChanged` | `PullOverwrite` | `PullOverwrite` | 同上 |
| `Different` / `Both` | `Conflict(choice)` | `Conflict(choice)` | 见「冲突三选项」 |
| `PathCollision` | `SkipCollision` | `SkipCollision` | — |

要点：

- **`compare = NameOnly` 不改变本矩阵**：仅通过 §一 `same()` 将同路径同类型归为 `Same`，不产生拉取 / 覆盖 / 冲突；单侧存在与类型变化照旧。
- 严格与宽松的差异**只在“本机有、源端无”**：严格删除，宽松保留。其余动作完全相同。
- `PullOverwrite` 覆盖前把本机旧版移入回收站（与冲突 `KeepRemote` 一致），避免“静默覆盖”出现不可撤销的数据丢失。
- 目录动作先于文件动作排序：创建目录 → 拉取文件 → 删除文件 → 删除目录（**按深度倒序**，避免先移走父目录导致子目录条目消失）。条目排序以 `path_key` 为稳定序，保证两端与多次运行为同一顺序（可复现）。
- 单次同步的模式覆盖**不写回** `mappings.default_mode`。

## 四、冲突三选项

冲突是唯一需要用户决策的分支。三项选择及其终局：

| 选项 | 动作 | 终局 |
| --- | --- | --- |
| `KeepRemote`（保留对方） | 本机旧版 → 回收站；拉取源端版本 | 该条目一致 |
| `KeepBoth`（两边都留） | 本机版本移入 `.localsync/conflicts/<时间戳>/<相对路径>`；再拉取源端版本 | 该条目一致 |
| `KeepLocal`（保留本地） | 跳过拉取；不写 `sync_state.hash` | 待定：`sync_state.status = 1` |

- 未作选择的冲突 → 按“待定”处理并保持冲突状态，不默认覆盖。
- `.localsync/conflicts/` 与 `.localsync/trash/` 都在映射内的排除区，不计入清单、不参与差异。
- `KeepLocal` 是唯一允许“结论不为一致”的路径；会话结论必须显式带待定计数。

## 五、严格模式护栏

严格模式会删除本机独有文件，四道护栏缺一不可：

| 护栏 | 条件 | 违反时 |
| --- | --- | --- |
| G1 全扫前提 | 本机全扫成功且完整（`scan_complete = true`） | 拒绝执行删除；会话 `Failed`，不做任何写操作 |
| G2 方向互斥 | 同一本机目录同时只有一个方向的活动会话（同目录可挂多条关系；严格与宽松共用） | 后发起方收到 `Fault { code: Busy }` 并等待 / 退出 |
| G3 阈值确认 | 首次严格同步，或待删条目 > 100，或待删条目 > 条目总量 10% | 展示方向与待删清单，用户确认后才执行；取消 → `Failed` |
| G4 回收站 | 删除一律先移动进回收站并写 `trash_index`；保留 30 天可撤销 | 移动失败即中止该条目，不直接删 |

G2 仲裁规则与连接仲裁一致：双方同时发起时，设备 ID 较小的一方保留，另一方退让（`Busy`）。宽松模式没有删除动作，但同样需要方向互斥来保证同一会话同一时刻只处理一个同步方向（控制流没有请求 ID，双向并发 `FileOpen` 会让请求与响应对不上）；败方退让后可在下一轮再发起，两端可先后来回同步，结果收敛为并集。

同步会话（严格与宽松）在 `engine` 内持有**本机目录**租约，阶段为 `Fetching → Planning → Executing → Verifying`；同一目录上的镜像与共享关系共用一把锁。收到反向 `ManifestOpen` 时：

- `Planning` / `Executing` / `Verifying`：一律回 `Fault { Busy }`（先发起者优先，不在计划 / 删除 / 拉取期间交出方向）；
- `Fetching`：本机设备 ID 较小则回 `Busy`（本机保留），较大则先服务对端；对端较小者随后会在自己的 `Fetching` 中回 `Busy`，让本机退让；
- `FileOpen` 在 `Planning` / `Executing` / `Verifying` 回 `FileAbort { Busy }`；
- 同一本机目录的活动租约属于其他对端时，任何反向请求都回 `Busy`。

不新增协议消息；租约只存在于进程内。宿主会话双向：出站与入站两侧都服务对端请求，任一端都可以发起预演 / 执行；同一会话同一时刻只有一个同步方向。

G3 只在严格模式生效；宽松模式没有待删清单，不需要确认。首次严格同步即使待删条目为 0 也要确认方向；之后按上表阈值触发。取消 → `Failed(Cancelled)`，不执行任何写操作。

## 六、会话状态机（`engine`）

```text
Idle
 └─(Start)────────────► Prepare
                          │  G2：抢占同步方向（失败 → Failed(Busy)）
                          ▼
                       ScanLocal          // 全扫本机；G1 置位 scan_complete
                          ▼
                     FetchManifest        // MappingsGet → ManifestOpen；代数+摘要相同则跳过
                          ▼
                       Classify           // diff::classify + 折叠碰撞检测
                          ▼
                        Plan              // diff::plan（严格 / 宽松）
                          ▼
                      Prepared            // 预演完成：计划可展示，用户数据零写入
                          ▼
                  ┌───────┴────────┐
                  │ 有删除且触发 G3 │
                  └───────┬────────┘
                    是 ──► ConfirmDeletes ──(取消)──► Failed(Cancelled)
                    否 ──┐
                          ▼
                       Execute            // 目录 → 拉取 → 删除 → 冲突处理
                          ▼
                        Verify            // 重扫 + 与源端清单逐项比对
                          ▼
                       Settled
```

`Settled` 终局（与 `sync_log.status` 对应）：

| 终局 | 判定 | `sync_log.status` |
| --- | --- | --- |
| `Consistent` | 严格：差异为零；宽松：源端有的本机都有且一致（仅本地项不计） | 1 |
| `InconsistentPending(n)` | 存在 `n` 个 `KeepLocal` 待定项 | 2 |
| `Failed(reason)` | 扫描失败、方向被占、预演确认阶段取消、执行中断、校验不过 | 3 |
| `Cancelled` | 执行期用户停止：已写入项保留，未进入 `Verify` | 3，`abort_reason = 用户取消` |

**预演 / 执行拆分**：`Prepare`（全扫 → 取清单 → 分类 → 计划）与 `Execute`（G3 确认后执行 → 校验）拆成两次调用，中间状态是 `Prepared`。预演结果（待删清单、冲突清单、动作统计）通过事件交给 UI；G3 确认与逐路径冲突选择通过命令回来，等待期间不做任何用户数据写入。预演取清单时可带 `known_*` 走 `MANIFEST_SKIP`，缓存只在本进程内有效（规则见 `doc/Protocol.md`「清单」）。CLI 的 `sync_mapping` 内部等价于 `Prepare` → 确认 → `Execute`；`pull_mapping` 跳过 G3，只供测试与已自行确认的调用方。预演占用的同步方向（G2）在预演结果丢弃、取消或执行结束时释放。

**会话内列表刷新**：`MappingsChanged` 触发的完整列表刷新只读元数据、不写本机目标目录，只更新映射对账状态，不改变 `Prepared`、不写基线、不进 `Execute`；请求槽与刷新时机见 `doc/Protocol.md`「会话内变更通知」。若刷新的列表使当前映射消失，界面发 `SyncCancel` 释放预演与方向租约。

**一致性校验口径**：`Verify` 重扫本机并重新取源端完整清单，按 §一 `compare` 口径逐项比对。严格模式统计除 `Same` 外的全部条目，宽松模式只统计 `RemoteOnly` / `Different` / `PathCollision`；待定键（`sync_state.status = 1`）是显式例外，不计入。忽略规则（路径规则与全局名称过滤）在读基线 / 分类前应用，命中条目及其被跳过的祖先目录不计入校验差异。`verify_diff > 0` 记为 `Failed`（`abort_reason` 记录差异数）；否则按待定数落 `Pending` 或 `Consistent`。

失败与中断：

- 执行中断（进程被杀、连接断）后的日志补记见 `doc/Database.md`「sync_log」；
- 执行期用户取消与中断走同一条恢复路径：只在下一次文件 / 帧边界停下，不回滚已写入项，当前文件的临时前缀保留供续传，跳过 `Verify`，终局 `Cancelled`（`sync_log.status = 3`，`abort_reason = 用户取消`）；同步方向租约与在途文件流在返回前收尾，会话仍可继续使用；
- 已落盘的条目回滚依靠 `sync_state` 仍是上一代基线，下一轮重新判定；未完成的临时前缀保留在 `.localsync/tmp` 供续传（与断线一致），清理见 `doc/Design.md`「变更检测」。
- 本地扫描不完整时 `refresh_local` 直接失败，严格与宽松都在计划前中止、不进入 `Execute`、不发布清单；修复后重新预演。失败不记为 `Consistent`。

## 七、临时直传

临时直传不是同步会话：不进入本文件其余章节的 `Prepare / Execute / Verify` 流程，不读写映射、清单、基线、忽略规则或回收站，也不写 `sync_state` / `sync_log`。宿主会话内独立状态机：

```text
Idle
  │ 收到 TransferOffer（空闲且无待执行预演）
  ▼
Offered（等待用户接受 / 拒绝；可被拒绝或断线结束）
  ├─ 拒绝 → Rejected（发 TransferRejected，回到 Idle）
  └─ 接受（确定保存目录与最终文件名，发 TransferAccepted）
        ▼
     Receiving / Sending（逐文件：Start → 数据帧 → 校验落盘 → Done）
        ├─ 全部文件完成 → Completed（回到 Idle）
        ├─ 任一端取消 / 失败 / 断线 → Aborted / Failed（发 TransferAbort 或连接结束）
        ▼
       Idle
```

约束：

- **与同步互斥**：`Prepared` 未清除、同步执行中或已有直传请求 / 进行中时，新直传请求回 `TransferRejected`；直传进行中不得开始新的预演 / 同步。直传期间到达的普通同步服务请求按当前实现正常应答，但不得改变直传状态。
- **终局语义**：`Completed` 表示所有接受文件均已通过长度与整文件哈希校验并原子落盘；`Rejected` / `Cancelled` 是用户动作，不写错误日志、不写数据库；`Failed` 带可读原因（目录不可用、路径拒绝、哈希 / 长度不符、磁盘 / 连接错误）。接收端取消 / 失败删除临时文件，目标目录不出现半文件；发送端取消后不再发送后续文件。
- **无持久化**：进行中的直传只存在于宿主内存；`settings.download_dir` 只保存默认下载目录偏好。清理应用数据清除该偏好，不影响已落盘文件。
- **界面守卫**：直传进行中按“同步 / 预演进行中”口径禁止导航切页与退出，接收确认框未处理时阻止开始新的预演；界面关闭 / 断开连接时连接中断使直传自然终止并通知终局。

## 八、不变量

| # | 不变量 |
| --- | --- |
| I1 | 写入与删除只发生在本机；协议中不存在远程写消息 |
| I2 | 宽松模式绝不删除本地文件；`LocalOnly` 一律保留 |
| I3 | 严格模式只删除“源端不存在的路径”；源端存在的路径一律不删 |
| I4 | 任何删除 / 覆盖前，旧内容必须已在回收站内且 `trash_index` 有行 |
| I5 | 严格模式的删除决策必须基于完整全扫（G1） |
| I6 | 冲突未决策时不覆盖；`KeepLocal` 必须落为待定而非静默一致 |
| I7 | 一致性只由哈希裁决；`mtime` 不参与裁决 |
| I8 | 同一本机目录同时只有一个活动的同步方向（G2，严格与宽松共用） |
| I9 | 重复同步零变更；有限轮同步后收敛 |
