//! 接收侧清单暂存：会话级、磁盘后备、会话结束自动删除。
//!
//! 规格：`doc/Roadmap.md` M3「接收侧写临时表」、`doc/Protocol.md` 第四节。
//!
//! 设计要点：
//! - 使用 SQLite 的**临时数据库**（`open("")`），关闭连接即删除，不进入主库；
//! - 不把整份清单放进 `Vec`，10 万条交换时内存不随条目数线性增长；
//! - 以 `(seq, ord)` 为主键，**不按 `path_key` 去重**：`A.txt` / `a.txt`
//!   这类折叠碰撞必须保留两条原始条目，由 M4 的 `diff` 标记 `PathCollision`；
//! - 只负责存储，序号 / 计数 / 摘要一致性由 `engine` 判定。

use localsync_proto::{Digest, EntryKind, FileId, ManifestEntry, PathBytes, PathEncoding};
use rusqlite::{Connection, params};

/// 清单暂存错误。
#[derive(Debug, thiserror::Error)]
pub enum StageError {
    #[error("清单暂存 SQLite 错误：{0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("清单暂存行损坏：{detail}")]
    CorruptRow { detail: String },
}

/// 一份清单的磁盘暂存。
#[derive(Debug)]
pub struct ManifestStage {
    connection: Connection,
}

impl ManifestStage {
    /// 创建临时数据库与暂存表。
    pub fn new() -> std::result::Result<Self, StageError> {
        let connection = Connection::open("")?;
        connection.pragma_update(None, "synchronous", "OFF")?;
        connection.pragma_update(None, "temp_store", "FILE")?;
        connection.execute_batch(
            "CREATE TABLE staged_manifest (
                 seq        INTEGER NOT NULL,
                 ord        INTEGER NOT NULL,
                 encoding   INTEGER NOT NULL,
                 path       BLOB    NOT NULL,
                 kind       INTEGER NOT NULL,
                 size       INTEGER NOT NULL,
                 mtime_ns   INTEGER NOT NULL,
                 hash       BLOB,
                 file_id    BLOB,
                 PRIMARY KEY (seq, ord)
             ) STRICT;",
        )?;
        Ok(Self { connection })
    }

    /// 清空已暂存条目。
    pub fn clear(&mut self) -> std::result::Result<(), StageError> {
        self.connection.execute("DELETE FROM staged_manifest", [])?;
        Ok(())
    }

    /// 追加一块。整块一个事务；失败回滚本块。
    pub fn insert_chunk(
        &mut self,
        seq: u32,
        entries: &[ManifestEntry],
    ) -> std::result::Result<(), StageError> {
        let tx = self.connection.transaction()?;
        {
            let mut statement = tx.prepare(
                "INSERT INTO staged_manifest
                     (seq, ord, encoding, path, kind, size, mtime_ns, hash, file_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for (ord, entry) in entries.iter().enumerate() {
                let file_id: Option<Vec<u8>> = entry
                    .file_id
                    .map(|FileId(value)| value.to_be_bytes().to_vec());
                statement.execute(params![
                    seq,
                    u32::try_from(ord).map_err(|_| StageError::CorruptRow {
                        detail: "单块条目数超过 u32".to_owned(),
                    })?,
                    entry.path.encoding() as i64,
                    entry.path.as_bytes(),
                    entry.kind as i64,
                    u64_to_i64(entry.size)?,
                    entry.mtime_ns,
                    entry.hash.map(|digest| digest.as_bytes().to_vec()),
                    file_id,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 按规范顺序（路径原始字节升序）遍历暂存条目。
    ///
    /// 接收侧重算清单摘要用：顺序必须与发送端一致，且跨平台可复现，
    /// 因此用路径原始字节排序而不是平台归一化键（见 `doc/Protocol.md`「清单摘要」）。
    /// 逐行回调，不把整份清单读进内存。
    pub fn for_each_ordered<F>(&self, mut visit: F) -> std::result::Result<u64, StageError>
    where
        F: FnMut(ManifestEntry) -> std::result::Result<(), StageError>,
    {
        let mut statement = self.connection.prepare(
            "SELECT encoding, path, kind, size, mtime_ns, hash, file_id
               FROM staged_manifest
              ORDER BY path ASC, seq ASC, ord ASC",
        )?;
        let mut rows = statement.query([])?;
        let mut count = 0_u64;
        while let Some(row) = rows.next()? {
            visit(map_staged_row(row)?)?;
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    /// 已暂存条目数。
    pub fn entry_count(&self) -> std::result::Result<u64, StageError> {
        let count: i64 =
            self.connection
                .query_row("SELECT COUNT(*) FROM staged_manifest", [], |row| row.get(0))?;
        u64::try_from(count).map_err(|_| StageError::CorruptRow {
            detail: "条目数为负".to_owned(),
        })
    }

    /// 已暂存文件总字节数（目录不计）。
    pub fn total_file_bytes(&self) -> std::result::Result<u64, StageError> {
        let total: i64 = self.connection.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM staged_manifest WHERE kind = ?1",
            [EntryKind::File as i64],
            |row| row.get(0),
        )?;
        u64::try_from(total).map_err(|_| StageError::CorruptRow {
            detail: "总字节数为负".to_owned(),
        })
    }
}

fn map_staged_row(row: &rusqlite::Row<'_>) -> std::result::Result<ManifestEntry, StageError> {
    let encoding_raw: i64 = row.get(0)?;
    let encoding = match encoding_raw {
        0 => PathEncoding::Utf8,
        1 => PathEncoding::Raw,
        other => return Err(stage_row_error("encoding", format!("未知取值 {other}"))),
    };
    let path_bytes: Vec<u8> = row.get(1)?;
    let kind_raw: i64 = row.get(2)?;
    let kind = match kind_raw {
        0 => EntryKind::File,
        1 => EntryKind::Dir,
        other => return Err(stage_row_error("kind", format!("未知取值 {other}"))),
    };
    let size_raw: i64 = row.get(3)?;
    let size = u64::try_from(size_raw).map_err(|_| stage_row_error("size", "不能为负数"))?;
    let mtime_ns: i64 = row.get(4)?;
    let hash: Option<Vec<u8>> = row.get(5)?;
    let hash = match hash {
        None => None,
        Some(bytes) => Some(
            Digest::try_from(bytes.as_slice())
                .map_err(|error| stage_row_error("hash", error.to_string()))?,
        ),
    };
    let file_id: Option<Vec<u8>> = row.get(6)?;
    let file_id = match file_id {
        None => None,
        Some(bytes) => {
            let array: [u8; 16] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| stage_row_error("file_id", "长度必须为 16"))?;
            Some(FileId(u128::from_be_bytes(array)))
        }
    };

    let path = PathBytes::new(encoding, path_bytes)
        .map_err(|error| stage_row_error("path", error.to_string()))?;
    Ok(ManifestEntry {
        path,
        kind,
        size,
        mtime_ns,
        hash,
        file_id,
    })
}

fn stage_row_error(column: &'static str, detail: impl Into<String>) -> StageError {
    StageError::CorruptRow {
        detail: format!("列 {column}：{}", detail.into()),
    }
}

fn u64_to_i64(value: u64) -> std::result::Result<i64, StageError> {
    i64::try_from(value).map_err(|_| StageError::CorruptRow {
        detail: "条目大小超出 SQLite INTEGER 范围".to_owned(),
    })
}
