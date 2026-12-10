# 数据库规格

本文件是 `store` crate 的可执行规格：十张表的 schema、列语义、事务边界与迁移规则。语义来源是 `doc/Design.md`。

## 一、通用约定

| 项 | 规定 |
| --- | --- |
| 引擎 | SQLite 3（`rusqlite` bundled） |
| PRAGMA | `journal_mode=WAL`、`synchronous=NORMAL`、`busy_timeout=5000`、`foreign_keys=ON`、`temp_store=MEMORY` |
| schema 版本 | `PRAGMA user_version`（当前 `8`；目录与关系模型引入 `5`，`sync_log` 口径列引入 `6`，本机设置表引入 `7`，关系级忽略规则引入 `8`，见第四节） |
| 表选项 | `STRICT`（列类型受检）+ 主键单列的普通表；`WITHOUT ROWID` 用于纯键值缓存表 |
| 时间 | Unix 毫秒，`INTEGER`；一律本机时钟，跨设备时钟不参与正确性判定 |
| 路径 | `BLOB`，原始字节（`OsStr` 字节序列），不做 lossy 转换 |
| 归一化键 | 协议相对路径由 `proto::path::PathBytes::key(PathStyle)` 产生；本机目录由 `platform::root_key` 在 `engine` 侧比较，`store` 只保留字节精确唯一索引作为二道防线 |
| 哈希 | `BLOB(32)`，BLAKE3 |
| 布尔 | `INTEGER`，`CHECK (col IN (0,1))` |
| 外键 | 开启 `foreign_keys=ON`；目录删除级联清理缓存 / 回收站，授权置空保留审计 |

命名：

- `path_key` 列永远是由路径派生的归一化键，不手工填写；
- 时间列以 `_at` 结尾；
- 本机侧字段与远端侧字段分别由 `directories.local_path` 与 `directories.peer_device_id / mapping_id` 表达。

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

| 列 | 语义 |
| --- | --- |
| `device_id` | Ed25519 公钥指纹前 32 字节（见 `doc/Protocol.md` 第二节） |
| `public_key` | SubjectPublicKeyInfo 公钥字节，用于 SPKI 固定与短码派生 |
| `trust_state` | `0 = 待配对`、`1 = 已信任`、`2 = 已撤销` |
| `paired_at` | 配对完成时间；未配对为 `NULL` |
| `last_seen_at` / `last_addr` | 最近成功连接的时间与地址，仅用于展示与手动 IP 兜底 |

**私钥绝不入本表**：私钥只存系统安全存储；短码不落库。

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

| 列 | 语义 |
| --- | --- |
| `local_path` | 本机目录的平台编码绝对路径；远端目录为 `NULL`，不跨设备传输 |
| `peer_device_id` / `mapping_id` | 远端共享目录的标识 `(设备, mapping_id)`；本机目录为 `NULL` |
| `name` | 本地目录是发布名；远端目录是对端共享名 |
| `generation` / `manifest_digest` | **本地目录**的扫描代数 / 摘要；远端目录保存对端最近报告的代数 / 摘要 |
| `published` | 本地目录是否作为共享发布；远端目录恒为 `0` |
| `paused` | 本地共享是否已暂停：撤销全部出向关系授权，关系保留供对端看到 `GrantRevoked` |

**一个目录只有一份状态**：扫描结果、哈希缓存、监听、代数 / 摘要都按 `directory_id` 共享；同一目录可以同时被本机共享、被某台设备共享目录镜像。

**远端目录**没有本机路径和文件属性，只保存对端给的名称与代数 / 摘要；它的身份是 `(peer_device_id, mapping_id)`，改名不换身份。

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

| 列 | 语义 |
| --- | --- |
| `directory_id` | 本机暴露给对端的目录；目录删除后置 `NULL`，行保留用于审计 |
| `revoked_at` | 撤销时间；非 `NULL` 表示已撤销 |

授权是本地安全边界：**只在本机存在，不镜像到对端**。撤销后对端看到的映射降级为 `GrantRevoked`。

**与关系的联动**：

- **一条关系一份授权**：不再按 `(对端, 目录)` 唯一；同一对端同一目录可以同时有出向共享与入向镜像两条关系，撤销一条不会误伤另一条；
- 创建本端关系时，同事务为源目录创建 `grant`（暴露该目录）；
- 首次为镜像选择本机目录（`accepted` 0→1）时，同事务为目标目录创建 `grant`，使创建端也能反向拉取；
- 删除关系时把对应 `grant` 置 `revoked_at`（保留行），不物理删除；
- 撤销授权不删除关系，只让对端看到 `GrantRevoked`；
- 修改镜像的本机目录时，撤销旧授权、为新目录创建授权，并清空该关系的 `sync_state`；旧目录的哈希缓存属于目录，只有目录被删除时才清理。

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

| 列 | 语义 |
| --- | --- |
| `mapping_id` | 创建端随机生成，双端同值；也是远端目录 `(peer, mapping_id)` 的身份 |
| `source_directory_id` | 源目录：本端创建时是本机目录，镜像时是远端目录 |
| `target_directory_id` | 目标目录：本端创建时是远端目录，镜像选择本机目录后是本机目录；待接受镜像为 `NULL` |
| `default_mode` | `0 = 宽松`、`1 = 严格`；由接收端本地设置，列表对账不得覆盖 |
| `origin` | `0 = 本端创建`、`1 = 对端创建`；只有 `origin = 0` 进入 `MappingsListing` |
| `accepted` | 镜像是否已选择本机目录；待接受行为 `0` |
| `missing_listings` | 镜像连续缺失完整列表的次数；`>= 2` 才删除 |

不变量（DDL 部分表达，其余由 `store` 方法校验）：

- 同一本机目录最多一条已接受的镜像关系（`mappings_one_mirror`）；
- 同一对端同一目录最多一条出向关系（`mappings_one_outgoing`）；
- 同一本机目录可以被多条出向关系（共享给多台设备）和一条镜像关系共用；
- 父 / 子目录仍是不同目录，不允许嵌套重叠（`engine` 预检）。

`MappingRecord` 的读模型仍保留 `local_root` / `share_id` / `generation` / `peer_generation` 等字段，由 `directories` 联接派生：`share_id` 在本端创建的关系上等于 `source_directory_id`，镜像为 `NULL`。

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

缓存键是 `(directory_id, path_key)`；同一目录的多条关系共用一份哈希。命中条件是 `size` 与 `mtime_ns` 与当前扫描结果 **完全相同**。扫描完整时删除本次未出现的键；扫描不完整时保留。

拉取落盘成功后必须刷新该路径的缓存行（`size` / `mtime_ns` / `hash` 取自落盘结果）：缓存行只按 `size + mtime_ns` 命中，若保留旧哈希，下一轮扫描会把已经一致的文件误判成“对方已更新”并重复替换。刷新**必须晚于 `fsync`**（整轮结束前批量写入，见 `doc/Design.md`「持久化时机」）：先写缓存再刷盘的话，断电丢掉内容时缓存行会让坏内容被当成已同步。`mtime_ns` 必须写**落盘后的真实值**，不能写清单里的源端值：NTFS 只保留 100 ns、部分文件系统按秒取整，源端纳秒会在替换时被截断，写源端值会让缓存永远无法命中并导致每轮全量重哈希。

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

基线仍然按**关系**存：同一目录的不同对端上次看到的状态不同，不能按目录共享。`status = 1` 是"保留本地"的待定终态，不计入同步后一致性校验的 `verify_diff`。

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

启动时把所有 `status = 0` 的行改写为 `status = 3` 且 `abort_reason = 'interrupted'`。

`content_verified = 0` 表示本次会话使用「按名称比较」口径（`CompareMode::NameOnly`）：同路径条目未校验内容，
`verify_diff` 只覆盖路径存在性。会话开始时写入，**不** 由拉取 / 删除的计数推导。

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

回收站按**目录**存：同一目录的镜像与共享关系看到同一份可恢复列表；恢复只依赖目录路径，不依赖是哪条关系删的。元数据文件布局与崩溃恢复规则不变。

### 9. `settings` — 本机设置

```sql
CREATE TABLE settings (
    key   TEXT NOT NULL PRIMARY KEY CHECK (length(key) BETWEEN 1 AND 64),
    value TEXT NOT NULL
) STRICT, WITHOUT ROWID;
```

键值对只存本机偏好，不对账、不跨设备同步。当前唯一的键是 `device_name`（展示用设备名，默认取系统主机名）：改名即覆盖该行，下次启动优先于默认值，后续握手用新名字；跨设备可见的名称仍以 `Hello.device_name` 为准，本表不参与协议。写入前由 `store` 与 `engine` 双重校验（非空、≤64 字符、无控制字符）。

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

| 列 | 语义 |
| --- | --- |
| `mapping_id` | 规则所属关系；删除关系时级联删除 |
| `path_key` | 协议归一化键；匹配按 `/` 分段做前缀，忽略目录即忽略整棵子树 |
| `path` | 本机平台编码的相对路径，仅用于界面展示与回传命令 |
| `created_at` | 规则创建时间（Unix 毫秒） |

规则是**本机关系上的偏好**：只影响本机生成计划与同步后校验，不进入清单、不跨设备同步、不改变协议消息。同一相对路径在不同关系上互不影响；同一关系的重复添加保持原行（幂等）。被忽略的本机条目仍发布在清单里，避免对端严格模式把“清单里没有”误判成源端不存在而删除自己的副本。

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
| 创建共享目录 | 本机目录置 `published = 1` → 为全部已配对设备建关系与授权，同事务 |
| 修改共享目录 | 路径未变：只更新目录名与远端节点名；路径变化：移动目录节点（新路径）或把出向关系并入已存在的目录节点（旧路径保留镜像），清空受影响关系的 `sync_state`，同事务 |
| 删除共享目录 | 删除出向关系并撤销授权；目录仍被镜像引用时保留，否则删除目录并级联清理哈希 / 回收站 |
| 首次选择镜像的本机目录 | 解析 / 创建本机目录 → `grants` 插入 → `mappings.target_directory_id` / `accepted` / 模式更新，同事务 |
| 删除关系 | `grants.revoked_at` 置位 → 删除 `mappings` → 清理无人引用的远端 / 本机目录节点，同事务 |
| 修改镜像本机目录 | 旧授权撤销、新授权插入、`target_directory_id` 更新、清空该关系 `sync_state`，同事务 |
| 修改本机设置 | 单条 `settings` upsert；握手广播在事务提交成功后进行 |
| 新增 / 取消忽略规则 | 同一命令按路径逐条 `ignore_rules` insert / delete（逐条提交，单条失败保留已成功项）；预演结果在命令处理时作废 |

WAL 的收益在并发与 fsync 抖动，**不** 代表"防强杀"：崩溃恢复依赖补记规则与原子写。

**拉取落盘**：临时文件位于 `<目录>/.localsync/tmp/<mapping_id>/`，不属于数据库；超过 30 天未更新的残留文件在下次拉取时清理。

## 四、迁移与演进

- schema 变更递增 `user_version`，并附升级脚本；
- v5 是**目录 / 关系重建**：迁移期间临时 `PRAGMA foreign_keys=OFF` 与 `legacy_alter_table=ON`，重建后恢复并使用 `PRAGMA foreign_key_check` 校验；
- v6 只加列，不重建表：`sync_log.content_verified` 默认 `1`，历史会话一律视为已校验内容；
- v7 只新增 `settings` 表，不重建已有表；旧库没有该表时迁移后为空（设备名回到默认值）；
- v8 只新增 `ignore_rules` 表，不重建已有表；旧库迁移后规则为空（所有条目照常同步）；
- 迁移在单事务内完成，失败回滚并保留原 `user_version`；
- `hash_cache` 与 `sync_state` 可重建；`devices`、`directories`、`grants`、`mappings`、`trash_index` 必须保留。

### v1 → v2（M3）

```sql
ALTER TABLE mappings ADD COLUMN origin INTEGER NOT NULL DEFAULT 0 CHECK (origin IN (0,1));
ALTER TABLE mappings ADD COLUMN accepted INTEGER NOT NULL DEFAULT 1 CHECK (accepted IN (0,1));
ALTER TABLE mappings ADD COLUMN missing_listings INTEGER NOT NULL DEFAULT 0;
```

### v2 → v3（本地共享目录）

```sql
CREATE TABLE shares (...);
CREATE UNIQUE INDEX shares_root ON shares(root_path);
ALTER TABLE mappings ADD COLUMN share_id INTEGER REFERENCES shares(share_id) ON DELETE CASCADE;
INSERT INTO shares (...) SELECT local_root, ... FROM mappings WHERE origin = 0 GROUP BY local_root;
UPDATE mappings SET share_id = (SELECT share_id FROM shares WHERE shares.root_path = mappings.local_root) WHERE origin = 0;
```

### v3 → v4（共享目录名称与接收端模式）

```sql
ALTER TABLE shares ADD COLUMN name TEXT NOT NULL DEFAULT '' CHECK (length(name) <= 128);
ALTER TABLE mappings ADD COLUMN name TEXT NOT NULL DEFAULT '' CHECK (length(name) <= 128);
```

### v4 → v5（目录与关系模型）

1. 新建 `directories`：从 `shares` 回填已发布本地目录；从 `mappings.local_root` 补齐未归并的本地目录；为每条映射建一个 `(peer, mapping_id)` 远端目录节点。
2. 新建 `mappings`：`origin = 0` 的源目录是本机目录、目标是远端节点；`origin = 1` 的源是远端节点，目标在 `accepted = 1` 时是本机目录，否则为 `NULL`。
3. 重建 `grants`：`root_path` 换成本地 `directory_id`，保留 `grant_id` 与 `revoked_at`；去掉 `(peer, root_path)` 唯一约束。
4. 重建 `hash_cache` 为 `(directory_id, path_key)`，同目录去重。
5. 重建 `trash_index` 为本机 `directory_id`。
6. 删除旧 `mappings` / `grants` / `hash_cache` / `trash_index` / `shares` 并重命名新表；建立 `mappings_one_mirror` / `mappings_one_outgoing` 等索引。

迁移只按路径原始字节归并；`engine` 启动后以 `platform::root_key` 做归一化查找，必要时合并大小写 / 尾随分隔符变体。

### v5 → v6（会话口径留痕）

```sql
ALTER TABLE sync_log
    ADD COLUMN content_verified INTEGER NOT NULL DEFAULT 1 CHECK (content_verified IN (0,1));
```

单事务内执行；`ADD COLUMN` 只追加，不重写已有行。

### v6 → v7（本机设置）

```sql
CREATE TABLE settings (
    key   TEXT NOT NULL PRIMARY KEY CHECK (length(key) BETWEEN 1 AND 64),
    value TEXT NOT NULL
) STRICT, WITHOUT ROWID;
```

单事务内建表并递增 `user_version`；只加表，不重写已有行。

### v7 → v8（关系级忽略规则）

```sql
CREATE TABLE ignore_rules (
    mapping_id BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    path_key   BLOB    NOT NULL CHECK (length(path_key) > 0),
    path       BLOB    NOT NULL CHECK (length(path) > 0),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (mapping_id, path_key)
) STRICT, WITHOUT ROWID;
```

单事务内建表并递增 `user_version`；只加表，不重写已有行。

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
