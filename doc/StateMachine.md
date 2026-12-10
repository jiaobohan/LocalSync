# 差异状态机

本文件是 `diff` 与 `engine` 的可执行规格：差异分类、动作决策、冲突终局、严格模式护栏与会话状态迁移。语义来源是 `doc/Design.md` 第二节；协议字段见 `doc/Protocol.md`，基线表见 `doc/Database.md`。

归属：**分类与动作决策的唯一实现是 `diff`**；**终局与执行编排的唯一实现是 `engine`**。UI 与 CLI 不得自行判定四类差异。

## 一、输入

| 输入 | 来源 | 说明 |
| --- | --- | --- |
| `local` | `fs` 全扫本机映射根 | `Option<Entry>`：`None` 表示本机不存在 |
| `remote` | 对端清单（`doc/Protocol.md` 第四节） | `Option<Entry>`：`None` 表示源端不存在 |
| `baseline` | `sync_state`（`doc/Database.md` 第 5 表） | `Option<Baseline>`：`None` 表示无基线 |
| `mode` | 映射默认值 / 单次覆盖 | `Loose`（默认）/ `Strict` |
| `compare` | 本次检查的判等口径 | `Hash`（默认）/ `NameOnly`（界面临时开关，进程内保持、不写基线） |
| `ignore` | 关系级忽略规则（`ignore_rules`） | 本机关系上的规则集；在分类前按归一化键过滤，不进入清单 |
| `choice` | 用户选择 | 仅冲突时存在：`KeepRemote` / `KeepBoth` / `KeepLocal` |

`Entry` 的比较字段：`kind`、`size`、`hash`、`mtime_ns`。

比较纪律：

- **默认口径下内容是否相同只由 `hash` 裁决**；`size` 与 `mtime` 不参与一致性判定（详见 `doc/Design.md`「变更检测」）。
- `compare = NameOnly`（界面「按名称比较」，默认关闭、进程内保持）：同路径且同类型即 `Same`，不比较 `size` / `hash`；
  类型不同、只有一侧存在、折叠碰撞仍按原规则。该口径 **不写 `sync_state`**，同步后一致性校验只覆盖路径存在性。
- `mtime_ns` 的容差（FAT 2 秒、其余 1 秒）只用于 M5/M6 的跨设备 mtime 比较与时间戳保留；本地哈希缓存命中要求 `size` 与 `mtime_ns` 完全一致（`doc/Database.md` 第 4 表）。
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

碰撞是**跨侧**判定的：本机 `A.txt` 与源端 `a.txt` 落在同一键时，`Hash` 口径下内容不同按碰撞处理（否则拉取会静默覆盖本机另一条路径）；
跨侧各一条且判等（`Hash`：内容完全一致；`NameOnly`：类型相同）时，两者是同一个文件在平台归一化规则下的路径写法差异，
按 `Same` 处理（`Skip`）：不产生冲突、不拉取、不覆盖；本机路径写法保持不变（大小写改名归二期的重命名识别）。
同一侧重复出现同一路径（损坏输入）仍按碰撞跳过。

碰撞条目**保留在清单里**：本机扫描不再把同键条目剔除，对端才能在清单交换后把该键判为 `PathCollision`；
`FileOpen` 命中碰撞键时直接 `FileAbort`（`PathRejected`），不做"按 key 任取一条"的猜测。

**忽略规则**（`diff::IgnoreRules`，`plan_mapping_with_ignores`）：在碰撞与分类之前按归一化键判断。

- 键等于规则或位于规则子树内（`IgnoreScope::Ignored`）→ 整条跳过，不拉取、不删除、不计入差异；
- 键是某条规则的严格祖先（`IgnoreScope::AncestorOfIgnored`）且本键是目录 → 也跳过，避免严格模式移走父目录时连带删掉被忽略内容；
- 前缀必须落在 `/` 分段边界上：规则 `cache` 不命中 `cache2`；
- 规则不改变清单：被忽略的本机条目仍发布给对端，防止对端严格模式误删；规则也不进入协议。

## 三、动作矩阵（`diff::plan`）

| 差异 | 严格模式 | 宽松模式（默认） | 回收站 |
| --- | --- | --- | --- |
| `Same` | `Skip` | `Skip` | — |
| `RemoteOnly` | `Pull` | `Pull` | — |
| `LocalOnly` | `TrashLocal` | `KeepLocal` | 入 `.localsync/trash/<时间戳>/` |
| `Different` / `RemoteChanged` | `PullOverwrite` | `PullOverwrite` | 本机旧版先入回收站 |
| `Different` / `LocalChanged` | `PullOverwrite` | `PullOverwrite` | 同上 |
| `Different` / `Both` | `Conflict(choice)` | `Conflict(choice)` | 见第四节 |
| `PathCollision` | `SkipCollision` | `SkipCollision` | — |

要点：

- **`compare = NameOnly` 不改变本矩阵**：它只把"双方同路径同类型"从 `Different` 归为 `Same`，
  从而不产生拉取 / 覆盖 / 冲突；只有一侧存在的条目（严格删除、宽松保留）与类型变化照旧。
- 严格与宽松的差异 **只在"本机有、源端无"**：严格删除，宽松保留。其余动作完全相同。
- `PullOverwrite` 覆盖前把本机旧版移入回收站（与冲突 `KeepRemote` 一致）。这是 `doc/Design.md`「保留对方（覆盖本机，旧版入回收站）」的统一化，避免"静默覆盖"出现不可撤销的数据丢失。
- 目录动作先于文件动作排序：创建目录 → 拉取文件 → 删除文件 → 删除目录（**按深度倒序**，避免先移走父目录导致子目录条目消失）。条目排序以 `path_key` 为稳定序，保证两端与多次运行为同一顺序（可复现）。
- 单次同步的模式覆盖 **不写回** `mappings.default_mode`。

## 四、冲突三选项

冲突是唯一需要用户决策的分支。三项选择及其终局：

| 选项 | 动作 | 终局 |
| --- | --- | --- |
| `KeepRemote`（保留对方） | 本机旧版 → 回收站；拉取源端版本 | 该条目一致 |
| `KeepBoth`（两边都留） | 本机版本移入 `.localsync/conflicts/<时间戳>/<相对路径>`；再拉取源端版本 | 该条目一致 |
| `KeepLocal`（保留本地） | 跳过拉取；不写 `sync_state.hash` | 待定：`sync_state.status = 1` |

- 未作选择的冲突 → 按"待定"处理并保持冲突状态，不默认覆盖。
- `KeepBoth` 的目标目录 `.localsync/conflicts/` 与 `.localsync/trash/` 都在映射内的排除区，不计入清单、不参与差异。
- `KeepLocal` 是唯一允许"结论不为一致"的路径；会话结论必须显式带待定计数。

## 五、严格模式护栏

严格模式会删除本机独有文件，四道护栏缺一不可：

| 护栏 | 条件 | 违反时 |
| --- | --- | --- |
| G1 全扫前提 | 本机全扫成功且完整（`scan_complete = true`） | 拒绝执行删除；会话 `Failed`，不做任何写操作 |
| G2 方向互斥 | 同一本机目录同时只有一个方向的活动会话（同目录可挂多条关系） | 后发起方收到 `Fault { code: Busy }` 并等待/退出 |
| G3 阈值确认 | 首次严格同步，或待删条目 > 100，或待删条目 > 条目总量 10% | 展示方向与待删清单，用户确认后才执行；取消 → `Failed` |
| G4 回收站 | 删除一律先移动进回收站并写 `trash_index` | 移动失败即中止该条目，不直接删 |

G2 仲裁规则与连接仲裁一致：双方同时发起时，设备 ID 较小的一方保留，另一方退让（`Busy`）。宽松模式无删除，两个方向可同时进行，结果收敛为并集，不仲裁。

**M6 落地**：严格会话在 `engine` 内持有**本机目录**租约，阶段为 `Fetching → Planning → Executing → Verifying`；同一目录上的镜像与共享关系共用一把锁。收到反向 `ManifestOpen` 时：

- `Executing` / `Verifying`：一律回 `Fault { Busy }`（先发起者优先，不在删除 / 拉取期间交出方向）；
- `Fetching` / `Planning`：本机设备 ID 较小则回 `Busy`（本机保留），较大则先服务对端（对端较小时对端保留）；
- `FileOpen` 在 `Executing` / `Verifying` 回 `FileAbort { Busy }`。

不新增协议消息；租约只存在于进程内。同时发起由 `m6_modes` 的引擎级测试覆盖（两端各自 accept 连接）。宿主会话双向：出站与入站两侧都服务对端请求，任一端都可以发起预演 / 执行；同一会话同一时刻只有一个同步方向。CLI 的 `pull` 只发起连接、不 accept 入站连接，因此两个 `pull` 进程不能直接互连。

G3 的阈值只在严格模式生效；宽松模式没有待删清单，不需要确认。首次严格同步即使待删条目为 0 也要确认方向；之后仅在待删条目 > 100 或 > 本机条目总数 10% 时再次确认。取消 → `Failed(Cancelled)`，不执行任何写操作。

## 六、会话状态机（`engine`）

```text
Idle
 └─(Start)────────────► Prepare
                          │  G2：严格模式抢占方向（失败 → Failed(Busy)）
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

**会话内列表刷新（M7ab）**：`MappingsChanged` 是事件，可出现在任何等待响应的位置（对账、清单、文件拉取）；接收方不得把它当成响应，只置“对端列表过期”，在自身空闲点（没有未完成请求 / 服务，不在预演或传输中）发 `MappingsGet` 并按完整列表规则应用；等待列表期间照常服务对端在途的 `ManifestOpen` / `FileOpen`，对端也会在等待自己的响应时回复这次 `MappingsGet`。刷新不属于同步状态机：不改变 `Prepared`、不写基线、不进 `Execute`；若刷新导致当前选中的映射消失，界面发 `SyncCancel` 释放预演与严格租约。刷新触发的第一轮列表若让镜像进入缺失计数，立即再拉一轮，仍按“连续两次完整列表缺失才删除”收敛。旧对端不发送该事件，变更仍在下一轮会话对账时到达。

`Settled` 三态（与 `sync_log.status` 对应）：

| 终局 | 判定 | `sync_log.status` |
| --- | --- | --- |
| `Consistent` | 严格：差异为零；宽松：源端有的本机都有且一致（仅本地项不计） | 1 |
| `InconsistentPending(n)` | 存在 `n` 个 `KeepLocal` 待定项 | 2 |
| `Failed(reason)` | 扫描失败、方向被占、用户取消、执行中断、校验不过 | 3 |

**M7 预演 / 执行拆分**：`Prepare`（全扫 → 取清单 → 分类 → 计划）与 `Execute`（G3 确认后执行 → 校验）拆成两次调用，中间的状态是 `Prepared`。预演结果（待删清单、冲突清单、动作统计）通过事件交给 UI；G3 确认与逐路径冲突选择通过命令回来，等待期间不做任何用户数据写入。预演取清单时若本进程缓存过同一代 / 摘要的条目，发送 `known_*` 走 `MANIFEST_SKIP`，对端回 `ManifestNotModified` 时直接复用缓存（不重传未变化条目）；缓存不持久化，进程重启后首轮检查仍是完整交换。CLI 的 `sync_mapping` 仍是一次调用，内部等价于 `Prepare` → 同步确认回调 → `Execute`；`pull_mapping` 跳过 G3，只供测试与已自行确认的调用方。预演占用的严格方向（G2）在取消或执行结束时释放。

**M6 校验口径**：`Verify` 重扫本机并重新取源端完整清单，逐项比对路径 / 大小 / 哈希；`mtime` 不参与差异计数。严格模式统计除 `Same` 外的全部条目，宽松模式只统计 `RemoteOnly` / `Different` / `PathCollision`；待定键（`sync_state.status = 1`）是显式例外，不计入。忽略规则在读基线 / 分类前应用，命中条目不计入校验差异。`verify_diff > 0` 记为 `Failed`（`abort_reason` 记录差异数）；否则按待定数落 `Pending` 或 `Consistent`。

失败与中断：

- 执行中断（进程被杀、连接断）→ 重启后 `sync_log.status = 0` 的行补记为 `3 / interrupted`；
- 已落盘的条目回滚依靠 `sync_state` 仍是上一代基线，下一轮重新判定；半成品文件由启动清理删除；
- **扫描失败在严格模式下直接 `Failed`**，不进入 `Execute`；宽松模式可继续执行拉取（无删除风险），但会话结论不得标为 `Consistent`。

## 七、不变量

| # | 不变量 |
| --- | --- |
| I1 | 写入与删除只发生在本机；协议中不存在远程写消息 |
| I2 | 宽松模式绝不删除本地文件；`LocalOnly` 一律保留 |
| I3 | 严格模式只删除"源端不存在的路径"；源端存在的路径一律不删 |
| I4 | 任何删除 / 覆盖前，旧内容必须已在回收站内且 `trash_index` 有行 |
| I5 | 严格模式的删除决策必须基于完整全扫（G1） |
| I6 | 冲突未决策时不覆盖；`KeepLocal` 必须落为待定而非静默一致 |
| I7 | 一致性只由哈希裁决；`mtime` 不参与裁决 |
| I8 | 同一本机目录下严格模式同时只有一个方向（G2） |
| I9 | 重复同步零变更；有限轮同步后收敛（收敛性测试见 M4） |

## 八、判定用例矩阵（`diff` 单元测试清单）

列：`L` 本机存在、`R` 源端存在、`B` 基线存在；动作按 `严格 / 宽松`。

| # | L | R | B | 哈希关系 | 分类 | 动作 |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | — | — | — | — | `Same` | `Skip / Skip` |
| 2 | 无 | 有 | — | — | `RemoteOnly` | `Pull / Pull` |
| 3 | 有 | 无 | 无 | — | `LocalOnly` | `Trash / Keep` |
| 4 | 有 | 无 | 有（一致过） | 源端删除 | `LocalOnly` | `Trash / Keep` |
| 5 | 有 | 有 | — | `l == r` | `Same` | `Skip / Skip` |
| 6 | 有 | 有 | — | `l != r` | `Different / Both` | `Conflict` |
| 7 | 有 | 有 | 有 | `l == b`, `r != b` | `Different / RemoteChanged` | `PullOverwrite` |
| 8 | 有 | 有 | 有 | `l != b`, `r == b` | `Different / LocalChanged` | `PullOverwrite` |
| 9 | 有 | 有 | 有 | `l != b`, `r != b` | `Different / Both` | `Conflict` |
| 10 | 有 | 有 | 有 | `l == r == b` | `Same` | `Skip` |
| 11 | 有 | 有 | 无 | `l == r` | `Same` | `Skip` |
| 12 | 文件 | 目录 | 任意 | — | `Different / Both` | `Conflict` |
| 13 | 有 | 有 | 有 | 基线矛盾 | `Different / Both` | `Conflict` |
| 14 | 折叠碰撞 | — | — | — | `PathCollision` | `Skip + Fault` |

覆盖率要求（M4 退出标准的一部分）：

- 与参考模型做随机操作序列对照，逐项一致；
- 幂等：连续两次同步，第二轮动作数为 0；
- 收敛：宽松模式下 A→B 与 B→A 交替执行，有限轮后两侧并集一致。

## 九、实现映射

| 规格条目 | 实现位置 | 里程碑 |
| --- | --- | --- |
| 清单来源（代数 / 摘要 / 条目流） | `engine::ManifestSource`；M4 由 `engine::LocalManifestSource` + `fs::scan` 实现 | M3 / M4 |
| 映射对账 / 接受 / 删除 | `engine`（判定）+ `store`（单事务写入） | M3 |
| `classify` / `attribute` | `crates/diff`（M4 已实现） | M4 |
| `plan` / 动作排序 | `crates/diff::plan_mapping`（M4 已实现） | M4 |
| 折叠碰撞检测 | `crates/diff` + `crates/fs`（键来自 `proto::path`；M4 已实现） | M4 |
| 会话状态机 / 终局 | `crates/engine` | M6 |
| 预演 / 执行拆分 | `engine::prepare_sync` / `Engine::execute_sync` | M7 |
| G3 确认交互 | `engine` → CLI / UI 事件通道（事件 + 命令往返） | M6 / M7 |
| G1 / G4 执行与回收站 | `engine` + `fs` | M6 |
| 判定用例矩阵 | `crates/diff/tests/matrix.rs`（14 行） | M4 |
| 模型对照 / 幂等 / 收敛 | `crates/testkit/src/model.rs` + `crates/engine/tests/m4_model.rs` | M4 / T2 |
