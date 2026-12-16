# 数据库规格

本文件是 `store` crate 的可执行规格：表 schema、列语义、事务边界与迁移规则。语义来源是 `doc/Design.md`；基线如何参与差异判定见 `doc/StateMachine.md`。

## 一、通用约定

| 项 | 规定 |
| --- | --- |
| 引擎 | SQLite 3（`rusqlite` bundled） |
| PRAGMA | `journal_mode=WAL`、`synchronous=NORMAL`、`busy_timeout=5000`、`foreign_keys=ON`、`temp_store=MEMORY` |
| schema 版本 | `PRAGMA user_version`，当前 `10`（见「迁移与演进」） |
| 表选项 | `STRICT`；需按主键整行读写的表用 `WITHOUT ROWID` |
| 时间 | Unix 毫秒，`INTEGER`；一律本机时钟，跨设备时钟不参与正确性判定 |
| 路径 | `BLOB`，原始字节（`OsStr` 字节序列），不做 lossy 转换 |
| 归一化键 | 协议相对路径由 `proto::path::PathBytes::key(PathStyle)` 产生；本机目录由 `platform::root_key` 在 `engine` 侧比较；`store` 只保留字节精确唯一索引作为二道防线 |
| 哈希 | `BLOB(32)`，BLAKE3 |
| 布尔 | `INTEGER`，`CHECK (col IN (0,1))` |
| 外键 | 开启 `foreign_keys=ON`；目录删除级联清理缓存 / 回收站，授权置空保留审计 |

命名：`path_key` 列永远是由路径派生的归一化键，`name_key` 列是由单段文件名派生的归一化键，均不手工填写；时间列以 `_at` 结尾；本机侧与远端侧字段分别由 `directories.local_path` 与 `directories.peer_device_id / mapping_id` 表达。

## 二、表结构

### 1. `devices` — 信任库

```sql
CREATE TABLE devices (
    device_id      BLOB    NOT NULL PRIMARY KEY CHECK (length(device_id) = 32),
    public_key     BLOB    NOT NULL CHECK (length(public_key) BETWEEN 32 AND 128),
    display_name   TEXT    NOT NULL DEFAULT '' CHECK (length(display_name) <= 64),
    trust_state    INTEGER NOT NULL DEFAULT 0 CHECK (trust_state IN (0,1,2)),
    paired_at      INTEGER,
    last_seen_at   INTEGER,
    last_addr      TEXT,
    created_at     INTEGER NOT NULL
) STRICT;
```

`device_id` 是 Ed25519 公钥指纹前 32 字节；`public_key` 是 SubjectPublicKeyInfo 公钥字节，用于 SPKI 固定与短码派生；`trust_state` 为 `0 = 待配对`、`1 = 已信任`、`2 = 已撤销`；`paired_at` 未配对为 `NULL`；`last_seen_at` / `last_addr` 只用于展示与手动 IP 兜底。**私钥绝不入本表**，短码不落库。`display_name` 在握手、配对落库与会话中的 `PeerNameChanged` 事件到达时刷新。

### 2. `directories` — 目录（本地 / 远端）

```sql
CREATE TABLE directories (
    directory_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    local_path      BLOB,
    peer_device_id  BLOB    REFERENCES devices(device_id) ON DELETE CASCADE,
    mapping_id      BLOB,
    name            TEXT    NOT NULL DEFAULT '' CHECK (length(name) <= 128),
    generation      INTEGER NOT NULL DEFAULT 0,
    manifest_digest BLOB    CHECK (manifest_digest IS NULL OR length(manifest_digest) = 32),
    published       INTEGER NOT NULL DEFAULT 0 CHECK (published IN (0,1)),
    paused          INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0,1)),
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    CHECK (mapping_id IS NULL OR length(mapping_id) = 16),
    CHECK ((local_path IS NULL) <> (mapping_id IS NULL))
) STRICT;

CREATE UNIQUE INDEX directories_local_path ON directories(local_path) WHERE local_path IS NOT NULL;
CREATE UNIQUE INDEX directories_remote ON directories(peer_device_id, mapping_id) WHERE mapping_id IS NOT NULL;
CREATE INDEX directories_published ON directories(created_at) WHERE published = 1;
```

`local_path` 是本机目录的平台编码绝对路径；远端目录为 `NULL`，不跨设备传输。`peer_device_id` / `mapping_id` 是远端共享目录的标识 `(设备, mapping_id)`；本机目录为 `NULL`。`name` 本地目录是展示 / 发布名（未共享且未发布时可为空）、远端目录是对端共享名。`generation` / `manifest_digest` 本地目录存扫描代数 / 摘要，远端目录存对端最近报告值。`published` 表示本地目录是否作为共享发布（与是否在「我的目录」中存在无关，所有本机目录都列出）；`paused` 表示共享是否暂停（撤销全部出向关系授权，关系保留供对端看到 `GrantRevoked`；恢复时换发新授权并保持同一 `mapping_id`）。移除目录只删本地记录与外向关系，要求非活动共享、无已接受镜像引用且无未恢复回收站条目。

**一个目录只有一份状态**：扫描结果、哈希缓存、监听、代数 / 摘要都按 `directory_id` 共享；同一目录可以同时被本机共享、被某台设备共享目录镜像。远端目录没有本机路径和文件属性，身份是 `(peer_device_id, mapping_id)`，改名不换身份。

### 3. `grants` — 读授权（不镜像）

```sql
CREATE TABLE grants (
    grant_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_device_id  BLOB    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    directory_id    INTEGER REFERENCES directories(directory_id) ON DELETE SET NULL,
    revoked_at      INTEGER,
    created_at      INTEGER NOT NULL
) STRICT;

CREATE INDEX grants_by_peer_dir ON grants(peer_device_id, directory_id);
```

授权只在本机存在，不镜像到对端；撤销后对端看到的映射降级为 `GrantRevoked`。`directory_id` 为 `NULL` 表示目录已删除，行保留用于审计；`revoked_at` 非 `NULL` 表示已撤销。**一条关系一份授权**，同一对端同一目录可同时有出向共享与入向镜像两条关系。创建本端关系时同事务为源目录创建授权；首次为镜像选择本机目录（`accepted` 0→1）时同事务为目标目录创建授权；删除关系时置 `revoked_at`（不物理删除）；撤销授权不删除关系；修改镜像本机目录时撤销旧授权、为新目录创建授权，并清空该关系的 `sync_state`。

### 4. `mappings` — 目录关系（半镜像）

```sql
CREATE TABLE mappings (
    mapping_id          BLOB    NOT NULL PRIMARY KEY CHECK (length(mapping_id) = 16),
    peer_device_id      BLOB    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    source_directory_id INTEGER NOT NULL REFERENCES directories(directory_id),
    target_directory_id INTEGER REFERENCES directories(directory_id),
    grant_id            INTEGER REFERENCES grants(grant_id) ON DELETE SET NULL,
    default_mode        INTEGER NOT NULL DEFAULT 0 CHECK (default_mode IN (0,1)),
    created_at          INTEGER NOT NULL,
    updated_at          INTEGER NOT NULL,
    origin              INTEGER NOT NULL DEFAULT 0 CHECK (origin IN (0,1)),
    accepted            INTEGER NOT NULL DEFAULT 1 CHECK (accepted IN (0,1)),
    missing_listings    INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX mappings_by_peer ON mappings(peer_device_id);
CREATE INDEX mappings_by_source ON mappings(source_directory_id);
CREATE INDEX mappings_by_target ON mappings(target_directory_id);
CREATE UNIQUE INDEX mappings_one_mirror ON mappings(target_directory_id)
    WHERE origin = 1 AND target_directory_id IS NOT NULL;
CREATE UNIQUE INDEX mappings_one_outgoing ON mappings(peer_device_id, source_directory_id)
    WHERE origin = 0;
```

`mapping_id` 创建端随机生成、双端同值，也是远端目录 `(peer, mapping_id)` 的身份。`source_directory_id` 本端创建时是本机目录、镜像时是远端目录；`target_directory_id` 本端创建时是远端目录、镜像选择本机目录后是本机目录，待接受镜像为 `NULL`。`default_mode`：`0 = 宽松`、`1 = 严格`，由接收端本地设置，列表对账不得覆盖。`origin`：`0 = 本端创建`、`1 = 对端创建`，只有 `origin = 0` 进入 `MappingsListing`。`accepted` 表示镜像是否已选择本机目录。`missing_listings` 是镜像连续缺失完整列表的次数，`>= 2` 才删除。

不变量：同一本机目录最多一条已接受的镜像关系；同一对端同一目录最多一条出向关系；同一本机目录可以被多条出向关系与一条镜像关系共用；父 / 子目录仍是不同目录，不允许嵌套重叠（`engine` 预检）。`MappingRecord` 读模型的 `local_root` / `share_id` / `generation` / `peer_generation` 由 `directories` 联接派生，不重复存储。

### 5. `hash_cache` — 哈希缓存

```sql
CREATE TABLE hash_cache (
    directory_id INTEGER NOT NULL REFERENCES directories(directory_id) ON DELETE CASCADE,
    path_key     BLOB    NOT NULL,
    size         INTEGER NOT NULL,
    mtime_ns     INTEGER NOT NULL,
    hash         BLOB    NOT NULL CHECK (length(hash) = 32),
    hashed_at    INTEGER NOT NULL,
    PRIMARY KEY (directory_id, path_key)
) STRICT, WITHOUT ROWID;
```

缓存键是 `(directory_id, path_key)`；同一目录的多条关系共用一份哈希。命中条件是 `size` 与 `mtime_ns` 与当前扫描结果**完全相同**。扫描完整时删除本次未出现的键；扫描不完整时保留。

拉取落盘成功后必须刷新该路径的缓存行（`size` / `mtime_ns` / `hash` 取自落盘结果），且**必须晚于 `fsync`**：先写缓存再刷盘的话，断电丢掉内容时缓存行会让坏内容被当成已同步。`mtime_ns` 必须写**落盘后的真实值**，不能写清单里的源端值：NTFS 只保留 100 ns、部分文件系统按秒取整，写源端值会让缓存永远无法命中并导致每轮全量重哈希。

### 6. `sync_state` — 基线

```sql
CREATE TABLE sync_state (
    mapping_id     BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    path_key       BLOB    NOT NULL,
    size           INTEGER NOT NULL,
    mtime_ns       INTEGER NOT NULL,
    hash           BLOB    NOT NULL CHECK (length(hash) = 32),
    synced_at      INTEGER NOT NULL,
    status         INTEGER NOT NULL DEFAULT 0 CHECK (status IN (0,1)),
    pending_since  INTEGER,
    PRIMARY KEY (mapping_id, path_key)
) STRICT, WITHOUT ROWID;

CREATE INDEX sync_state_pending ON sync_state(mapping_id) WHERE status = 1;
```

基线按**关系**存：同一目录的不同对端上次看到的状态不同，不能按目录共享。`status = 1` 是“保留本地”的待定终态，不计入同步后一致性校验的 `verify_diff`。

### 7. `sync_log` — 同步记录

```sql
CREATE TABLE sync_log (
    log_id           INTEGER PRIMARY KEY AUTOINCREMENT,
    mapping_id       BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    session_id       BLOB    NOT NULL CHECK (length(session_id) = 16),
    peer_device_id   BLOB    NOT NULL,
    mode             INTEGER NOT NULL CHECK (mode IN (0,1)),
    content_verified INTEGER NOT NULL DEFAULT 1 CHECK (content_verified IN (0,1)),
    started_at       INTEGER NOT NULL,
    finished_at      INTEGER,
    status           INTEGER NOT NULL DEFAULT 0 CHECK (status IN (0,1,2,3)),
    pulled_files     INTEGER NOT NULL DEFAULT 0,
    pulled_bytes     INTEGER NOT NULL DEFAULT 0,
    deleted_items    INTEGER NOT NULL DEFAULT 0,
    conflicted_items INTEGER NOT NULL DEFAULT 0,
    pending_items    INTEGER NOT NULL DEFAULT 0,
    verify_diff      INTEGER,
    abort_reason     TEXT
) STRICT;

CREATE UNIQUE INDEX sync_log_session ON sync_log(session_id);
CREATE INDEX sync_log_by_mapping ON sync_log(mapping_id, started_at DESC);
```

`status`：`0 = 进行中`、`1 = 一致`、`2 = 未完全一致（待定）`、`3 = 失败`；启动时把所有 `status = 0` 的行改写为 `3` 且 `abort_reason = 'interrupted'`。`content_verified = 0` 表示本次会话使用「按名称比较」口径：同路径条目未校验内容，`verify_diff` 只覆盖路径存在性；该列在会话开始时写入，不由拉取 / 删除计数推导。

### 8. `trash_index` — 回收站索引

```sql
CREATE TABLE trash_index (
    trash_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    directory_id  INTEGER NOT NULL REFERENCES directories(directory_id) ON DELETE CASCADE,
    session_id    BLOB    CHECK (session_id IS NULL OR length(session_id) = 16),
    original_path BLOB    NOT NULL,
    path_key      BLOB    NOT NULL,
    kind          INTEGER NOT NULL CHECK (kind IN (0,1)),
    size          INTEGER NOT NULL DEFAULT 0,
    hash          BLOB    CHECK (hash IS NULL OR length(hash) = 32),
    trash_path    BLOB    NOT NULL,
    deleted_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL,
    restored_at   INTEGER,
    UNIQUE (directory_id, trash_path)
) STRICT;

CREATE INDEX trash_pending ON trash_index(directory_id, expires_at) WHERE restored_at IS NULL;
```

回收站按**目录**存：同一目录的镜像与共享关系看到同一份可恢复列表；恢复只依赖目录路径，不依赖是哪条关系删的。磁盘元数据布局与崩溃恢复规则见 `doc/Testing.md`「回收站崩溃恢复」。

### 9. `settings` — 本机设置

```sql
CREATE TABLE settings (
    key   TEXT NOT NULL PRIMARY KEY CHECK (length(key) BETWEEN 1 AND 64),
    value TEXT NOT NULL
) STRICT, WITHOUT ROWID;
```

键值对只存本机偏好，不对账、不跨设备同步。当前唯一键是 `device_name`：改名即覆盖该行，下次启动优先于系统主机名默认值，后续握手用新名字，已有连接通过 `PeerNameChanged` 通知对端（见 `doc/Protocol.md`「改名通知」）；跨设备可见名称以握手与改名事件为准。写入前由 `store` 与 `engine` 双重校验（非空、≤64 字符、无控制字符）。

### 10. `ignore_rules` — 关系级忽略规则

```sql
CREATE TABLE ignore_rules (
    mapping_id BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    path_key   BLOB    NOT NULL CHECK (length(path_key) > 0),
    path       BLOB    NOT NULL CHECK (length(path) > 0),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (mapping_id, path_key)
) STRICT, WITHOUT ROWID;
```

规则属于关系，删除关系时级联删除；`path_key` 是协议归一化键，匹配按 `/` 分段做前缀，忽略目录即忽略整棵子树；`path` 是本机平台编码的相对路径，仅用于界面展示与回传命令。规则只影响本机计划与校验，不进入清单、不跨设备同步、不改变协议消息；同一关系重复添加保持原行（幂等）。被忽略的本机条目仍发布在清单里，避免对端严格模式把“清单里没有”误判成源端不存在。

### 11. `name_filters` — 全局名称过滤

```sql
CREATE TABLE name_filters (
    name_key   BLOB    NOT NULL PRIMARY KEY CHECK (length(name_key) > 0),
    name       TEXT    NOT NULL CHECK (length(CAST(name AS BLOB)) BETWEEN 1 AND 255),
    created_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
```

规则属于本机全部映射（不绑定关系），删除关系不级联；`name_key` 是单个文件名 / 目录名按平台风格归一化后的键（Windows / Android 折叠 ASCII 大小写并去尾随点空格，Debian 保留原始字节），`name` 是界面展示与回传命令的原始 UTF-8 名称（最长 255 字节，不含路径分隔符与控制字符）。匹配任意层级的同名文件 / 目录，目录命中时连带子树；被名称过滤命中的本机内容同样发布在清单里，规则只影响本机计划与校验，不进入清单、不跨设备同步、不改变协议消息。同一归一化键重复添加保持原行（幂等），本机最多 `MAX_NAME_FILTERS` 条；修改后作废当前预演。

### 12. `share_exclusions` — 共享范围排除

```sql
CREATE TABLE share_exclusions (
    directory_id INTEGER NOT NULL REFERENCES directories(directory_id) ON DELETE CASCADE,
    path_key     BLOB    NOT NULL CHECK (length(path_key) > 0),
    path         BLOB    NOT NULL CHECK (length(path) > 0),
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (directory_id, path_key)
) STRICT, WITHOUT ROWID;
```

规则属于**本机目录**（`directories.local_path IS NOT NULL`），随目录删除级联删除，单目录最多 `MAX_SHARE_EXCLUSIONS` 条。`path_key` 是协议归一化键，按 `/` 分段做前缀匹配；排除目录即从对外清单剔除整棵子树；`path` 是本机平台编码的相对路径，仅用于界面展示与回传命令。规则只改变**对外发布的清单**：生成清单时剔除命中条目并重算摘要，代数按发布摘要变化推进；本机完整扫描条目、哈希缓存、回收站与以该目录为目标的镜像计划不受影响。对端只看到剔除后的清单，与“源端不存在”不可区分；严格模式按源端缺失预演并在确认后移入回收站，宽松模式保留本机副本。规则不新增协议消息，同一目录重复添加保持原行（幂等）。

## 三、事务边界

| 场景 | 事务内容 |
| --- | --- |
| 扫描并更新缓存 | `hash_cache` 批量 upsert；按批次提交 |
| 代数推进 | `directories.generation + 1` 与 `directories.manifest_digest` 更新同事务 |
| 开始会话 | `sync_log` 插入 `mode` 与 `content_verified`（按名称口径为 `0`） |
| 拉取落盘 | 文件原子替换 → `sync_state` upsert + `sync_log` 计数更新（同一事务）→ 批量 `fsync` 成功后 → `hash_cache` 批量 upsert（另一个事务） |
| 删除入回收站 | 文件移动成功 → 解析本机目录 → `trash_index` insert → `sync_log.deleted_items + 1`，同事务 |
| 映射对账 | 远端目录节点与 `mappings` 的增 / 删 / 更新同事务；一轮完整列表一次提交 |
| 创建本端关系 | 复用 / 创建本机目录 → 创建远端目录节点 → `grants` 插入 → `mappings` 插入，同事务 |
| 添加目录 | 插入本机目录 `published = 0`（同路径复用并更新名称）；不建关系、不授权；选择立即共享时在同一命令内继续执行开启共享 |
| 修改目录 | 路径未变只更新名称；路径变化移动 / 并入目录节点，清空受影响关系的 `sync_state`，同事务；暂停 / 未共享目录可改，但不恢复授权 |
| 开启共享 | 未发布：本机目录置 `published = 1` → 为全部已配对设备建关系与授权；已暂停：`paused = 0` → 逐条换发新授权，`mapping_id` 不变，同事务 |
| 关闭共享 | `paused = 1` 并撤销全部出向授权；关系与基线保留，供对端看到 `GrantRevoked` |
| 移除目录 | 校验非活动共享、无已接受镜像、无未恢复回收站条目 → 删除出向关系并撤销授权 → 删除目录并级联清理；不删除磁盘文件 |
| 删除共享 | 删除出向关系并撤销授权；目录仍被镜像引用时保留，否则删除目录并级联清理 |
| 首次选择镜像本机目录 | 解析 / 创建本机目录 → `grants` 插入 → `mappings.target_directory_id` / `accepted` / 模式更新，同事务 |
| 删除关系 | `grants.revoked_at` 置位 → 删除 `mappings` → 清理无人引用的目录节点，同事务 |
| 修改镜像本机目录 | 旧授权撤销、新授权插入、`target_directory_id` 更新、清空该关系 `sync_state`，同事务 |
| 修改本机设置 | 单条 `settings` upsert；握手广播在事务提交成功后进行 |
| 新增 / 取消忽略规则 | 同一命令按路径逐条 insert / delete（逐条提交，单条失败保留已成功项）；预演结果在命令处理时作废 |
| 新增 / 删除名称过滤 | 单条 `name_filters` insert（`ON CONFLICT(name_key) DO NOTHING`）/ delete；预演结果在命令处理时作废 |
| 新增 / 取消共享排除 | 同一命令按路径逐条 `share_exclusions` insert / delete（逐条提交，单条失败保留已成功项）；预演结果在命令处理时作废；下次扫描按新规则重算发布摘要 / 代数 |
| 清理应用数据 | 先按清空回收站规则删除全部待恢复副本及其索引行（单条失败不回滚其余），再在单事务内删除 `sync_log` / `ignore_rules` / `share_exclusions` / `name_filters` / `sync_state` / `mappings` / `grants` / `trash_index` / `hash_cache` / `directories` / `devices` / `settings` 全部行并重置 `sqlite_sequence`；schema 与 `user_version` 不变，不触碰目录中的其他文件 |

WAL 的收益在并发与 fsync 抖动，**不**代表“防强杀”：崩溃恢复依赖补记规则与原子写。**拉取落盘**的临时文件位于 `<目录>/.localsync/tmp/<mapping_id>/`，不属于数据库；超过 30 天未更新的残留文件在下次拉取时清理。

## 四、迁移与演进

- schema 变更递增 `user_version`，并附升级脚本；迁移唯一实现在 `crates/store/src/schema.rs`，每版必须有 `v(N-1) → N` 的升级测试；
- 迁移在单事务内完成，失败回滚并保留原 `user_version`；
- 只加表 / 加列的迁移不得重写已有行；需要重建表时，迁移期间临时 `PRAGMA foreign_keys=OFF` 与 `legacy_alter_table=ON`，重建后恢复并用 `PRAGMA foreign_key_check` 校验；
- `hash_cache` 与 `sync_state` 可重建；`devices`、`directories`、`grants`、`mappings`、`trash_index` 必须保留；
- 迁移只按路径原始字节归并；`engine` 启动后以 `platform::root_key` 做归一化查找，必要时合并大小写 / 尾随分隔符变体。

当前 `user_version = 10`。v1 → v10 的逐版变更、升级脚本与升级测试都在 `crates/store/src/schema.rs` 与其测试中；本文档只维护当前 schema、迁移规则与必须保留的表，不维护版本日志。

## 五、归属与边界

| 内容 | 归属 |
| --- | --- |
| DDL、升级脚本、行映射 | `store` |
| 协议路径归一化键 | `proto::path`（`store` 只存储） |
| 本机目录归一化键 | `platform::root_key`（`engine` 调用，`store` 只存原始路径） |
| 哈希计算 | `fs`（`store` 只存结果） |
| 会话状态、冲突终局 | `engine`（`store` 不判定业务状态） |
| 跨 FFI | 禁止传入 `Connection`、文件句柄；只传 DTO |

持久化类型只属于 `store`：`engine` 与边界层使用 DTO，由 `store` 显式映射。
