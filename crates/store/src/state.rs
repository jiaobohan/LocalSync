//! `sync_state` 表：同步基线。
//!
//! 规格：`doc/Database.md` 第 5 表、`doc/StateMachine.md` 第一节。
//!
//! 基线是判定"单方修改 / 双方修改"的**唯一**依据：缺失行即无基线，等价于
//! 双方均有且不同时按冲突处理。本模块只存取，不做归属判定。
//!
//! 写入时机（M5/M6）：拉取落盘 + 基线 upsert + 哈希缓存刷新 + 日志计数在同一事务；
//! 本模块提供单条 upsert 与批量写入，事务边界由调用方组合。

use localsync_proto::{Digest, MappingId};
use rusqlite::{OptionalExtension, Row, params};

use crate::{Result, Store, StoreError, cache::upsert_hash_cache};

/// 基线状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaselineStatus {
    /// 一致。
    Synced = 0,
    /// 待定（冲突选择"保留本地"后的终态）。
    Pending = 1,
}

/// 一条基线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaselineRecord {
    /// 上一次两侧一致时的本机大小。
    pub size: u64,
    /// 上一次两侧一致时的本机 `mtime_ns`。
    pub mtime_ns: i64,
    /// 上一次两侧一致时的内容哈希。
    pub hash: Digest,
    /// 达成一致的时间（Unix 毫秒）。
    pub synced_at: i64,
    /// 状态。
    pub status: BaselineStatus,
    /// 进入待定的时间。
    pub pending_since: Option<i64>,
}

impl Store {
    /// 读取整条映射的基线（`diff` 需要全量）。
    pub fn baselines(&self, mapping_id: MappingId) -> Result<Vec<(Vec<u8>, BaselineRecord)>> {
        let mut statement = self.connection.prepare(
            "SELECT path_key, size, mtime_ns, hash, synced_at, status, pending_since
               FROM sync_state
              WHERE mapping_id = ?1",
        )?;
        let rows = statement.query_map([mapping_id.as_bytes().to_vec()], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, map_record(row, 1)?))
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// 读取单条基线。
    pub fn baseline(
        &self,
        mapping_id: MappingId,
        path_key: &[u8],
    ) -> Result<Option<BaselineRecord>> {
        let record = self
            .connection
            .query_row(
                "SELECT size, mtime_ns, hash, synced_at, status, pending_since
                   FROM sync_state
                  WHERE mapping_id = ?1 AND path_key = ?2",
                params![mapping_id.as_bytes().to_vec(), path_key],
                |row| map_record(row, 0),
            )
            .optional()?;
        Ok(record)
    }

    /// 写入 / 更新一条基线为一致状态。
    pub fn put_baseline(
        &mut self,
        mapping_id: MappingId,
        path_key: &[u8],
        record: &BaselineRecord,
    ) -> Result<()> {
        upsert_baseline(&self.connection, mapping_id, path_key, record)
    }

    /// 拉取落盘事务：基线 upsert、哈希缓存更新与 `sync_log` 计数同事务。
    ///
    /// 调用前文件必须已经原子替换成功；本方法只持久化结果。哈希缓存必须与
    /// 刚写入的内容一致，否则下一轮扫描可能复用旧哈希，把已经一致的文件
    /// 误判成“对方已更新”并重复替换。`log_id` 非空时该行必须仍在进行中，
    /// 否则整笔回滚（防止计数写到已结束的会话）。
    pub fn commit_pull(
        &mut self,
        directory_id: i64,
        mapping_id: MappingId,
        path_key: &[u8],
        record: &BaselineRecord,
        log_id: Option<crate::SyncLogId>,
        transferred_bytes: u64,
    ) -> Result<()> {
        if record.status != BaselineStatus::Synced {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "拉取落盘只能写入一致基线".to_owned(),
            });
        }

        let tx = self.connection.transaction()?;
        upsert_baseline(&tx, mapping_id, path_key, record)?;
        upsert_hash_cache(
            &tx,
            directory_id,
            path_key,
            record.size,
            record.mtime_ns,
            record.hash,
            record.synced_at,
        )?;
        if let Some(log_id) = log_id {
            let bytes =
                i64::try_from(transferred_bytes).map_err(|_| StoreError::InvalidMappingField {
                    field: "sync_log.pulled_bytes",
                    detail: "超出 SQLite INTEGER 范围".to_owned(),
                })?;
            let changed = tx.execute(
                "UPDATE sync_log
                    SET pulled_files = pulled_files + 1,
                        pulled_bytes = pulled_bytes + ?2
                  WHERE log_id = ?1 AND status = 0",
                params![log_id.get(), bytes],
            )?;
            if changed == 0 {
                return Err(StoreError::UnknownSyncLog {
                    log_id: log_id.get(),
                });
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 写入 / 更新一条待定基线。
    ///
    /// 待定条目没有可靠的"双方一致版本"，因此哈希只用于占位；分类时
    /// `Baseline.pending` 会让它保持冲突，直到用户重新选择并成功拉取。
    pub fn put_pending(
        &mut self,
        mapping_id: MappingId,
        path_key: &[u8],
        size: u64,
        mtime_ns: i64,
        hash: Digest,
        now_ms: i64,
    ) -> Result<()> {
        upsert_baseline(
            &self.connection,
            mapping_id,
            path_key,
            &BaselineRecord {
                size,
                mtime_ns,
                hash,
                synced_at: now_ms,
                status: BaselineStatus::Pending,
                pending_since: Some(now_ms),
            },
        )
    }

    /// 标记为待定（冲突选择"保留本地"）：不写哈希，保持旧基线。
    pub fn mark_pending(
        &mut self,
        mapping_id: MappingId,
        path_key: &[u8],
        pending_since: i64,
    ) -> Result<()> {
        let changed = self.connection.execute(
            "UPDATE sync_state
                SET status = 1, pending_since = COALESCE(pending_since, ?3)
              WHERE mapping_id = ?1 AND path_key = ?2",
            params![mapping_id.as_bytes().to_vec(), path_key, pending_since],
        )?;
        if changed == 0 {
            return Err(StoreError::InvalidMappingState {
                mapping_id: mapping_id.to_hex(),
                detail: "待定条目没有基线行".to_owned(),
            });
        }
        Ok(())
    }

    /// 删除一条基线（本机条目已删除）。
    pub fn delete_baseline(&mut self, mapping_id: MappingId, path_key: &[u8]) -> Result<bool> {
        let changed = self.connection.execute(
            "DELETE FROM sync_state WHERE mapping_id = ?1 AND path_key = ?2",
            params![mapping_id.as_bytes().to_vec(), path_key],
        )?;
        Ok(changed > 0)
    }

    /// 待定条目数。
    pub fn pending_count(&self, mapping_id: MappingId) -> Result<u64> {
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM sync_state WHERE mapping_id = ?1 AND status = 1",
            [mapping_id.as_bytes().to_vec()],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// 清空某映射的基线（重建基线 / 结构不兼容时）。
    pub fn clear_baselines(&mut self, mapping_id: MappingId) -> Result<usize> {
        Ok(self.connection.execute(
            "DELETE FROM sync_state WHERE mapping_id = ?1",
            [mapping_id.as_bytes().to_vec()],
        )?)
    }
}

fn upsert_baseline(
    connection: &rusqlite::Connection,
    mapping_id: MappingId,
    path_key: &[u8],
    record: &BaselineRecord,
) -> Result<()> {
    let status = match record.status {
        BaselineStatus::Synced => 0_i64,
        BaselineStatus::Pending => 1_i64,
    };
    connection.execute(
        "INSERT INTO sync_state
             (mapping_id, path_key, size, mtime_ns, hash, synced_at, status, pending_since)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (mapping_id, path_key) DO UPDATE SET
             size = excluded.size,
             mtime_ns = excluded.mtime_ns,
             hash = excluded.hash,
             synced_at = excluded.synced_at,
             status = excluded.status,
             pending_since = excluded.pending_since",
        params![
            mapping_id.as_bytes().to_vec(),
            path_key,
            i64::try_from(record.size).map_err(|_| size_out_of_range())?,
            record.mtime_ns,
            record.hash.as_bytes().to_vec(),
            record.synced_at,
            status,
            record.pending_since,
        ],
    )?;
    Ok(())
}

fn map_record(row: &Row<'_>, base: usize) -> rusqlite::Result<BaselineRecord> {
    let size: i64 = row.get(base)?;
    let mtime_ns: i64 = row.get(base + 1)?;
    let bytes: Vec<u8> = row.get(base + 2)?;
    let synced_at: i64 = row.get(base + 3)?;
    let status_raw: i64 = row.get(base + 4)?;
    let pending_since: Option<i64> = row.get(base + 5)?;
    let status = match status_raw {
        0 => BaselineStatus::Synced,
        1 => BaselineStatus::Pending,
        other => return Err(corrupt("status", format!("未知取值 {other}"))),
    };
    Ok(BaselineRecord {
        size: u64::try_from(size).map_err(|_| corrupt("size", "不能为负数"))?,
        mtime_ns,
        hash: Digest::try_from(bytes.as_slice())
            .map_err(|error| corrupt("hash", error.to_string()))?,
        synced_at,
        status,
        pending_since,
    })
}

fn size_out_of_range() -> StoreError {
    StoreError::InvalidMappingField {
        field: "sync_state.size",
        detail: "超出 SQLite INTEGER 范围".to_owned(),
    }
}

fn corrupt(column: &'static str, detail: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Null,
        Box::new(CorruptEntry {
            column,
            detail: detail.into(),
        }),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("列 {column} 损坏：{detail}")]
struct CorruptEntry {
    column: &'static str,
    detail: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{DeviceId, SyncMode};

    use crate::{NewDevice, TrustState};

    fn store() -> (Store, MappingId) {
        let mut store = Store::open_in_memory().unwrap();
        let peer = DeviceId::from_bytes([7; 32]);
        store
            .upsert_device(&NewDevice {
                device_id: peer,
                public_key: vec![1; 44],
                display_name: "peer".to_owned(),
                trust_state: TrustState::Trusted,
                now_ms: 0,
            })
            .unwrap();
        let mapping = store
            .create_mapping(
                MappingId::from_bytes([1; 16]),
                peer,
                b"/root",
                SyncMode::Loose,
                0,
            )
            .unwrap();
        (store, mapping.mapping_id)
    }

    fn record() -> BaselineRecord {
        BaselineRecord {
            size: 10,
            mtime_ns: 5,
            hash: Digest::from_bytes([3; 32]),
            synced_at: 0,
            status: BaselineStatus::Synced,
            pending_since: None,
        }
    }

    #[test]
    fn baseline_roundtrip_and_pending() {
        let (mut store, mapping) = store();
        store.put_baseline(mapping, b"a", &record()).unwrap();
        assert_eq!(store.baseline(mapping, b"a").unwrap(), Some(record()));
        assert_eq!(store.pending_count(mapping).unwrap(), 0);

        store.mark_pending(mapping, b"a", 9).unwrap();
        let pending = store.baseline(mapping, b"a").unwrap().unwrap();
        assert_eq!(pending.status, BaselineStatus::Pending);
        assert_eq!(pending.pending_since, Some(9));
        assert_eq!(pending.hash, record().hash, "待定不得改写哈希");
        assert_eq!(store.pending_count(mapping).unwrap(), 1);

        assert!(store.delete_baseline(mapping, b"a").unwrap());
        assert!(store.baseline(mapping, b"a").unwrap().is_none());
    }

    #[test]
    fn baselines_lists_all_rows() {
        let (mut store, mapping) = store();
        store.put_baseline(mapping, b"a", &record()).unwrap();
        store.put_baseline(mapping, b"b", &record()).unwrap();
        let rows = store.baselines(mapping).unwrap();
        assert_eq!(rows.len(), 2);
    }
}
