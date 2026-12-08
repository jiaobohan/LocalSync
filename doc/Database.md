# 数据库规格

本文件是 `store` crate 的可执行规格：八张表的 schema、列语义、事务边界与迁移规则。语义来源是 `doc/Design.md`。

## 一、通用约定

| 项 | 规定 |
| --- | --- |
| 引擎 | SQLite 3（`rusqlite` bundled） |
| PRAGMA | `journal_mode=WAL`、`synchronous=NORMAL`、`busy_timeout=5000`、`foreign_keys=ON`、`temp_store=MEMORY` |
| schema 版本 | `PRAGMA user_version`（当前 `4`；映射对账引入 `2`，本地共享目录引入 `3`，名称与接收端模式引入 `4`，见第四节） |
| 表选项 | `STRICT`（列类型受检）+ 主键单列的普通表；`WITHOUT ROWID` 用于纯键值缓存表 |
| 时间 | Unix 毫秒，`INTEGER`；一律本机时钟，跨设备时钟不参与正确性判定 |
| 路径 | `BLOB`，原始字节（`OsStr` 字节序列），不做 lossy 转换 |
| 归一化键 | `BLOB`，由 `proto::path::PathBytes::key(PathStyle)` 产生，是去重与比对的唯一依据 |
| 哈希 | `BLOB(32)`，BLAKE3 |
| 布尔 | `INTEGER`，`CHECK (col IN (0,1))` |
| 外键 | 开启 `foreign_keys=ON`；映射删除级联清理缓存与基线 |

命名：

- `path_key` 列永远是由 `path` 派生的归一化键，不手工填写；
- 时间列以 `_at` 结尾；
- 区分"源端 / 本机"的镜像字段以 `peer_` 前缀标记。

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

### 2. `grants` — 读授权（不镜像）

```sql
CREATE TABLE grants (
    grant_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_device_id  BLOB    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    root_path       BLOB    NOT NULL,
    revoked_at      INTEGER,
    created_at      INTEGER NOT NULL,
    UNIQUE (peer_device_id, root_path)
) STRICT;
```

| 列 | 语义 |
| --- | --- |
| `root_path` | 本机暴露给对端的目录绝对路径（也可指向文件，单文件共享）；平台编码字节，由 `platform::encode_path` / `decode_path` 无损互转，`store` 不假设 UTF-8 |
| `revoked_at` | 撤销时间；非 `NULL` 表示已撤销，行保留用于历史审计 |

授权是本地安全边界：**只在本机存在，不镜像到对端**。撤销后对端看到的映射降级为 `GrantRevoked`。

**与映射的联动（M3）**：

- 创建映射时，同事务为本端 `local_root` 创建或复用对目标对端的 `grant`（暴露该目录）；
- 首次为映射选择本机目录（`accepted` 0→1）时，同事务为本端所选 `local_root` 创建或复用对创建端的 `grant`，使创建端也能反向拉取；界面不单设接受步骤；
- 复用同 `(peer_device_id, root_path)` 的现有行；若已撤销，清 `revoked_at` 重新启用（M3 不保留同一目录的多次授予 / 撤销历史）；
- 删除映射时，同事务把对应 `grant` 置 `revoked_at`（保留行做审计），不物理删除；
- 撤销授权不删除映射，只让对端看到 `GrantRevoked`；
- 修改已接受映射的本机目录时，同事务撤销旧授权、为新目录创建 / 启用授权，并清空该映射的 `hash_cache` / `sync_state`、把本机 `generation` / `manifest_digest` 归零（`peer_generation` / `peer_digest` 描述对端目录，保留）；尚未选择本机目录、授权已撤销或仍有未恢复回收站条目的映射拒绝修改。

### 3. `shares` — 本地共享目录（不镜像）

```sql
CREATE TABLE shares (
    share_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    root_path    BLOB    NOT NULL,
    name         TEXT    NOT NULL DEFAULT '' CHECK (length(name) <= 128),
    default_mode INTEGER NOT NULL DEFAULT 0 CHECK (default_mode IN (0,1)),
    paused       INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0,1)),
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX shares_root ON shares(root_path);
```

| 列 | 语义 |
| --- | --- |
| `root_path` | 本机共享目录的平台编码绝对路径；只在本机存在，不跨设备传输 |
| `name` | 展示名（≤128 字节 UTF-8，不含控制字符）；默认为本机路径，接收端只看到此名称 |
| `default_mode` | v3 历史列，不再读取或写入；共享项不再持有同步模式，保留列仅为迁移兼容 |
| `paused` | `1 = 已暂停`：撤销全部物化映射的授权，保留映射供对端看到 `GrantRevoked` |

共享目录是**本机设置**：不依赖连接，也不要求先有配对设备。当前策略是全部已配对设备可见；每个已配对设备通过 `mappings.share_id` 物化一条独立映射，新配对设备在配对成功后自动补齐。共享项的增删改与物化映射在同一事务内完成；删除共享项会撤销所有对端授权并级联删除映射、缓存与基线。

### 4. `mappings` — 映射（半镜像）

```sql
CREATE TABLE mappings (
    mapping_id       BLOB    NOT NULL PRIMARY KEY CHECK (length(mapping_id) = 16),
    peer_device_id   BLOB    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    local_root       BLOB    NOT NULL,
    grant_id         INTEGER REFERENCES grants(grant_id) ON DELETE SET NULL,
    -- M7（schema v3）新增：共享项物化来源；镜像映射为 NULL
    share_id         INTEGER REFERENCES shares(share_id) ON DELETE CASCADE,
    name             TEXT    NOT NULL DEFAULT '' CHECK (length(name) <= 128),
    default_mode     INTEGER NOT NULL DEFAULT 0 CHECK (default_mode IN (0,1)),
    generation       INTEGER NOT NULL DEFAULT 0,
    manifest_digest  BLOB    CHECK (manifest_digest IS NULL OR length(manifest_digest) = 32),
    peer_generation  INTEGER NOT NULL DEFAULT 0,
    peer_digest      BLOB    CHECK (peer_digest IS NULL OR length(peer_digest) = 32),
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    -- M3（schema v2）新增：只追加，迁移见第四节
    origin           INTEGER NOT NULL DEFAULT 0 CHECK (origin IN (0,1)),
    accepted         INTEGER NOT NULL DEFAULT 1 CHECK (accepted IN (0,1)),
    missing_listings INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX mappings_by_peer ON mappings(peer_device_id);
CREATE INDEX mappings_by_share ON mappings(share_id) WHERE share_id IS NOT NULL;
```

| 列 | 镜像 | 语义 |
| --- | --- | --- |
| `mapping_id` | 是 | 创建端随机生成，双端同值 |
| `peer_device_id` | 是 | 对端设备 |
| `default_mode` | 否 | `0 = 宽松`（接收端默认）、`1 = 严格`；接收端首次选择本机目录时设置，列表对账不得覆盖；单次同步可临时覆盖 |
| `local_root` | 否 | 本机目录绝对路径（平台编码字节，由 `platform` 编解码）；`accepted = 0` 时为空字节（尚未选择）；对端看到的是它自己的本地路径 |
| `grant_id` | 否 | 本机对创建端的授权；尚未选择本机目录时为 `NULL`；撤销写 `grants.revoked_at`，不置 `NULL`（v1 遗留的 `NULL` 视为已撤销） |
| `share_id` | 否 | 本端共享项；同一共享项在每个已配对设备上各有一条映射，镜像映射与旧命令行映射为 `NULL` |
| `name` | 是 | 共享目录展示名；创建端列表下发，镜像端只保存名称，不保存源端路径 |
| `generation` | 否 | **本机目录**的代数，内容变更时递增 |
| `manifest_digest` | 否 | **本机目录**当前代数的清单摘要 |
| `peer_generation` | 缓存 | 对端上次报告的代数，仅用于"代数未变则跳过清单交换" |
| `peer_digest` | 缓存 | 对端上次报告的摘要 |
| `origin` | 否 | `0 = 本端创建`、`1 = 对端创建`；只有 `origin = 0` 的行进入 `MappingsListing` |
| `accepted` | 否 | `0 = 本地目录未选`（对端共享的镜像，界面仍直接展示为共享目录）、`1 = 已选择`；只有已选择的行参与扫描与同步 |
| `missing_listings` | 否 | `origin = 1` 的行连续多少次完整列表缺失；`>= 2` 才删除，见到即清零 |

镜像字段的权威方是**创建端**（`origin = 0` 的那台）：

- `default_mode` 只由创建端修改；对端收到列表后只读应用，不本地改写；
- `generation` / `manifest_digest` 描述本机目录，永远属于本端，不从对端列表覆盖；
- `peer_generation` / `peer_digest` 是缓存，来源是对端列表或 `ManifestOpen` 响应，丢弃只多走一次清单交换；
- 不以设备时钟做 LWW。

不变量（由 `store` 校验，DDL 无法表达跨列约束）：`accepted = 0 ⇒ local_root` 为空字节且 `grant_id` 为 `NULL`；`accepted = 1 ⇒ local_root` 非空。已接受行的 `grant_id` 为 `NULL` 时视为授权已撤销（仅兼容 v1 数据；新代码用 `revoked_at` 表达撤销）。

### 5. `hash_cache` — 哈希缓存

```sql
CREATE TABLE hash_cache (
    mapping_id  BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    path_key    BLOB    NOT NULL,
    size        INTEGER NOT NULL,
    mtime_ns    INTEGER NOT NULL,
    hash        BLOB    NOT NULL CHECK (length(hash) = 32),
    hashed_at   INTEGER NOT NULL,
    PRIMARY KEY (mapping_id, path_key)
) STRICT, WITHOUT ROWID;
```

缓存键是 `(mapping_id, path_key)`，命中条件是 `size` 与 `mtime_ns` 与当前扫描结果 **完全相同**。任一不符即视为未命中并重算哈希（`mtime` 容差只用于跨设备 mtime 比较，不参与本表命中，也不写进本表）。

扫描**完整**时删除本次未出现的键（文件已不存在），避免缓存无限增长；扫描不完整时保留，防止因暂时读不到而丢掉仍有效的缓存。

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

| 列 | 语义 |
| --- | --- |
| `size` / `mtime_ns` / `hash` | 上一次两侧一致时的本机快照 |
| `status` | `0 = 一致`、`1 = 待定`（冲突选择"保留本地"后的终态） |
| `pending_since` | 进入待定的时间；`status = 0` 时为 `NULL` |

**M6 待定语义**：`status = 1` 的基线在 `diff` 里按 `Baseline.pending` 处理，一律视为 `Different(Both)`，直到用户重新选择并成功覆盖 / 归档；目录没有哈希，用全零摘要占位，占位值不参与判定。待定项不计入同步后一致性校验的 `verify_diff`。

基线是判定"单方修改 / 双方修改"的 **唯一** 依据（见 `doc/StateMachine.md`）。不允许旁路本表另建状态：缺失基线行即"无基线"，等价于双方均有且不同时按冲突处理。

### 7. `sync_log` — 同步记录

```sql
CREATE TABLE sync_log (
    log_id           INTEGER PRIMARY KEY AUTOINCREMENT,
    mapping_id       BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    session_id       BLOB    NOT NULL CHECK (length(session_id) = 16),
    peer_device_id   BLOB    NOT NULL,
    mode             INTEGER NOT NULL CHECK (mode IN (0,1)),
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

| 列 | 语义 |
| --- | --- |
| `status` | `0 = 进行中`、`1 = 一致`、`2 = 未完全一致`、`3 = 失败` |
| `verify_diff` | 同步后一致性校验的差异条目数；`NULL` = 未执行校验 |
| `abort_reason` | 中断原因（含强杀后重启补记的 `interrupted`） |

启动时把所有 `status = 0` 的行改写为 `status = 3` 且 `abort_reason = 'interrupted'`，作为崩溃恢复的一部分。

### 8. `trash_index` — 回收站索引

```sql
CREATE TABLE trash_index (
    trash_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    mapping_id    BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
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
    UNIQUE (mapping_id, trash_path)
) STRICT;

CREATE INDEX trash_pending ON trash_index(mapping_id, expires_at) WHERE restored_at IS NULL;
```

| 列 | 语义 |
| --- | --- |
| `original_path` / `path_key` | 被删除或覆盖前的原位置 |
| `trash_path` | `.localsync/trash/<时间戳>[-序号>/<相对路径>` 的实际落点；同目录的 `.localsync` 文件存移动元数据（T2 崩溃恢复用，不入库） |
| `expires_at` | `deleted_at + 30 天`；到期由清理任务删除 |
| `restored_at` | 撤销时间；非 `NULL` 表示已恢复 |

索引行与文件移动必须同事务：先移动成功再写行，移动失败不写行。行存在但 `trash_path` 不存在的记录视为已丢失，展示时标记 `missing` 并可清理。

**崩溃恢复**：移动前先在时间戳目录写 `.localsync` 元数据（原相对路径 / 类型 / 大小 / 删除时间）；移动成功但索引未写时，宿主启动、CLI `trash list` 与每轮同步执行开头调用 `Engine::recover_trash_index()` 从元数据补记索引。没有元数据的旧版孤儿目录保持原状，不自动认领。

**M6 落地约定**：

- `original_path` / `trash_path` 存**平台编码的相对路径**（Unix 原始字节 / Windows UTF-16LE），由 `platform::encode_path` / `decode_path` 无损互转；表里没有独立编码列；
- `record_trash` 在写索引的同一事务里删除该 `path_key` 的旧基线，并给 `sync_log.deleted_items + 1`；文件移动失败或索引写失败都必须回滚（索引失败时调用方尽力把文件移回）；
- 同一毫秒内多次删除用时间戳目录后缀 `-1`、`-2` 区分，不覆盖已有回收站内容；
- 过期清理先删文件 / 目录，再删索引行；有移动元数据但无索引行的孤儿由启动 / 下一轮同步补记，旧版无元数据目录不在自动清理范围；
- 恢复要求目标路径不存在，绝不覆盖；恢复后不写基线，下一轮同步按实际内容重新判定。

## 三、事务边界

| 场景 | 事务内容 |
| --- | --- |
| 扫描并更新缓存 | `hash_cache` 批量 upsert；按批次提交，不重哈希未变化文件 |
| 代数推进 | `mappings.generation + 1` 与 `mappings.manifest_digest` 更新同事务 |
| 拉取落盘 | 文件原子替换 → `sync_state` upsert → `sync_log` 计数更新，三者同事务 |
| 删除入回收站 | 文件移动成功 → `trash_index` insert → `sync_log.deleted_items + 1`，同事务 |
| 会话开始 / 结束 | 开始写 `status = 0` 行；结束写 `finished_at` 与 `status`、`verify_diff` |
| 映射对账 | `mappings` 的增 / 删 / 镜像字段更新与 `missing_listings` 计数同事务；一轮完整列表一次提交 |
| 创建映射 | `mappings` 插入与 `grants` 创建 / 启用、`grant_id` 回填，同事务；本端共享映射同时写 `shares` 或复用已有共享项 |
| 创建共享目录 | `shares` 插入与全部已配对设备的 `mappings` / `grants` 物化，同事务；共享项与映射都写入名称 |
| 修改共享目录 | `shares.root_path` / `name` 与所有物化映射的 `local_root` / `name` / `grant_id` / 代数 / 摘要更新，并清空各映射 `hash_cache` / `sync_state`，同事务 |
| 删除共享目录 | 所有物化映射对应 `grants.revoked_at` 置位，删除 `shares` 并级联删除映射，同事务 |
| 首次选择镜像映射的本机目录 | 接收端写 `local_root`、`grant_id`、`default_mode` 与 `accepted = 1`，同事务；由首次预演隐式提交 |
| 接受映射（内部） | `mappings.local_root` + `accepted = 1` + `grant_id` 与 `grants` 创建 / 启用，同事务 |
| 删除映射 | `mappings` 删除与对应 `grants.revoked_at` 置位，同事务 |
| 修改本机目录 | 旧 `grants.revoked_at` 置位、新授权创建 / 启用、`mappings.local_root` / `grant_id` / 本机代数 / 本机摘要更新，并清空该映射 `hash_cache` / `sync_state`，同事务 |

WAL 的收益在并发与 fsync 抖动，**不** 代表"防强杀"：崩溃恢复依赖上表的补记规则与原子写，不依赖日志模式。

**拉取落盘的实际顺序（M5）**：临时文件写完 → `sync_all` → 哈希校验 → 原子替换目标 → `sync_state` upsert 与 `sync_log.pulled_files/pulled_bytes` 更新在同一事务。

- 替换前崩溃：目标保持旧内容，临时文件保留供续传；
- 替换后、事务提交前崩溃：目标内容已是新版本，但基线仍是旧值；下一轮按哈希重新判定，不会误删；
- 启动恢复：`sync_log.status = 0` 的行补记为 `3 / interrupted`，由 CLI 打开数据库时执行；
- 拉取临时文件位于 `<映射根>/.localsync/tmp/<mapping_id>/`，不属于数据库；超过 30 天未更新的残留文件在下次拉取时清理。

## 四、迁移与演进

- schema 变更递增 `user_version`，并附升级脚本；
- 只增列 / 加表，不删列、不改列类型；删除数据用标记列为宜（如 `revoked_at`）；
- 迁移必须在单事务内完成，失败回滚且保留原 `user_version`；
- `hash_cache` 与 `sync_state` 是可重建数据：结构不兼容时允许直接清空重建（代价是重扫重哈希），但 `devices`、`grants`、`shares`、`mappings`、`trash_index` 必须保留。

### v1 → v2（M3）

```sql
ALTER TABLE mappings ADD COLUMN origin INTEGER NOT NULL DEFAULT 0 CHECK (origin IN (0,1));
ALTER TABLE mappings ADD COLUMN accepted INTEGER NOT NULL DEFAULT 1 CHECK (accepted IN (0,1));
ALTER TABLE mappings ADD COLUMN missing_listings INTEGER NOT NULL DEFAULT 0;
PRAGMA user_version = 2;
```

旧行按“本端创建、已接受、无缺失”回填（默认值即此意）；迁移在单事务内完成，失败回滚并保留 `user_version = 1`。

### v3 → v4（共享目录名称与接收端模式）

```sql
ALTER TABLE shares ADD COLUMN name TEXT NOT NULL DEFAULT '' CHECK (length(name) <= 128);
ALTER TABLE mappings ADD COLUMN name TEXT NOT NULL DEFAULT '' CHECK (length(name) <= 128);
PRAGMA user_version = 4;
```

旧共享项名称为空时，界面与列表按下发的本机路径生成默认名称；接收端模式从此只由本机 `accept` 写入，不再随列表覆盖。

### v2 → v3（本地共享目录）

```sql
CREATE TABLE shares (
    share_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    root_path    BLOB    NOT NULL,
    default_mode INTEGER NOT NULL DEFAULT 0 CHECK (default_mode IN (0,1)),
    paused       INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0,1)),
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX shares_root ON shares(root_path);
ALTER TABLE mappings ADD COLUMN share_id INTEGER REFERENCES shares(share_id) ON DELETE CASCADE;

INSERT INTO shares (root_path, default_mode, created_at, updated_at)
SELECT local_root, MIN(default_mode), MIN(created_at), MAX(updated_at)
  FROM mappings WHERE origin = 0 AND length(local_root) > 0
 GROUP BY local_root;

UPDATE mappings
   SET share_id = (SELECT share_id FROM shares WHERE shares.root_path = mappings.local_root)
 WHERE origin = 0;

CREATE INDEX mappings_by_share ON mappings(share_id) WHERE share_id IS NOT NULL;
PRAGMA user_version = 3;
```

旧版本端创建的映射按 `local_root` 归并为共享项；同一目录原先对多台设备的映射会共享同一个 `share_id`。

## 五、归属与边界

| 内容 | 归属 |
| --- | --- |
| DDL、升级脚本、行映射 | `store` |
| 归一化键生成 | `proto::path`（`store` 只存储，不自行折叠） |
| 哈希计算 | `fs`（`store` 只存结果） |
| 会话状态、冲突终局 | `engine`（`store` 不判定业务状态） |
| 跨 FFI | 禁止传入 `Connection`、文件句柄；只传 DTO |

持久化类型只属于 `store`：`engine` 与边界层使用 DTO，由 `store` 显式映射，不把 SQL 行结构泄漏出去。
