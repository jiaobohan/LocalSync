//! `sync_log` 表：一次同步会话的进行中 / 终局记录。
//!
//! 规格：`doc/Database.md` 第 6 表、第三节事务边界。M5 只写入拉取计数；
//! 删除、冲突与一致性校验的计数由 M6 复用同一行。
//!
//! 崩溃恢复：启动时调用 [`Store::interrupt_in_progress`]，把 `status = 0` 的行
//! 补记为失败 / `interrupted`。

use localsync_proto::{MappingId, SessionId, SyncMode};
use rusqlite::{OptionalExtension, Row, params};

use crate::{Result, Store, StoreError};

/// `sync_log` 行 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SyncLogId(i64);

impl SyncLogId {
    /// 原始 SQLite 行 ID。
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

/// 会话终局状态（`sync_log.status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatus {
    /// 进行中。
    InProgress = 0,
    /// 一致。
    Consistent = 1,
    /// 未完全一致（存在待定项）。
    Pending = 2,
    /// 失败 / 中断。
    Failed = 3,
}

impl SyncStatus {
    fn as_i64(self) -> i64 {
        self as i64
    }

    fn from_i64(value: i64) -> Result<Self> {
        match value {
            0 => Ok(Self::InProgress),
            1 => Ok(Self::Consistent),
            2 => Ok(Self::Pending),
            3 => Ok(Self::Failed),
            other => Err(StoreError::CorruptRow {
                column: "sync_log.status",
                detail: format!("未知取值 {other}"),
            }),
        }
    }
}

/// 一条同步记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncLogRecord {
    /// 行 ID。
    pub log_id: SyncLogId,
    /// 映射。
    pub mapping_id: MappingId,
    /// 会话 ID。
    pub session_id: SessionId,
    /// 对端。
    pub peer_device_id: [u8; 32],
    /// 本次同步模式。
    pub mode: SyncMode,
    /// 本次会话是否做过内容校验（`NameOnly` 口径为 `false`）。
    pub content_verified: bool,
    /// 开始时间（Unix 毫秒）。
    pub started_at: i64,
    /// 结束时间。
    pub finished_at: Option<i64>,
    /// 状态。
    pub status: SyncStatus,
    /// 拉取文件数。
    pub pulled_files: u64,
    /// 拉取字节数。
    pub pulled_bytes: u64,
    /// 删除条目数。
    pub deleted_items: u64,
    /// 冲突条目数。
    pub conflicted_items: u64,
    /// 待定条目数。
    pub pending_items: u64,
    /// 一致性校验差异数。
    pub verify_diff: Option<u64>,
    /// 中断原因。
    pub abort_reason: Option<String>,
}

impl Store {
    /// 开始一次同步会话，返回 `log_id`。
    #[allow(clippy::too_many_arguments)]
    pub fn begin_sync(
        &mut self,
        mapping_id: MappingId,
        session_id: SessionId,
        peer_device_id: [u8; 32],
        mode: SyncMode,
        content_verified: bool,
        now_ms: i64,
    ) -> Result<SyncLogId> {
        self.connection.execute(
            "INSERT INTO sync_log
                 (mapping_id, session_id, peer_device_id, mode, content_verified,
                  started_at, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                mapping_id.as_bytes().to_vec(),
                session_id.as_bytes().to_vec(),
                peer_device_id.to_vec(),
                mode as i64,
                i64::from(content_verified),
                now_ms,
                SyncStatus::InProgress.as_i64(),
            ],
        )?;
        Ok(SyncLogId(self.connection.last_insert_rowid()))
    }

    /// 写入终局。只允许从"进行中"迁移一次。
    pub fn finish_sync(
        &mut self,
        log_id: SyncLogId,
        status: SyncStatus,
        verify_diff: Option<u64>,
        abort_reason: Option<&str>,
        now_ms: i64,
    ) -> Result<()> {
        if status == SyncStatus::InProgress {
            return Err(StoreError::InvalidMappingState {
                mapping_id: "sync_log".to_owned(),
                detail: "终局不能是进行中".to_owned(),
            });
        }
        let verify_diff = verify_diff
            .map(|value| {
                i64::try_from(value).map_err(|_| StoreError::InvalidMappingField {
                    field: "sync_log.verify_diff",
                    detail: "超出 SQLite INTEGER 范围".to_owned(),
                })
            })
            .transpose()?;
        let changed = self.connection.execute(
            "UPDATE sync_log
                SET finished_at = ?2, status = ?3, verify_diff = ?4,
                    abort_reason = ?5
              WHERE log_id = ?1 AND status = ?6",
            params![
                log_id.get(),
                now_ms,
                status.as_i64(),
                verify_diff,
                abort_reason,
                SyncStatus::InProgress.as_i64(),
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::UnknownSyncLog {
                log_id: log_id.get(),
            });
        }
        Ok(())
    }

    /// 累加冲突 / 待定计数。只允许写进行中的会话。
    pub fn add_sync_totals(
        &mut self,
        log_id: SyncLogId,
        conflicted: u64,
        pending: u64,
    ) -> Result<()> {
        let conflicted =
            i64::try_from(conflicted).map_err(|_| StoreError::InvalidMappingField {
                field: "sync_log.conflicted_items",
                detail: "超出 SQLite INTEGER 范围".to_owned(),
            })?;
        let pending = i64::try_from(pending).map_err(|_| StoreError::InvalidMappingField {
            field: "sync_log.pending_items",
            detail: "超出 SQLite INTEGER 范围".to_owned(),
        })?;
        let changed = self.connection.execute(
            "UPDATE sync_log
                SET conflicted_items = conflicted_items + ?2,
                    pending_items = pending_items + ?3
              WHERE log_id = ?1 AND status = 0",
            params![log_id.get(), conflicted, pending],
        )?;
        if changed == 0 {
            return Err(StoreError::UnknownSyncLog {
                log_id: log_id.get(),
            });
        }
        Ok(())
    }

    /// 启动恢复：把所有进行中的会话补记为 `Failed / interrupted`。
    pub fn interrupt_in_progress(&mut self, now_ms: i64) -> Result<usize> {
        Ok(self.connection.execute(
            "UPDATE sync_log
                SET status = ?1, finished_at = ?2, abort_reason = 'interrupted'
              WHERE status = ?3",
            params![
                SyncStatus::Failed.as_i64(),
                now_ms,
                SyncStatus::InProgress.as_i64(),
            ],
        )?)
    }

    /// 读取一条同步记录。
    pub fn sync_log(&self, log_id: SyncLogId) -> Result<Option<SyncLogRecord>> {
        let record = self
            .connection
            .query_row(
                "SELECT log_id, mapping_id, session_id, peer_device_id, mode,
                        started_at, finished_at, status, pulled_files, pulled_bytes,
                        deleted_items, conflicted_items, pending_items, verify_diff,
                        abort_reason, content_verified
                   FROM sync_log WHERE log_id = ?1",
                [log_id.get()],
                map_record,
            )
            .optional()?;
        Ok(record)
    }

    /// 某映射最近一条同步记录。
    /// 最近的同步记录（新的在前），供会话日志导出。
    pub fn recent_sync_logs(&self, limit: u32) -> Result<Vec<SyncLogRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT log_id, mapping_id, session_id, peer_device_id, mode,
                    started_at, finished_at, status, pulled_files, pulled_bytes,
                    deleted_items, conflicted_items, pending_items, verify_diff,
                    abort_reason, content_verified
               FROM sync_log
              ORDER BY started_at DESC, log_id DESC
              LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], map_record)?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    pub fn latest_sync_log(&self, mapping_id: MappingId) -> Result<Option<SyncLogRecord>> {
        let record = self
            .connection
            .query_row(
                "SELECT log_id, mapping_id, session_id, peer_device_id, mode,
                        started_at, finished_at, status, pulled_files, pulled_bytes,
                        deleted_items, conflicted_items, pending_items, verify_diff,
                        abort_reason, content_verified
                   FROM sync_log
                  WHERE mapping_id = ?1
                  ORDER BY started_at DESC, log_id DESC
                  LIMIT 1",
                [mapping_id.as_bytes().to_vec()],
                map_record,
            )
            .optional()?;
        Ok(record)
    }
}

fn map_record(row: &Row<'_>) -> rusqlite::Result<SyncLogRecord> {
    let log_id = row.get::<_, i64>(0)?;
    let mapping_bytes: Vec<u8> = row.get(1)?;
    let session_bytes: Vec<u8> = row.get(2)?;
    let peer_bytes: Vec<u8> = row.get(3)?;
    let mode_raw: i64 = row.get(4)?;

    let mapping_id = MappingId::try_from(mapping_bytes.as_slice())
        .map_err(|error| corrupt("mapping_id", error.to_string()))?;
    let session_id = SessionId::try_from(session_bytes.as_slice())
        .map_err(|error| corrupt("session_id", error.to_string()))?;
    let peer_device_id: [u8; 32] = peer_bytes
        .as_slice()
        .try_into()
        .map_err(|_| corrupt("peer_device_id", "长度必须为 32".to_owned()))?;
    let mode = match mode_raw {
        0 => SyncMode::Loose,
        1 => SyncMode::Strict,
        other => return Err(corrupt("mode", format!("未知取值 {other}"))),
    };
    let status_raw: i64 = row.get(7)?;
    let status = SyncStatus::from_i64(status_raw).map_err(|error| match error {
        StoreError::CorruptRow { detail, .. } => corrupt("status", detail),
        other => corrupt("status", other.to_string()),
    })?;

    Ok(SyncLogRecord {
        log_id: SyncLogId(log_id),
        mapping_id,
        session_id,
        peer_device_id,
        mode,
        content_verified: row.get(15)?,
        started_at: row.get(5)?,
        finished_at: row.get(6)?,
        status,
        pulled_files: to_u64(row.get(8)?, "pulled_files")?,
        pulled_bytes: to_u64(row.get(9)?, "pulled_bytes")?,
        deleted_items: to_u64(row.get(10)?, "deleted_items")?,
        conflicted_items: to_u64(row.get(11)?, "conflicted_items")?,
        pending_items: to_u64(row.get(12)?, "pending_items")?,
        verify_diff: row
            .get::<_, Option<i64>>(13)?
            .map(|value| to_u64(value, "verify_diff"))
            .transpose()?,
        abort_reason: row.get(14)?,
    })
}

fn to_u64(value: i64, column: &'static str) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| corrupt(column, "不能为负数".to_owned()))
}

fn corrupt(column: &'static str, detail: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Null,
        Box::new(CorruptField { column, detail }),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("列 {column} 损坏：{detail}")]
struct CorruptField {
    column: &'static str,
    detail: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use localsync_proto::{SessionId, SyncMode};

    use super::*;
    use crate::{BaselineRecord, BaselineStatus, NewDevice, TrustState};

    fn store_with_mapping(peer: [u8; 32], mapping: MappingId) -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .upsert_device(&NewDevice {
                device_id: localsync_proto::DeviceId::from_bytes(peer),
                public_key: vec![0x5a; 44],
                display_name: "peer".to_owned(),
                trust_state: TrustState::Trusted,
                now_ms: 0,
            })
            .unwrap();
        store
            .create_mapping(
                mapping,
                localsync_proto::DeviceId::from_bytes(peer),
                b"fixture/root",
                SyncMode::Loose,
                0,
            )
            .unwrap();
        store
    }

    #[test]
    fn begin_commit_and_finish_are_consistent() {
        let mapping = MappingId::from_bytes([1; 16]);
        let peer = [2; 32];
        let mut store = store_with_mapping(peer, mapping);
        let session = SessionId::from_bytes([3; 16]);
        let log_id = store
            .begin_sync(mapping, session, peer, SyncMode::Loose, true, 100)
            .unwrap();

        let baseline = BaselineRecord {
            size: 42,
            mtime_ns: 7,
            hash: localsync_proto::Digest::from_bytes([9; 32]),
            synced_at: 101,
            status: BaselineStatus::Synced,
            pending_since: None,
        };
        let directory = store
            .mapping(mapping)
            .unwrap()
            .unwrap()
            .local_directory_id
            .unwrap();
        store
            .commit_pull(mapping, b"key", &baseline, Some(log_id), 11)
            .unwrap();

        let record = store.sync_log(log_id).unwrap().unwrap();
        assert_eq!(record.status, SyncStatus::InProgress);
        assert!(record.content_verified, "Hash 口径默认记录已校验内容");
        assert_eq!(record.pulled_files, 1);
        assert_eq!(record.pulled_bytes, 11);
        assert_eq!(
            store.baseline(mapping, b"key").unwrap().unwrap().hash,
            baseline.hash
        );
        // 哈希缓存由调用方在刷盘成功后补写（`hash_cache_put_batch`），
        // `commit_pull` 只负责基线与计数：缓存必须晚于 fsync，否则断电后会把
        // 坏内容按 size + mtime 命中成“已同步”。
        assert!(
            store.hash_cache_get(directory, b"key").unwrap().is_none(),
            "落盘事务不得提前写哈希缓存"
        );

        store
            .finish_sync(log_id, SyncStatus::Consistent, Some(0), None, 200)
            .unwrap();
        let record = store.latest_sync_log(mapping).unwrap().unwrap();
        assert_eq!(record.status, SyncStatus::Consistent);
        assert_eq!(record.finished_at, Some(200));
        assert_eq!(record.verify_diff, Some(0));
        assert_eq!(record.pulled_files, 1);
    }

    #[test]
    fn recent_logs_are_newest_first_and_limited() {
        let mapping = MappingId::from_bytes([1; 16]);
        let peer = [2; 32];
        let mut store = store_with_mapping(peer, mapping);
        let first = store
            .begin_sync(
                mapping,
                SessionId::from_bytes([5; 16]),
                peer,
                SyncMode::Loose,
                true,
                100,
            )
            .unwrap();
        let second = store
            .begin_sync(
                mapping,
                SessionId::from_bytes([6; 16]),
                peer,
                SyncMode::Strict,
                true,
                200,
            )
            .unwrap();
        store
            .finish_sync(second, SyncStatus::Consistent, Some(0), None, 300)
            .unwrap();

        let recent = store.recent_sync_logs(10).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].log_id, second, "新的会话记录排在前面");
        assert_eq!(recent[1].log_id, first);

        let limited = store.recent_sync_logs(1).unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].log_id, second);
        store
            .finish_sync(first, SyncStatus::Failed, None, Some("cancelled"), 400)
            .unwrap();
        assert_eq!(
            store.recent_sync_logs(10).unwrap()[1]
                .abort_reason
                .as_deref(),
            Some("cancelled")
        );
    }

    #[test]
    fn name_only_sessions_record_unverified_content() {
        let mapping = MappingId::from_bytes([1; 16]);
        let peer = [2; 32];
        let mut store = store_with_mapping(peer, mapping);
        let log_id = store
            .begin_sync(
                mapping,
                SessionId::from_bytes([4; 16]),
                peer,
                SyncMode::Loose,
                false,
                10,
            )
            .unwrap();
        let record = store.sync_log(log_id).unwrap().unwrap();
        assert!(!record.content_verified, "按名称口径必须记录未校验内容");

        store
            .finish_sync(log_id, SyncStatus::Consistent, Some(0), None, 20)
            .unwrap();
        assert!(!store.sync_log(log_id).unwrap().unwrap().content_verified);
    }

    #[test]
    fn interrupted_sessions_are_marked_failed() {
        let mapping = MappingId::from_bytes([1; 16]);
        let peer = [2; 32];
        let mut store = store_with_mapping(peer, mapping);
        let log_id = store
            .begin_sync(
                mapping,
                SessionId::from_bytes([3; 16]),
                peer,
                SyncMode::Strict,
                true,
                100,
            )
            .unwrap();

        assert_eq!(store.interrupt_in_progress(300).unwrap(), 1);
        let record = store.sync_log(log_id).unwrap().unwrap();
        assert_eq!(record.status, SyncStatus::Failed);
        assert_eq!(record.abort_reason.as_deref(), Some("interrupted"));
        assert_eq!(record.finished_at, Some(300));
    }

    #[test]
    fn unknown_log_rolls_back_baseline() {
        let mapping = MappingId::from_bytes([1; 16]);
        let peer = [2; 32];
        let mut store = store_with_mapping(peer, mapping);
        let baseline = BaselineRecord {
            size: 1,
            mtime_ns: 1,
            hash: localsync_proto::Digest::from_bytes([9; 32]),
            synced_at: 1,
            status: BaselineStatus::Synced,
            pending_since: None,
        };

        let error = store
            .commit_pull(mapping, b"key", &baseline, Some(SyncLogId(999)), 1)
            .unwrap_err();
        assert!(matches!(error, StoreError::UnknownSyncLog { .. }));
        assert!(store.baseline(mapping, b"key").unwrap().is_none());
    }

    #[test]
    fn duplicate_session_id_is_rejected() {
        let mapping = MappingId::from_bytes([1; 16]);
        let peer = [2; 32];
        let mut store = store_with_mapping(peer, mapping);
        let session = SessionId::from_bytes([3; 16]);
        store
            .begin_sync(mapping, session, peer, SyncMode::Loose, true, 1)
            .unwrap();
        let error = store
            .begin_sync(mapping, session, peer, SyncMode::Loose, true, 2)
            .unwrap_err();
        assert!(matches!(error, StoreError::Sqlite(_)));
    }
}
