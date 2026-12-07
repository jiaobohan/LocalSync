//! SQLite schema 与迁移。
//!
//! 规格：`doc/Database.md`。DDL 与文档逐字对应，改动必须同步文档。
//! 迁移规则：只增列 / 加表，递增 `PRAGMA user_version`，不删列、不改类型。

use rusqlite::Connection;

use crate::{Result, StoreError};

/// 当前 schema 版本（`PRAGMA user_version`）。
pub const SCHEMA_VERSION: u32 = 4;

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

CREATE TABLE grants (
    grant_id        INTEGER PRIMARY KEY AUTOINCREMENT,
    peer_device_id  BLOB    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    root_path       BLOB    NOT NULL,
    revoked_at      INTEGER,
    created_at      INTEGER NOT NULL,
    UNIQUE (peer_device_id, root_path)
) STRICT;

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

CREATE TABLE mappings (
    mapping_id       BLOB    NOT NULL PRIMARY KEY CHECK (length(mapping_id) = 16),
    peer_device_id   BLOB    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    local_root       BLOB    NOT NULL,
    grant_id         INTEGER REFERENCES grants(grant_id) ON DELETE SET NULL,
    share_id         INTEGER REFERENCES shares(share_id) ON DELETE CASCADE,
    name             TEXT    NOT NULL DEFAULT '' CHECK (length(name) <= 128),
    default_mode     INTEGER NOT NULL DEFAULT 0 CHECK (default_mode IN (0,1)),
    generation       INTEGER NOT NULL DEFAULT 0,
    manifest_digest  BLOB    CHECK (manifest_digest IS NULL OR length(manifest_digest) = 32),
    peer_generation  INTEGER NOT NULL DEFAULT 0,
    peer_digest      BLOB    CHECK (peer_digest IS NULL OR length(peer_digest) = 32),
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    origin           INTEGER NOT NULL DEFAULT 0 CHECK (origin IN (0,1)),
    accepted         INTEGER NOT NULL DEFAULT 1 CHECK (accepted IN (0,1)),
    missing_listings INTEGER NOT NULL DEFAULT 0
) STRICT;

CREATE INDEX mappings_by_peer ON mappings(peer_device_id);
CREATE INDEX mappings_by_share ON mappings(share_id) WHERE share_id IS NOT NULL;

CREATE TABLE hash_cache (
    mapping_id  BLOB    NOT NULL REFERENCES mappings(mapping_id) ON DELETE CASCADE,
    path_key    BLOB    NOT NULL,
    size        INTEGER NOT NULL,
    mtime_ns    INTEGER NOT NULL,
    hash        BLOB    NOT NULL CHECK (length(hash) = 32),
    hashed_at   INTEGER NOT NULL,
    PRIMARY KEY (mapping_id, path_key)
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
        1 => {
            let transaction = conn.unchecked_transaction()?;
            transaction.execute_batch(V1_TO_V2)?;
            transaction.execute_batch(V2_TO_V3)?;
            transaction.execute_batch(V3_TO_V4)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(SCHEMA_VERSION)
        }
        2 => {
            let transaction = conn.unchecked_transaction()?;
            transaction.execute_batch(V2_TO_V3)?;
            transaction.execute_batch(V3_TO_V4)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(SCHEMA_VERSION)
        }
        3 => {
            let transaction = conn.unchecked_transaction()?;
            transaction.execute_batch(V3_TO_V4)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
            Ok(SCHEMA_VERSION)
        }
        version if version > SCHEMA_VERSION => Err(StoreError::SchemaTooNew {
            found: version,
            supported: SCHEMA_VERSION,
        }),
        version => Ok(version),
    }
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
                "grants",
                "hash_cache",
                "mappings",
                "shares",
                "sync_log",
                "sync_state",
                "trash_index",
            ],
            "八张表必须与 doc/Database.md 一致"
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
            PRAGMA user_version = 1;
            "#,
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

        let (origin, accepted, missing, share_id): (i64, i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT origin, accepted, missing_listings, share_id FROM mappings WHERE mapping_id = ?1",
                [vec![1_u8; 16]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!((origin, accepted, missing), (0, 1, 0));
        let share_id = share_id.expect("旧的本端映射必须归并到本地共享项");
        let (root, shares): (Vec<u8>, i64) = conn
            .query_row(
                "SELECT s.root_path, (SELECT COUNT(*) FROM shares) FROM shares s WHERE s.share_id = ?1",
                [share_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(root, b"root".to_vec());
        assert_eq!(shares, 1);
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
