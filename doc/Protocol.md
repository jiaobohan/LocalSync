# 协议规格

本文件是 `proto` crate 的可执行规格：消息表、编解码、路径编码、版本与能力协商。语义来源是 `doc/Design.md`；此处只把“线上字节长什么样”钉死，不重复同步语义。

**冻结规则**：`proto_version = 2` 为当前契约。此后 **只增不改**：

- 枚举变体只追加到末尾（变体编号即线上 tag）；
- 结构体字段只追加到末尾（字段顺序即线上顺序）；
- 已发布字段的类型、单位、语义不得更改；
- 需要变更语义时提升 `proto_version`，并单独立项。

## 一、传输与分帧

| 项 | 规定 |
| --- | --- |
| 传输 | QUIC（quinn），两端完全对等，连接角色仅由设备 ID 仲裁决定 |
| 控制流 | 每连接 1 条双向流，承载本文件全部消息 |
| 数据流 | 每文件 1 条双向流，承载文件字节，帧头见「数据面」 |
| 分帧 | `u32` 大端长度前缀 + 载荷 |
| 单帧上限 | 8 MiB（`MAX_CONTROL_FRAME_BYTES`）；超过即断连 |
| 载荷编码 | bincode 2 `config::standard()`：小端、整数与序列长度用 varint、枚举为 varint 变体号 |
| 尾部字节 | 解码后必须**恰好**消耗完载荷，否则视为协议错误 |
| 编码归属 | 只允许 `proto` 定义线上格式；`engine` 不得自行拼字节 |

`u32` 长度前缀与 bincode 内部的长度前缀无关：前者给流式读取定边界，后者给变长结构定边界。数据面与控制面分离：文件字节**不**经过 bincode，只在控制流上交换开始 / 接受 / 结束 / 中止。

控制流双向：两端都可以作为请求方；同一次请求 / 响应序列内保持单方向，收到响应后再发下一条请求。因为请求与响应共用一条流且没有请求 ID，同一条会话同一时刻只允许一个同步方向（对账的对称 `MappingsGet` 除外，双方可并发完成）。文件拉取的流水线例外见「流水线拉取」。

## 二、握手

两端对称，连接建立后各自按下列顺序执行，禁止等待对方先发：

```text
A: 发 Hello        B: 发 Hello
A: 读 Hello        B: 读 Hello
A: 发 HelloAck     B: 发 HelloAck
A: 读 HelloAck     B: 读 HelloAck
```

| 消息 | 方向 | 字段 |
| --- | --- | --- |
| `Hello` | 请求 | `protocol_version: u16`、`capabilities: u64`、`device_id: DeviceId`、`device_name: PeerName` |
| `HelloAck` | 响应 | `protocol_version: u16`、`capabilities: u64`（协商结果）、`device_id: DeviceId`、`device_name: PeerName` |

`device_id` 是 Ed25519 公钥指纹：`BLAKE3(SubjectPublicKeyInfo 公钥字节)` 的前 32 字节。握手阶段它**只是声称**，身份确认由传输层 SPKI 固定完成；两者不一致时立即断连。

`HelloAck.capabilities` 必须等于 `Hello.capabilities ∩ 本端能力`，接收方按同一公式复算并校验，不一致视为协议错误。

### 版本协商

- `proto_version` 当前为 2；双方值不相等时发 `Fault { code: UpgradeRequired }` 后 `Bye`；
- 未来扩展预留版本区间协商，字段不变，只放宽判定条件（属于“只增不改”允许的变更）。

### 能力位

`capabilities` 是 `u64` 位图。发送方必须把未定义位置 0；接收方忽略未定义位，协商时把它们从交集中剔除（向前兼容）。未定义位不参与分帧与解码。

| 位 | 名称 | 必需 | 含义 |
| --- | --- | --- | --- |
| 0 | `STREAMING_MANIFEST` | 是 | 支持 `ManifestBegin/Chunk/End` 流式清单 |
| 1 | `MANIFEST_SKIP` | 否 | 支持按代数 + 摘要跳过清单交换（`ManifestNotModified`） |
| 2 | `RESUME_OFFSET` | 否 | 支持 `FileAccept.offset` 流内续传 |
| 3 | `DIRTY_HINTS` | 否 | 支持 `ChangesHint` 增量告知 |
| 4 | `FILE_ID` | 否 | 清单携带 `file_id`（二期预留，当前版本恒 0） |
| 5 | `CHUNKED_HASH` | 否 | 二期分块哈希（当前版本恒 0） |
| 6 | `PIPELINED_TRANSFER` | 否 | 拉取方可连续发多条 `FileOpen` 再逐条消费，源端不再逐文件等 `FileDone` |
| 7 | `MAPPINGS_NOTIFY` | 否 | 支持 `MappingsChanged` 事件：共享 / 映射变更后通知对端重新对账 |
| 8 | `PEER_NAME_NOTIFY` | 否 | 支持 `PeerNameChanged` 事件：本机改名后通知当前会话对端更新展示名 |
| 9 | `FILE_TRANSFER` | 否 | 支持不依赖共享目录的临时直传（`Transfer*` 消息） |

规则：

- `agreed = local ∩ peer ∩ SUPPORTED`；
- `peer` 缺少任一**必需**位 → `Fault { code: UpgradeRequired }`；
- 对端声明 `FILE_ID` 但本端未声明时，本端接收的清单中 `file_id` 必须为 `None`，否则 `Fault { code: PathRejected }`；
- 能力位不参与分帧与解码，缺能力只影响是否使用对应消息。

### 配对

短码由 TLS 会话密钥导出，用于人眼核对；中间人终结两条独立 TLS 连接，两端 exporter 不同，短码必然不同。

| 项 | 规定 |
| --- | --- |
| exporter | `export_keying_material(label = "localsync pairing v1", context = 空, 32 字节)` |
| 派生 | `HKDF-SHA256(salt = "localsync pairing hkdf v1", ikm = exporter, info = "localsync short-code v1" ‖ u16(公钥A长) ‖ 公钥A ‖ u16(公钥B长) ‖ 公钥B)`；公钥按字节序排序，双端一致 |
| 短码 | 取派生结果前 8 字节按大端解释后 `mod 10^6`，展示为 6 位十进制（含前导零） |
| 上线值 | `PairConfirm.code_hash = BLAKE3("localsync/short-code/v1" ‖ 6 位短码文本)`；短码本身不上线 |
| 限速 | 每设备独立：连续 5 次失败进入冷却；冷却 30 秒起按 2 倍递增，封顶 15 分钟；成功即清零；计数在内存中 |

流程（两端对称，禁止等待对方先确认）：

1. 握手成功后两端各自派生短码并展示；
2. 用户在**两端**分别确认后，各自发送 `PairConfirm`；
3. 各自读对端 `PairConfirm`，与本端 `code_hash` 比对：
   - 相同 → 本机信任库写入 `Trusted`（同时记 `paired_at`），回 `Bye` 正常结束；
   - 不同 → 回 `Fault { code: Unauthorized }` 后 `Bye`，并计入失败次数；
4. 任一端取消 → `Fault { code: Aborted }` 后 `Bye`，不修改信任库。

未配对设备的入站连接视为配对请求：被动端可保留连接等待用户决定（默认 60 秒），拒绝或超时回 `Fault { code: Aborted }`；同一时刻只保留一个待处理请求，其余请求回 `Fault { code: Busy }`。已配对会话进行中收到的配对请求仍登记为待处理，本机主动配对期间到达的其他设备请求在配对结束后再处理。一端清空信任而另一端仍保留信任时，仍信任端按普通会话进入，不信任端把连接登记为配对请求并在确认后发 `PairConfirm`；仍信任端在等待确认期间消费 `PairConfirm`，校验同一短码并回 `PairConfirm`，按配对成功正常结束连接（随后重连）。配对流程本身不新增消息，`PairConfirm` 规则不变；用户可见流程见 `doc/Design.md`「设备身份与配对」，改名通知见「改名通知」。

信任闸门：未配对（`Pending` / `Revoked`）设备除配对流程外只能收到 `Fault { code: Unauthorized }` 后 `Bye`，不得访问映射与清单。信任库字段见 `doc/Database.md`「devices」，私钥 / 短码 / exporter 的安全边界见 `doc/Design.md`「设备身份与配对」「安全」。

## 三、消息表

变体编号 = 在 `Msg` 枚举中的声明顺序，从 0 开始，只追加。

| # | 变体 | 类别 | 字段 |
| --- | --- | --- | --- |
| 0 | `Hello` | 握手请求 | 见「握手」 |
| 1 | `HelloAck` | 握手响应 | 见「握手」 |
| 2 | `Fault` | 事件 | `code: FaultCode`、`detail: String`（≤256 字节） |
| 3 | `Bye` | 事件 | `reason: ByeReason` |
| 4 | `MappingsGet` | 请求 | 无 |
| 5 | `MappingsListing` | 响应 | `mappings: Vec<MappingInfo>`（≤256 条） |
| 6 | `ManifestOpen` | 请求 | `mapping_id`、`known_generation: Option<u64>`、`known_digest: Option<Digest>` |
| 7 | `ManifestNotModified` | 响应 | `mapping_id`、`generation: u64` |
| 8 | `ManifestBegin` | 响应 | `mapping_id`、`generation`、`entry_count: u64`、`total_bytes: u64`、`digest: Digest` |
| 9 | `ManifestChunk` | 响应 | `seq: u32`、`entries: Vec<ManifestEntry>`（≤512 条且 ≤1 MiB） |
| 10 | `ManifestEnd` | 响应 | `mapping_id`、`generation`、`digest`、`chunk_count: u32` |
| 11 | `FileOpen` | 请求 | `mapping_id`、`path`、`known_size: Option<u64>` |
| 12 | `FileAccept` | 响应 | `offset: u64`、`total_size: u64`、`mtime_ns: i64`、`digest: Digest` |
| 13 | `FileDone` | 事件 | `received_bytes: u64` |
| 14 | `FileAbort` | 事件 | `code: FaultCode`、`detail: String` |
| 15 | `ChangesHint` | 事件 | `mapping_id`、`generation: u64`、`paths: Vec<PathBytes>`（≤1024 条） |
| 16 | `PairConfirm` | 事件 | `code_hash: Digest`（短码的 BLAKE3，不是短码本身） |
| 17 | `MappingsChanged` | 事件 | 无 |
| 18 | `PeerNameChanged` | 事件 | `device_name: PeerName` |
| 19 | `TransferOffer` | 请求 | `transfer_id: TransferId`、`files: Vec<TransferFile>`（1–256 条） |
| 20 | `TransferAccepted` | 响应 | `transfer_id: TransferId`、`indices: Vec<u32>`（严格升序不重复） |
| 21 | `TransferRejected` | 响应 | `transfer_id`、`detail: String`（≤256 字节） |
| 22 | `TransferFileStart` | 请求 | `transfer_id`、`index: u32` |
| 23 | `TransferFileDone` | 响应 | `transfer_id`、`index: u32` |
| 24 | `TransferAbort` | 事件 | `transfer_id`、`code: FaultCode`、`detail: String`（≤256 字节） |

`MappingInfo`：

| 字段 | 类型 | 含义 |
| --- | --- | --- |
| `mapping_id` | `MappingId` | 映射标识，16 字节，创建端随机生成，双端镜像 |
| `name` | `ShareName` | 共享目录展示名（≤128 字节 UTF-8，不含控制字符）；接收端只看到名称，不传源端路径 |
| `generation` | `u64` | 源端目录代数 |
| `digest` | `Option<Digest>` | 源端当前代数清单摘要；尚未扫描出清单时为 `None` |
| `state` | `MappingState` | `Active = 0`、`GrantRevoked = 1`（降级显示） |

### 映射发现与对账

`MappingsListing` 是**创建方视角的完整集合**：只包含本端创建（`origin = 0`）的映射，一条响应即全量，不分页。

方向与权威：

- `mapping_id` 与共享目录名由创建端生成；列表不含同步模式（接收端本地设置，见 `doc/Design.md`「目录映射」）。`generation` / `digest` 是发送方本机目录当前值；非创建端的值通过 `ManifestOpen` 响应获得。
- `state` 是发送方对本对端的授权状态：授权撤销后映射仍出现在列表里并标为 `GrantRevoked`，**不得**靠“列表缺失”推断撤销；
- 接收方只对“从对端学来的映射”（本机 `origin = 1`）对账：未知 `mapping_id` → 建尚未选择本机目录的镜像行（界面呈现见 `doc/UI.md`「对方共享目录」）；已知 → 更新 `name` / `peer_generation` / `peer_digest`，**不覆盖本机 `default_mode`**；
- 完整列表里缺失的 `origin = 1` 行：`missing_listings += 1`，连续两次缺失才删除；再次出现则清零。尚未选择本机目录（`accepted = 0`）的行缺失可立即删除；
- 列表必须在一次事务内读取；读取失败、连接中断或收到 `Fault` 时整轮作废，不做任何增删；
- 非创建端不得单方删除映射：本地删掉对端创建的映射，只会在下一次对账时被重建为尚未选择本机目录的镜像行。

请求与响应：

- 同一方向上同时最多一个未完成请求；`MappingsListing`、`Manifest*`、`FileAccept` 等响应必须与当前请求匹配；
- `Fault` / `Bye` / `ChangesHint` / `PairConfirm` / `MappingsChanged` / `PeerNameChanged` 是事件，可随时到达，不占用请求槽；接收方的每个等待响应的循环都必须消费它们而不当成响应；
- 收到不属于当前请求的响应视为协议错误，立即断连；
- 同一对端创建的映射上限 256（`MAX_MAPPINGS`）；超出时本地拒绝创建，不发列表；
- 「我的目录」与共享开关是 `engine` / `store` 的内部概念，不新增协议消息：同一共享项对每个已配对设备物化成独立 `mapping_id`，对端只看到普通映射；关闭 / 恢复与 `GrantRevoked` 的语义见 `doc/Design.md`「目录映射」。

### 会话内变更通知

`MappingsChanged` 只表达“本端发布的映射集合、展示名或授权状态变了”，不携带快照，也不改变请求 / 响应槽：

- 发送方在同事务提交之后发送，且只在双方都声明 `MAPPINGS_NOTIFY` 时发送；旧对端收不到通知，变更仍在下一轮会话对账时到达；
- 连续变更由发送方去抖合并（同一窗口只发一条），避免一次批量编辑触发多次对账；
- 接收方收到后只置“对端列表过期”标记，在自身空闲点（没有未完成的请求 / 服务，不在预演或传输中）发 `MappingsGet` 并按完整列表规则应用；事件出现在任何等待响应的循环里都不得当成响应；
- 刷新请求本身也可能落在对端正在拉取 / 预演的中间：对端在等待自己的响应时照常回 `MappingsListing`，刷新方在等待列表时照常服务对端的 `ManifestOpen` / `FileOpen` 与流水线水位事件；请求槽仍是一问一答，不引入请求 ID；
- 接收方只在设备详情可见时立即拉取，不可见时延迟到进入详情再拉，避免为不可见的列表变化触发源端扫描；
- 刷新同样遵循“连续两次完整列表缺失才删除”：一轮刷新使镜像进入缺失计数时，立即再拉一轮，让删除 / 暂停在同一会话内收敛；
- 会话内刷新只读元数据、不写本机目标目录；对引擎状态与预演的影响见 `doc/StateMachine.md`「会话状态机」。

### 改名通知

`PeerNameChanged` 只表达“本端展示名变了”，不携带其他状态，也不改变请求 / 响应槽：

- 本端改名后，只在双方都声明 `PEER_NAME_NOTIFY` 时向当前已建立的连接（已配对会话或配对中的连接）发送新名字；未协商时改名仍在下次握手的 `Hello.device_name` 到达；
- 发送失败不改变已落库的本机设置；会话按连接错误正常收口；
- 接收方在任何允许事件到达的等待循环里消费该消息，刷新设备展示名（包括尚未接受的配对请求）；不触发对账、清单刷新或文件访问；
- 改名不改变连接身份；mDNS 实例名规则见 `doc/Design.md`「本机展示名」。

收到后的展示与本地设置语义见 `doc/Design.md`「本机展示名」，数据列见 `doc/Database.md`「settings」。

### 临时直传（`FILE_TRANSFER`）

只有双方都声明 `FILE_TRANSFER` 时才允许发送 `TransferOffer`；未协商时不得发送任何 `Transfer*` 消息。直传与同步 / 预演互斥，不携带任何映射、路径或目录标识；`TransferId` 为 16 字节会话内随机值，仅用于匹配本次直传。

`TransferFile`：

| 字段 | 类型 | 规则 |
| --- | --- | --- |
| `name` | `PathBytes` | 单段文件名，不含 `/`；禁止 `.localsync`（ASCII 大小写不敏感）、控制字符与 Windows 不兼容名；上限 255 字节 |
| `size` | `u64` | 文件字节数，单文件 ≤ `MAX_MANIFEST_BYTES` |
| `mtime_ns` | `i64` | Unix 纪元纳秒 |
| `digest` | `Digest` | 整文件 BLAKE3 |

约束：`TransferOffer.files` 为 1..=256 条且总字节 ≤ `MAX_TRANSFER_BYTES`（16 TiB）；`TransferAccepted.indices` 严格升序、不重复且小于清单长度；接收端不得把保存位置回传上线。

流程（逐文件串行）：

1. 发送端发 `TransferOffer`，等待接收端用户决定（接收端不阻塞会话循环，期间仍应答 `MappingsGet` 等事件与请求）；
2. 接收端接受则发 `TransferAccepted { indices }`（可只接受部分），拒绝则发 `TransferRejected`；接收端在发送接受前确定保存目录与不覆盖的最终文件名；
3. 对 `indices` 中每个下标按升序：发送端**先打开一条数据流**，再发 `TransferFileStart { index }`；随后用数据面相同的 `u32` 帧格式发送整文件（FIN 只出现在帧边界）；接收端收到 `TransferFileStart` 后接受对应的数据流，边收边算 BLAKE3，长度与哈希校验通过后原子落盘，再发 `TransferFileDone { index }`；
4. 发送端收到匹配的 `TransferFileDone` 后才开始下一个文件；全部文件完成后本次直传自然结束，无额外完成消息；
5. 任一端取消或某文件失败发送 `TransferAbort`；接收端收到后中止并丢弃当前临时文件，发送端收到后停止后续文件。数据流被 reset（`StreamAborted`）时对端按中止 / 取消处理；`TransferAbort` 不结束会话；
6. 直传期间收到新的 `TransferOffer` 或同步 / 预演占用时回 `TransferRejected`（可用 `FaultCode::Busy` 语义说明）；`TransferAbort` 可出现在响应等待或数据流期间。

接收端文件名冲突由本机决定（不覆盖、自动追加序号）；临时文件位置与清理是**本机实现**（见 `doc/Design.md`「临时直传与默认下载目录」），协议不定义。首期不做断点续传。

## 四、清单

条目结构（`ManifestEntry`）：

| 字段 | 类型 | 规则 |
| --- | --- | --- |
| `path` | `PathBytes` | 相对映射根 |
| `kind` | `EntryKind` | `File = 0`、`Dir = 1`；不传链接，未知类型解码失败 |
| `size` | `u64` | 文件字节数；目录恒为 0 |
| `mtime_ns` | `i64` | Unix 纪元纳秒；解码时不做合理性裁剪（时钟不可信） |
| `hash` | `Option<Digest>` | 文件必有、目录必无；空文件的哈希是空内容的 BLAKE3，不是 `None` |
| `file_id` | `Option<FileId>` | 二期预留，`FileId` 为 `u128`（inode 或 NTFS file ID）；当前版本恒 `None` |

流式交换：

1. 拉取方发 `ManifestOpen`，`known_generation` / `known_digest` 为上次拿到的值（首次为 `None`）；
2. 源端若发现代数与摘要都相同且双方都声明 `MANIFEST_SKIP`，回 `ManifestNotModified` 并结束，**不发任何 `ManifestChunk`**；
3. 否则回 `ManifestBegin`，随后按 `seq` 从 0 递增发 `ManifestChunk`，条目不重排、不重复、不丢弃；
4. 收尾发 `ManifestEnd`，`chunk_count` 必须与实际块数一致，`digest` 必须与 `ManifestBegin.digest` 相同；
5. 拉取方只有在收齐并校验通过后才与源端清单摘要比对，失败则整轮作废（不保留部分清单）。

分块上限：

| 限制 | 值 | 归属 |
| --- | --- | --- |
| 每块条目数 | 512 | `proto` |
| 每块编码字节 | 1 MiB | `proto` |
| 清单总条目数 | 1,000,000 | `engine`（校验） |
| 清单总字节 | 1 TiB | `engine`（校验） |

分块按“条目编码长度累计 + 64 字节块开销预算”切分，保证编码后的 `ManifestChunk` 不超过 1 MiB。单条条目编码后若已超过 1 MiB，说明路径超出协议上限，发送侧必须跳过并报错，不得拆条目。

代数（`generation`）：源端目录内容任一变更即递增，与变更同事务提交。拉取方只把代数当作“可能没变”的提示，最终一致性由摘要（`Digest`）裁决。

摘要：清单摘要由 `fs` 按规范序列计算 BLAKE3，`proto` 只承载 32 字节结果与规范编码，不实现哈希。

- **顺序**：条目按**路径原始字节升序**（不是平台归一化键）。归一化键随平台折叠大小写，跨平台无法复现同一顺序，会把“同一份目录”算出不同摘要；
- **编码**：`proto::MANIFEST_DIGEST_DOMAIN` 作为域分隔串，之后逐条写入 `kind | path 长度(u32 LE) | path 字节 | size(u64 LE) | mtime_ns(i64 LE) | hash 存在位 [32 字节] | file_id 存在位 [16 字节]`。字段只增不改，改动必须升级域分隔串；
- **校验**：接收侧从暂存表按同一顺序逐行重算，与 `ManifestBegin.digest` 不符则整轮作废。对端声明的摘要只是断言，不作为跳过校验的理由。

## 五、路径编码

路径是**字节串 + 编码标记**，不做 lossy 转换：

| 字段 | 类型 | 规则 |
| --- | --- | --- |
| `encoding` | `PathEncoding` | `Utf8 = 0`、`Raw = 1` |
| `bytes` | `Vec<u8>` | 段间用 `/` 分隔，不含前导 / 尾随分隔符 |

结构约束（`PathBytes` 构造即校验，**解码阶段就拒绝**，非法路径不会进入引擎）：

1. 非空；
2. 不以 `/` 开头（非绝对）；
3. 不以 `/` 结尾，且不含空段（`//`）；
4. 不含 `.` 或 `..` 段；
5. 不含 `\`（避免跨平台时被当作分隔符）；
6. 不含 `\0` 与任何控制字符（`< 0x20`、`0x7f`）；
7. 单段 ≤ 255 字节，整路径 ≤ 4096 字节，段数 ≤ 128；
8. `encoding == Utf8` 时 `bytes` 必须是合法 UTF-8；`encoding == Raw` 时不对内容作字符集假设。

平台归一化键（`path_key`，用于比较、去重、折叠碰撞检测）：

| `PathStyle` | 平台 | 规则 |
| --- | --- | --- |
| `Sensitive` | Debian | 原始字节，原样比较 |
| `Insensitive` | Windows、Android | 逐段：ASCII 大小写折叠 + 去掉尾随 `.` 与空格，段间用 `/` 连接 |

ASCII 折叠是**保守**实现：非 ASCII 大小写的等价对（如西里尔字母）不会被折叠，结果只是“该合并的没合并”，不会把不同路径判成同一个。完整折叠留给接平台 API（Windows `CompareStringOrdinal`、Android `File.equals`），属已知限制。折叠碰撞（两条不同路径产生相同 `key`）由 `diff` 标记并跳过，绝不静默覆盖。

`PathBuf` / `OsStr` 的转换归 `platform`，不属 `proto`：`proto` 里**没有** `cfg(target_os)`，平台差异以 `PathStyle` 参数传入。

Windows 兼容性检查（`check_windows_compat()`，由拉取侧在目标为 Windows 卷时调用）：

- 保留名：`CON`、`PRN`、`AUX`、`NUL`、`COM0-9`、`LPT0-9`（含带扩展名形式 `CON.txt`，大小写不敏感）；
- 非法字符：`< > : " | ? *`；
- 尾随点 / 空格（按段判断）；
- ADS（`name:stream`）由 `:` 检查一并拒绝。

### 对端清单是不可信输入：校验归属

| 校验项 | 归属 | 实现点 |
| --- | --- | --- |
| 1. 非空、非绝对、无 `..`、不以分隔符结尾 | `proto` | `PathBytes` 解码校验 |
| 2. 控制字符、段长 / 总长超限 | `proto` | `PathBytes` 解码校验 |
| 3. Windows 保留名、`<>:"\|?*`、尾随点空格 | `proto` 提供检查 | `check_windows_compat()`，拉取侧调用 |
| 4. 拒 ADS、拒链接 | `proto` + `fs` | ADS 同上一行；链接类型在扫描侧不产出，解码侧拒绝未知 `kind` |
| 5. canonicalize 在映射根内、父链无符号链接 | `engine` / `fs` | 落盘前 |
| 6. 大小上限与剩余空间 | `engine` | 落盘前 |
| 7. 条目数与总字节上限 | `proto`（分块）+ `engine`（总量） | 分块上限表、`ManifestBegin` 字段 |
| 8. 落盘前哈希校验 | `fs` | 拉取落盘 |
| 9. 根级 `.localsync/` 不得作为拉取目标 | `fs` | `PullTarget`，按平台路径风格拒绝 |

## 六、数据面

### 流与帧

- 每文件一条双向流：源端（发送方）打开，拉取方接受；控制流只交换 `FileOpen/Accept/Done/Abort`；
- 每条流由连续帧组成：前 4 字节为 `u32` 大端 `payload_len`，随后是 `payload_len` 字节文件内容；
- `payload_len ∈ [1, 1 MiB]`（`proto::MAX_FILE_CHUNK_BYTES`）。0 或超限即协议错误；
- 帧头或载荷中途 EOF 即传输错误，不得当作文件结束；
- 所有帧写完后发送 QUIC FIN（流边界）；FIN 只能出现在帧边界；
- 文件字节不经过 bincode，控制流上的消息不包含文件内容。

### 时序

逐文件往返（未协商 `PIPELINED_TRANSFER`）：

1. 拉取方发 `FileOpen { mapping_id, path, known_size }`；
2. 源端校验授权、路径、清单条目与文件元数据（大小 / mtime）；失败回 `FileAbort`（授权问题可用 `Fault`）；
3. 源端先打开源文件与数据流，再回 `FileAccept { offset, total_size, mtime_ns, digest }`；
4. 源端从 `offset` 开始发送数据帧，最后发 FIN；
5. 拉取方读到 EOF 后校验总长与**整文件** BLAKE3（续传时必须重读临时文件前缀），通过后原子替换目标，再发 `FileDone { received_bytes }`；
6. 任意失败先发 `FileAbort`，再关数据流。`FileAbort` 可出现在 `FileAccept` 之前或数据流期间。

### 续传

- 拉取方仅在双方协商出 `RESUME_OFFSET` 且本端存在临时文件时，才把 `known_size = 临时文件长度` 发给源端；否则 `None`；
- 源端只能回 `offset = known_size` 或 `offset = 0`（从头开始），且 `offset <= total_size`；
- 拉取方收到 0 必须截断临时文件；收到非零 `offset` 必须确认临时文件长度等于 `offset`，并把该前缀重读进整文件哈希；
- `FileAccept.digest` 是整文件哈希，不是剩余部分；
- 续传前缀与源端内容不符由整文件哈希发现：拉取方删除临时文件，并在同一会话内从头重试一次；仍失败则本文件失败；
- 临时文件位置、命名与过期清理是**本机实现**（见 `doc/Design.md`「传输与执行」与 `doc/Database.md`「事务边界」），协议不定义。

### 确认与中止

- `FileDone` 由**拉取方**在哈希校验通过且目标已原子替换后发送，`received_bytes = total_size - offset`；它是水位事件，源端不阻塞等待它，也不以它判定成败（长度与整文件哈希由拉取方校验）；
- `FileAbort` 可由任一端发送；接收方结束当前文件，但**不结束会话**（只有控制级 `Fault` / `Bye` 结束会话）；
- 未协商 `PIPELINED_TRANSFER` 时，控制流同一方向最多一个未完成请求：未收到 `FileAccept` / `FileAbort` 前不得再发下一条 `FileOpen`；
- 连接中断时，拉取方保留临时文件供下次续传，目标路径不会出现半文件。

### 流水线拉取（`PIPELINED_TRANSFER`）

双方都声明该能力位时，拉取方可连续发出最多 4 条 `FileOpen`，不必等上一条的 `FileAccept`；源端也不必等上一条的 `FileDone` 才开始服务下一条。规则：

1. **顺序即身份**：本能力位下没有请求 ID，`FileOpen`、`FileAccept` 与源端打开的数据流三者按发出顺序一一对应。源端必须按收到 `FileOpen` 的顺序回 `FileAccept`、按同一顺序打开数据流；拉取方按同一顺序接受数据流。任何一方少发、乱序或跳过一条，对端都必须按协议错误处理，不得猜测匹配。
2. **源端不得阻塞等待 `FileDone`**：`FileDone` / `FileAbort` 是水位事件，源端收到后只记录并继续服务后续请求；落盘成败由拉取方用整文件哈希裁定。源端在发送期间被对端 reset（拉取方中止本轮、清空预取）时跳过该文件，**不结束会话**。
3. **拉取方的栅栏**：`FileAccept.offset > 0`（续传）的文件不得预取。续传前缀失配要整文件重试，重试会追加一条 `FileOpen`；只有栅栏保证重试时窗口为空、顺序对应不被打破。预取窗口只覆盖当前项之后**连续可预取**的文件，遇到栅栏即停止填充。
4. **中止语义**：拉取方本轮失败时，必须为每条已发出但未消费的请求收下对应的 `FileAccept` 并 reset 该数据流，然后才能复用会话；源端按第 2 条跳过。做不到就必须关闭连接，不能把失步的会话留给下一轮。
5. 未声明本能力位的对端仍只走逐文件往返：拉取方不得向它连发 `FileOpen`，源端行为与旧版一致。

## 七、错误码

`FaultCode`：

| 值 | 名称 | 触发场景 |
| --- | --- | --- |
| 0 | `UpgradeRequired` | 版本不兼容、缺少必需能力位 |
| 1 | `Unauthorized` | 未配对、超出授权范围 |
| 2 | `UnknownMapping` | 映射不存在或已删除 |
| 3 | `PathRejected` | 路径校验失败、折叠碰撞、Windows 不兼容 |
| 4 | `Busy` | 同步方向被占（严格 / 宽松的 G2 仲裁）、并发超限 |
| 5 | `Aborted` | 主动中止（取消同步、断点放弃） |
| 6 | `Internal` | 本端内部错误；`detail` 给可读原因，可含路径，但不得含私钥 / 凭据 |

`ByeReason`：`SessionEnd = 0`、`Shutdown = 1`、`IdleTimeout = 2`、`ProtocolFault = 3`。

## 八、发现公告（非会话协议）

会话协议之外，`discovery` 为热点 / 组播受限网络提供 UDP 广播发现兜底；不进入 `proto` 消息表、不提升 `proto_version`。公告的信任边界与发现语义见 `doc/Design.md`「发现与连接」「安全」。

| 项 | 规定 |
| --- | --- |
| 传输 | IPv4 UDP，监听 / 发送端口 `5354`（`discovery::fallback::BEACON_PORT`）；广播到各接口定向广播地址并向子网首地址单播一份，收到直接公告后单播回一条公告 |
| 周期与过期 | 每 5 秒公告一次，30 秒未收到即视为离线；正常停止时发 `Bye` 公告立即下线；启动后立即公告一次 |
| 长度 | 固定 26 字节；长度不等、magic / 版本不符、未知标志位、端口 0、中继来源非法一律静默丢弃 |
| 报文编码 | 整数小端；`prefix` 为设备 ID 前 8 字节，`protocol_version` 为 `u16`（当前 2），`port` 为对端 QUIC 监听端口 |
| 中继 | 源公告直接接收时地址取 UDP 源 IPv4；中继公告地址取报文内 `origin`。本机接口是来源所在子网首地址，或该接口不承载 IPv4 默认路由（热点主机，地址不限子网首地址）时把直接公告加中继标记后发往该子网定向广播；普通客户端不中继；中继公告不再回复 / 再中继 |
| 上下限 | 每个发现器最多保留 256 个公告来源；已过期的公告来源不占新条目；发现结果合并口径见 `doc/Design.md`「发现与连接」 |

| 偏移 | 长度 | 字段 | 规则 |
| --- | --- | --- | --- |
| 0 | 8 | `magic` | ASCII `LSYNCDSC` |
| 8 | 1 | `format_version` | 固定 `1` |
| 9 | 1 | `flags` | 位 0：中继；位 1：单播回复（收到后不再回复，避免往返循环）；位 2：`Bye`；其余位必须为 0 |
| 10 | 8 | `device_id_prefix` | 8 字节设备 ID 前缀 |
| 18 | 2 | `protocol_version` | 对端协议版本，小端 |
| 20 | 2 | `port` | 对端 QUIC 监听端口，小端，非 0 |
| 22 | 4 | `origin` | 中继公告为被中继来源 IPv4；直接公告必须为 `0.0.0.0` |

中继只转发发现公告；网络隔离边界见 `doc/Design.md`「发现与连接」。
