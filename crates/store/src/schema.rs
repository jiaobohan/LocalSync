//! SQLite schema 与迁移。
//!
//! 规格：`doc/Database.md`。DDL 与文档逐字对应，改动必须同步文档。
//! 迁移规则：递增 `PRAGMA user_version`；v4→v5 重建目录 / 关系表，
//! 迁移期间临时关闭外键并保留旧表名引用，提交后执行 `foreign_key_check`。

use rusqlite::Connection;

use crate::{Result, StoreError};

/// 当前 schema 版本（`PRAGMA user_version`）。
pub const SCHEMA_VERSION: u32 = 10;

/// 建表 DDL。与 `doc/Database.md` 第二节逐表对应。
const DDL: &str = r#"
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

CREATE TABLE grants (
    grant_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_device_id  BLOB    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    directory_id    INTEGER REFERENCES directories(directory_id) ON DELETE SET NULL,
    revoked_at      INTEGER,
    created_at      INTEGER NOT NULL
) STRICT;

CREATE INDEX grants_by_peer_dir ON grants(peer_device_id, directory_id);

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

CREATE TABLE hash_cache (
    directory_id INTEGER NOT NULL REFERENCES directories(directory_id) ON DELETE CASCADE,
    path_key     BLOB    NOT NULL,
    size         INTEGER NOT NULL,
    mtime_ns     INTEGER NOT NULL,
    hash         BLOB    NOT NULL CHECK (length(hash) = 32),
    hashed_at    INTEGER NOT NULL,
    PRIMARY KEY (directory_id, path_key)
) STRICT, WITHOUT ROWID;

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

CREATE TABLE settings (
    key   TEXT NOT NULL PRIMARY KEY CHECK (length(key) BETWEEN 1 AND 64),
    value TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE ignore_rules (
    mapping_id BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    path_key   BLOB    NOT NULL CHECK (length(path_key) > 0),
    path       BLOB    NOT NULL CHECK (length(path) > 0),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (mapping_id, path_key)
) STRICT, WITHOUT ROWID;

CREATE TABLE name_filters (
    name_key   BLOB    NOT NULL PRIMARY KEY CHECK (length(name_key) > 0),
    name       TEXT    NOT NULL CHECK (length(CAST(name AS BLOB)) BETWEEN 1 AND 255),
    created_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE share_exclusions (
    directory_id INTEGER NOT NULL REFERENCES directories(directory_id) ON DELETE CASCADE,
    path_key     BLOB    NOT NULL CHECK (length(path_key) > 0),
    path         BLOB    NOT NULL CHECK (length(path) > 0),
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (directory_id, path_key)
) STRICT, WITHOUT ROWID;
"#;

/// v1 → v2：只增列，旧行按“本端创建、已接受、无缺失”回填。
const V1_TO_V2: &str = r#"
ALTER TABLE mappings ADD COLUMN origin INTEGER NOT NULL DEFAULT 0 CHECK (origin IN (0,1));
ALTER TABLE mappings ADD COLUMN accepted INTEGER NOT NULL DEFAULT 1 CHECK (accepted IN (0,1));
ALTER TABLE mappings ADD COLUMN missing_listings INTEGER NOT NULL DEFAULT 0;
"#;

/// v2 → v3：新增本地共享目录表；旧的创建端映射按本机目录归并为共享项。
const V2_TO_V3: &str = r#"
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
  FROM mappings
 WHERE origin = 0 AND length(local_root) > 0
 GROUP BY local_root;

UPDATE mappings
   SET share_id = (SELECT share_id FROM shares WHERE shares.root_path = mappings.local_root)
 WHERE origin = 0;

CREATE INDEX mappings_by_share ON mappings(share_id) WHERE share_id IS NOT NULL;
"#;

/// v3 → v4：共享目录与映射增加展示名；模式改为接收端本地设置。
const V3_TO_V4: &str = r#"
ALTER TABLE shares ADD COLUMN name TEXT NOT NULL DEFAULT '' CHECK (length(name) <= 128);
ALTER TABLE mappings ADD COLUMN name TEXT NOT NULL DEFAULT '' CHECK (length(name) <= 128);
"#;

/// v4 → v5：目录与关系模型。
///
/// - `directories` 统一本地目录与远端共享目录；本地目录带扫描代数 / 摘要，
///   远端目录用 `(peer_device_id, mapping_id)` 标识并保存对端代数 / 摘要；
/// - `mappings` 变成关系：`source_directory_id → target_directory_id`；
///   本端创建的关系源是本机目录，镜像关系的目标才是本机目录；
/// - `grants` 按关系一条（去掉 `(peer, root)` 唯一），`hash_cache` 按目录，
///   `trash_index` 按目录；
/// - 旧的 `shares` 表与 `mappings.local_root` 等列随迁移删除。
const V4_TO_V5: &str = r#"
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

-- 本地目录：先来自显式共享项，再补齐未归并的创建端映射与已接受镜像。
INSERT INTO directories (local_path, name, published, paused, created_at, updated_at)
SELECT root_path, name, 1, paused, created_at, updated_at FROM shares;

INSERT INTO directories (local_path, name, published, created_at, updated_at)
SELECT m.local_root, m.name, 1, m.created_at, m.updated_at
  FROM mappings m
 WHERE m.origin = 0 AND length(m.local_root) > 0
   AND NOT EXISTS (SELECT 1 FROM directories d WHERE d.local_path = m.local_root);

INSERT INTO directories (local_path, created_at, updated_at)
SELECT m.local_root, m.created_at, m.updated_at
  FROM mappings m
 WHERE m.origin = 1 AND m.accepted = 1 AND length(m.local_root) > 0
   AND NOT EXISTS (SELECT 1 FROM directories d WHERE d.local_path = m.local_root);

-- 远端目录：每条关系一个节点，用 (peer, mapping_id) 标识。
INSERT INTO directories (peer_device_id, mapping_id, name, generation, manifest_digest, created_at, updated_at)
SELECT peer_device_id, mapping_id, name, peer_generation, peer_digest, created_at, updated_at
  FROM mappings;

CREATE TABLE mappings_v5 (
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

INSERT INTO mappings_v5 (
    mapping_id, peer_device_id, source_directory_id, target_directory_id, grant_id,
    default_mode, created_at, updated_at, origin, accepted, missing_listings
)
SELECT m.mapping_id, m.peer_device_id,
       CASE WHEN m.origin = 0
            THEN (SELECT d.directory_id FROM directories d WHERE d.local_path = m.local_root)
            ELSE (SELECT d.directory_id FROM directories d
                   WHERE d.peer_device_id = m.peer_device_id AND d.mapping_id = m.mapping_id)
       END,
       CASE WHEN m.origin = 0
            THEN (SELECT d.directory_id FROM directories d
                   WHERE d.peer_device_id = m.peer_device_id AND d.mapping_id = m.mapping_id)
            WHEN m.accepted = 1
            THEN (SELECT d.directory_id FROM directories d WHERE d.local_path = m.local_root)
            ELSE NULL
       END,
       m.grant_id, m.default_mode, m.created_at, m.updated_at,
       m.origin, m.accepted, m.missing_listings
  FROM mappings m;

-- 授权按关系一条：保留 grant_id，补 directory_id。
CREATE TABLE grants_v5 (
    grant_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_device_id  BLOB    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    directory_id    INTEGER REFERENCES directories(directory_id) ON DELETE SET NULL,
    revoked_at      INTEGER,
    created_at      INTEGER NOT NULL
) STRICT;

INSERT INTO grants_v5 (grant_id, peer_device_id, directory_id, revoked_at, created_at)
SELECT g.grant_id, g.peer_device_id, d.directory_id, g.revoked_at, g.created_at
  FROM grants g
  JOIN directories d ON d.local_path = g.root_path;

-- 哈希缓存按目录：同一目录在多条关系下只保留一份。
CREATE TABLE hash_cache_v5 (
    directory_id INTEGER NOT NULL REFERENCES directories(directory_id) ON DELETE CASCADE,
    path_key     BLOB    NOT NULL,
    size         INTEGER NOT NULL,
    mtime_ns     INTEGER NOT NULL,
    hash         BLOB    NOT NULL CHECK (length(hash) = 32),
    hashed_at    INTEGER NOT NULL,
    PRIMARY KEY (directory_id, path_key)
) STRICT, WITHOUT ROWID;

INSERT INTO hash_cache_v5 (directory_id, path_key, size, mtime_ns, hash, hashed_at)
SELECT d.directory_id, h.path_key, h.size, h.mtime_ns, h.hash, MAX(h.hashed_at)
  FROM hash_cache h
  JOIN mappings m ON m.mapping_id = h.mapping_id
  JOIN directories d ON d.local_path = m.local_root
 GROUP BY d.directory_id, h.path_key;

-- 回收站按目录。
CREATE TABLE trash_index_v5 (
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

INSERT INTO trash_index_v5 (
    directory_id, session_id, original_path, path_key, kind, size, hash,
    trash_path, deleted_at, expires_at, restored_at
)
SELECT d.directory_id, t.session_id, t.original_path, t.path_key, t.kind, t.size, t.hash,
       t.trash_path, t.deleted_at, t.expires_at, t.restored_at
  FROM trash_index t
  JOIN mappings m ON m.mapping_id = t.mapping_id
  JOIN directories d ON d.local_path = m.local_root
 GROUP BY d.directory_id, t.trash_path;

DROP TABLE mappings;
ALTER TABLE mappings_v5 RENAME TO mappings;

DROP TABLE grants;
ALTER TABLE grants_v5 RENAME TO grants;

DROP TABLE hash_cache;
ALTER TABLE hash_cache_v5 RENAME TO hash_cache;

DROP TABLE trash_index;
ALTER TABLE trash_index_v5 RENAME TO trash_index;

DROP TABLE shares;

CREATE INDEX mappings_by_peer ON mappings(peer_device_id);
CREATE INDEX mappings_by_source ON mappings(source_directory_id);
CREATE INDEX mappings_by_target ON mappings(target_directory_id);
CREATE UNIQUE INDEX mappings_one_mirror ON mappings(target_directory_id)
    WHERE origin = 1 AND target_directory_id IS NOT NULL;
CREATE UNIQUE INDEX mappings_one_outgoing ON mappings(peer_device_id, source_directory_id)
    WHERE origin = 0;
CREATE INDEX grants_by_peer_dir ON grants(peer_device_id, directory_id);
CREATE INDEX trash_pending ON trash_index(directory_id, expires_at) WHERE restored_at IS NULL;
"#;

/// 连接级 PRAGMA。`journal_mode` 在内存库上会退化为 `memory`，不影响测试。
pub(crate) fn apply_pragmas(conn: &Connection) -> Result<()> {
    // journal_mode 会返回一行结果，必须用查询形式执行。
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5_000)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(())
}

/// 读取并（必要时）升级 schema，返回当前版本。
pub(crate) fn migrate(conn: &Connection) -> Result<u32> {
    let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

    match version {
        0 => {
            let transaction = conn.unchecked_transaction()?;
            transaction.execute_batch(DDL)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(SCHEMA_VERSION)
        }
        1..=4 => {
            if version < 2 {
                let tx = conn.unchecked_transaction()?;
                tx.execute_batch(V1_TO_V2)?;
                tx.pragma_update(None, "user_version", 2_u32)?;
                tx.commit()?;
            }
            if version < 3 {
                let tx = conn.unchecked_transaction()?;
                tx.execute_batch(V2_TO_V3)?;
                tx.pragma_update(None, "user_version", 3_u32)?;
                tx.commit()?;
            }
            if version < 4 {
                let tx = conn.unchecked_transaction()?;
                tx.execute_batch(V3_TO_V4)?;
                tx.pragma_update(None, "user_version", 4_u32)?;
                tx.commit()?;
            }
            migrate_v4_to_v5(conn)?;
            migrate_v5_to_v6(conn)?;
            migrate_v6_to_v7(conn)?;
            migrate_v7_to_v8(conn)?;
            migrate_v8_to_v9(conn)?;
            migrate_v9_to_v10(conn)?;
            Ok(SCHEMA_VERSION)
        }
        5 => {
            migrate_v5_to_v6(conn)?;
            migrate_v6_to_v7(conn)?;
            migrate_v7_to_v8(conn)?;
            migrate_v8_to_v9(conn)?;
            migrate_v9_to_v10(conn)?;
            Ok(SCHEMA_VERSION)
        }
        6 => {
            migrate_v6_to_v7(conn)?;
            migrate_v7_to_v8(conn)?;
            migrate_v8_to_v9(conn)?;
            migrate_v9_to_v10(conn)?;
            Ok(SCHEMA_VERSION)
        }
        7 => {
            migrate_v7_to_v8(conn)?;
            migrate_v8_to_v9(conn)?;
            migrate_v9_to_v10(conn)?;
            Ok(SCHEMA_VERSION)
        }
        8 => {
            migrate_v8_to_v9(conn)?;
            migrate_v9_to_v10(conn)?;
            Ok(SCHEMA_VERSION)
        }
        9 => {
            migrate_v9_to_v10(conn)?;
            Ok(SCHEMA_VERSION)
        }
        version if version > SCHEMA_VERSION => Err(StoreError::SchemaTooNew {
            found: version,
            supported: SCHEMA_VERSION,
        }),
        version => Ok(version),
    }
}

/// v4 → v5 需要临时关闭外键并保留旧表名引用，之后再检查完整性。
fn migrate_v4_to_v5(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    conn.pragma_update(None, "legacy_alter_table", "ON")?;

    let result = (|| -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(V4_TO_V5)?;
        tx.pragma_update(None, "user_version", 5_u32)?;
        tx.commit()?;
        Ok(())
    })();

    conn.pragma_update(None, "legacy_alter_table", "OFF")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    result?;

    let mut statement = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = statement.query([])?;
    if rows.next()?.is_some() {
        return Err(StoreError::MigrationFailed {
            detail: "外键检查失败：迁移后存在悬空引用".to_owned(),
        });
    }
    Ok(())
}

/// v5 → v6：`sync_log` 记录本次会话是否经过内容校验（按名称口径为 0）。
const V5_TO_V6: &str = r#"
ALTER TABLE sync_log
    ADD COLUMN content_verified INTEGER NOT NULL DEFAULT 1 CHECK (content_verified IN (0,1));
"#;

fn migrate_v5_to_v6(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(V5_TO_V6)?;
    tx.pragma_update(None, "user_version", 6_u32)?;
    tx.commit()?;
    Ok(())
}

/// v6 → v7：新增本机设置表（key/value），只增表，不动已有行。
const V6_TO_V7: &str = r#"
CREATE TABLE settings (
    key   TEXT NOT NULL PRIMARY KEY CHECK (length(key) BETWEEN 1 AND 64),
    value TEXT NOT NULL
) STRICT, WITHOUT ROWID;
"#;

fn migrate_v6_to_v7(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(V6_TO_V7)?;
    tx.pragma_update(None, "user_version", 7_u32)?;
    tx.commit()?;
    Ok(())
}

/// v7 → v8：新增关系级忽略规则表；只增表，不动已有行。
const V7_TO_V8: &str = r#"
CREATE TABLE ignore_rules (
    mapping_id BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    path_key   BLOB    NOT NULL CHECK (length(path_key) > 0),
    path       BLOB    NOT NULL CHECK (length(path) > 0),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (mapping_id, path_key)
) STRICT, WITHOUT ROWID;
"#;

fn migrate_v7_to_v8(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(V7_TO_V8)?;
    tx.pragma_update(None, "user_version", 8_u32)?;
    tx.commit()?;
    Ok(())
}

/// v8 → v9：新增全局名称过滤表；只增表，不动已有行。
const V8_TO_V9: &str = r#"
CREATE TABLE name_filters (
    name_key   BLOB    NOT NULL PRIMARY KEY CHECK (length(name_key) > 0),
    name       TEXT    NOT NULL CHECK (length(CAST(name AS BLOB)) BETWEEN 1 AND 255),
    created_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
"#;

fn migrate_v8_to_v9(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(V8_TO_V9)?;
    tx.pragma_update(None, "user_version", 9_u32)?;
    tx.commit()?;
    Ok(())
}

/// v9 → v10：新增本机目录共享排除表；只增表，不动已有行。
const V9_TO_V10: &str = r#"
CREATE TABLE share_exclusions (
    directory_id INTEGER NOT NULL REFERENCES directories(directory_id) ON DELETE CASCADE,
    path_key     BLOB    NOT NULL CHECK (length(path_key) > 0),
    path         BLOB    NOT NULL CHECK (length(path) > 0),
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (directory_id, path_key)
) STRICT, WITHOUT ROWID;
"#;

fn migrate_v9_to_v10(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(V9_TO_V10)?;
    tx.pragma_update(None, "user_version", 10_u32)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn connection() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        apply_pragmas(&conn).unwrap();
        conn
    }

    #[test]
    fn fresh_database_gets_current_version() {
        let conn = connection();
        assert_eq!(migrate(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(migrate(&conn).unwrap(), SCHEMA_VERSION, "重复迁移必须幂等");
    }

    #[test]
    fn all_tables_exist() {
        let conn = connection();
        migrate(&conn).unwrap();

        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap();
        let tables: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        assert_eq!(
            tables,
            vec![
                "devices",
                "directories",
                "grants",
                "hash_cache",
                "ignore_rules",
                "mappings",
                "name_filters",
                "settings",
                "share_exclusions",
                "sync_log",
                "sync_state",
                "trash_index",
            ],
            "表必须与 doc/Database.md 一致"
        );
    }

    #[test]
    fn v1_database_migrates_to_current_version() {
        let conn = connection();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE mappings (
                mapping_id       BLOB    NOT NULL PRIMARY KEY CHECK (length(mapping_id) = 16),
                peer_device_id   BLOB    NOT NULL,
                local_root       BLOB    NOT NULL,
                grant_id         INTEGER,
                default_mode     INTEGER NOT NULL DEFAULT 0 CHECK (default_mode IN (0,1)),
                generation       INTEGER NOT NULL DEFAULT 0,
                manifest_digest  BLOB,
                peer_generation  INTEGER NOT NULL DEFAULT 0,
                peer_digest      BLOB,
                created_at       INTEGER NOT NULL,
                updated_at       INTEGER NOT NULL
            ) STRICT;
            CREATE TABLE devices (
                device_id BLOB NOT NULL PRIMARY KEY,
                public_key BLOB NOT NULL,
                created_at INTEGER NOT NULL
            ) STRICT;
            CREATE TABLE grants (
                grant_id       INTEGER PRIMARY KEY AUTOINCREMENT,
                peer_device_id BLOB NOT NULL,
                root_path      BLOB NOT NULL,
                revoked_at     INTEGER,
                created_at     INTEGER NOT NULL
            ) STRICT;
            CREATE TABLE hash_cache (
                mapping_id BLOB NOT NULL,
                path_key   BLOB NOT NULL,
                size       INTEGER NOT NULL,
                mtime_ns   INTEGER NOT NULL,
                hash       BLOB NOT NULL,
                hashed_at  INTEGER NOT NULL,
                PRIMARY KEY (mapping_id, path_key)
            ) STRICT;
            CREATE TABLE trash_index (
                trash_id      INTEGER PRIMARY KEY AUTOINCREMENT,
                mapping_id    BLOB NOT NULL,
                session_id    BLOB,
                original_path BLOB NOT NULL,
                path_key      BLOB NOT NULL,
                kind          INTEGER NOT NULL,
                size          INTEGER NOT NULL DEFAULT 0,
                hash          BLOB,
                trash_path    BLOB NOT NULL,
                deleted_at    INTEGER NOT NULL,
                expires_at    INTEGER NOT NULL,
                restored_at   INTEGER
            ) STRICT;
            -- v1 的 sync_log 没有 content_verified：迁移必须补列且旧行默认已校验。
            CREATE TABLE sync_log (
                log_id           INTEGER PRIMARY KEY AUTOINCREMENT,
                mapping_id       BLOB    NOT NULL,
                session_id       BLOB    NOT NULL,
                peer_device_id   BLOB    NOT NULL,
                mode             INTEGER NOT NULL,
                started_at       INTEGER NOT NULL,
                finished_at      INTEGER,
                status           INTEGER NOT NULL DEFAULT 0,
                pulled_files     INTEGER NOT NULL DEFAULT 0,
                pulled_bytes     INTEGER NOT NULL DEFAULT 0,
                deleted_items    INTEGER NOT NULL DEFAULT 0,
                conflicted_items INTEGER NOT NULL DEFAULT 0,
                pending_items    INTEGER NOT NULL DEFAULT 0,
                verify_diff      INTEGER,
                abort_reason     TEXT
            ) STRICT;
            PRAGMA user_version = 1;
            "#,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO devices (device_id, public_key, created_at) VALUES (?1, ?2, 0)",
            rusqlite::params![vec![2_u8; 32], vec![1_u8; 44]],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO mappings
                (mapping_id, peer_device_id, local_root, default_mode, created_at, updated_at)
             VALUES (?1, ?2, ?3, 1, 1, 1)",
            rusqlite::params![vec![1_u8; 16], vec![2_u8; 32], b"root".to_vec()],
        )
        .unwrap();

        assert_eq!(migrate(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(migrate(&conn).unwrap(), SCHEMA_VERSION, "迁移必须幂等");

        let (origin, accepted, missing): (i64, i64, i64) = conn
            .query_row(
                "SELECT origin, accepted, missing_listings FROM mappings WHERE mapping_id = ?1",
                [vec![1_u8; 16]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((origin, accepted, missing), (0, 1, 0));

        let (root, published, dirs): (Vec<u8>, i64, i64) = conn
            .query_row(
                "SELECT d.local_path, d.published, (SELECT COUNT(*) FROM directories)
                   FROM directories d
                   JOIN mappings m ON m.source_directory_id = d.directory_id
                  WHERE m.mapping_id = ?1",
                [vec![1_u8; 16]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(root, b"root".to_vec());
        assert_eq!(published, 1);
        assert_eq!(dirs, 2, "本地目录 + 远端目录各一行");

        // v5 → v6：旧会话行补 content_verified，默认视为已校验内容。
        conn.execute(
            "INSERT INTO sync_log
                 (mapping_id, session_id, peer_device_id, mode, started_at, status)
             VALUES (?1, ?2, ?3, 0, 1, 1)",
            rusqlite::params![vec![1_u8; 16], vec![3_u8; 16], vec![2_u8; 32]],
        )
        .unwrap();
        let verified: i64 = conn
            .query_row("SELECT content_verified FROM sync_log", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(verified, 1);
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn v6_database_gains_the_settings_table() {
        let conn = connection();
        migrate(&conn).unwrap();
        // 模拟 v6 库：没有 settings 表，user_version = 6。
        conn.execute_batch(
            "DROP TABLE ignore_rules; DROP TABLE name_filters; DROP TABLE settings; DROP TABLE share_exclusions; PRAGMA user_version = 6;",
        )
        .unwrap();

        assert_eq!(migrate(&conn).unwrap(), SCHEMA_VERSION);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM settings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0, "v7 只建表，不写入默认值");

        // key 长度受 CHECK 约束。
        assert!(
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, 'x')",
                ["k".repeat(65)],
            )
            .is_err()
        );
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('device_name', 'a')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn v7_database_gains_the_ignore_rules_table() {
        let conn = connection();
        migrate(&conn).unwrap();
        // 模拟 v7 库：没有忽略规则表，user_version = 7。
        conn.execute_batch(
            "DROP TABLE ignore_rules; DROP TABLE name_filters; DROP TABLE share_exclusions; PRAGMA user_version = 7;",
        )
        .unwrap();

        assert_eq!(migrate(&conn).unwrap(), SCHEMA_VERSION);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM ignore_rules", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0, "v8 只建表，不写入默认规则");
    }

    #[test]
    fn v8_database_gains_the_name_filters_table() {
        let conn = connection();
        migrate(&conn).unwrap();
        // 模拟 v8 库：没有名称过滤表，user_version = 8。
        conn.execute_batch(
            "DROP TABLE name_filters; DROP TABLE share_exclusions; PRAGMA user_version = 8;",
        )
        .unwrap();

        assert_eq!(migrate(&conn).unwrap(), SCHEMA_VERSION);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM name_filters", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0, "v9 只建表，不写入默认过滤");
        assert!(
            conn.execute(
                "INSERT INTO name_filters (name_key, name, created_at) VALUES (?1, ?2, 0)",
                rusqlite::params![b"a", "a".repeat(256)],
            )
            .is_err(),
            "名称长度受 255 字节 CHECK 约束"
        );
    }

    #[test]
    fn v9_database_gains_the_share_exclusions_table() {
        let conn = connection();
        migrate(&conn).unwrap();
        // 模拟 v9 库：没有共享排除表，user_version = 9。
        conn.execute_batch("DROP TABLE share_exclusions; PRAGMA user_version = 9;")
            .unwrap();

        assert_eq!(migrate(&conn).unwrap(), SCHEMA_VERSION);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM share_exclusions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "v10 只建表，不写入默认排除项");
    }

    #[test]
    fn newer_schema_is_rejected() {
        let conn = connection();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 7)
            .unwrap();

        match migrate(&conn) {
            Err(StoreError::SchemaTooNew { found, supported }) => {
                assert_eq!(found, SCHEMA_VERSION + 7);
                assert_eq!(supported, SCHEMA_VERSION);
            }
            other => panic!("期望 SchemaTooNew，实际 {other:?}"),
        }
    }

    #[test]
    fn pragmas_are_applied() {
        let conn = connection();
        let foreign_keys: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(foreign_keys, 1);

        let busy_timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5_000);
    }

    #[test]
    fn constraints_reject_bad_rows() {
        let conn = connection();
        migrate(&conn).unwrap();

        // 设备 ID 必须 32 字节
        assert!(
            conn.execute(
                "INSERT INTO devices (device_id, public_key, created_at) VALUES (?1, ?2, 0)",
                rusqlite::params![vec![0_u8; 31], vec![1_u8; 44]],
            )
            .is_err()
        );

        // 非法 trust_state
        assert!(
            conn.execute(
                "INSERT INTO devices (device_id, public_key, trust_state, created_at)
                 VALUES (?1, ?2, 9, 0)",
                rusqlite::params![vec![0_u8; 32], vec![1_u8; 44]],
            )
            .is_err()
        );
    }
}
