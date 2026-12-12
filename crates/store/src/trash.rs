//! `trash_index` 表：回收站索引与待定基线辅助。
//!
//! 规格：`doc/Database.md` 第 7 表与第三节事务边界。
//!
//! 纪律：
//!
//! - **先移动文件，再写索引**；文件移动失败不写行；
//! - 写索引、删除该路径的旧基线、`sync_log.deleted_items + 1` 在同一事务；
//! - 行存在但文件不存在时，由调用方按"已丢失"展示并清理，不在读路径上判死；
//! - 过期清理只删索引行，文件删除由 `fs` 执行（先文件、后行）。

use localsync_proto::{Digest, EntryKind, MappingId, SessionId};
use rusqlite::{OptionalExtension, Row, params};

use crate::{Result, Store, StoreError, SyncLogId};

/// 回收站保留期：30 天。
pub const TRASH_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// 一条待写入的回收站记录。
#[derive(Debug, Clone, Copy)]
pub struct NewTrashEntry<'a> {
    /// 所属映射。
    pub mapping_id: MappingId,
    /// 原位置（平台编码的相对路径字节）。
    pub original_path: &'a [u8],
    /// 原位置的归一化键。
    pub path_key: &'a [u8],
    /// 文件 / 目录。
    pub kind: EntryKind,
    /// 内容大小；目录为 0。
    pub size: u64,
    /// 内容哈希；目录为 `None`。
    pub hash: Option<Digest>,
    /// 实际落点（平台编码的相对路径字节，位于 `.localsync/trash/` 下）。
    pub trash_path: &'a [u8],
    /// 删除时间（Unix 毫秒）。
    pub deleted_at: i64,
}

/// 一个带待恢复条目的本机目录；列表按目录分组时使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashDirectory {
    /// 目录 ID。
    pub directory_id: i64,
    /// 本机目录的平台编码路径。
    pub local_path: Vec<u8>,
    /// 展示名；未发布的本机目录可能为空。
    pub name: String,
}

/// 一条回收站记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashEntry {
    /// 行 ID（撤销时使用）。
    pub trash_id: i64,
    /// 所属目录。
    pub directory_id: i64,
    /// 产生该记录的会话。
    pub session_id: Option<SessionId>,
    /// 原位置（平台编码的相对路径字节）。
    pub original_path: Vec<u8>,
    /// 原位置的归一化键。
    pub path_key: Vec<u8>,
    /// 文件 / 目录。
    pub kind: EntryKind,
    /// 内容大小；目录为 0。
    pub size: u64,
    /// 内容哈希；目录为 `None`。
    pub hash: Option<Digest>,
    /// 实际落点（平台编码的相对路径字节）。
    pub trash_path: Vec<u8>,
    /// 删除时间。
    pub deleted_at: i64,
    /// 过期时间。
    pub expires_at: i64,
    /// 撤销时间；非 `None` 表示已恢复。
    pub restored_at: Option<i64>,
}

impl Store {
    /// 写入一条回收站索引。
    ///
    /// 与"删除该路径旧基线"和"会话删除计数 +1"同事务。调用方必须在调用前
    /// 已经成功把文件移动到 `trash_path`；本方法失败时调用方应尝试把文件移回。
    pub fn record_trash(
        &mut self,
        entry: &NewTrashEntry<'_>,
        log_id: Option<SyncLogId>,
    ) -> Result<i64> {
        let size = i64::try_from(entry.size).map_err(|_| StoreError::InvalidMappingField {
            field: "trash_index.size",
            detail: "超出 SQLite INTEGER 范围".to_owned(),
        })?;
        let expires_at = entry.deleted_at.saturating_add(TRASH_RETENTION_MS);

        let tx = self.connection.transaction()?;
        let session_id: Option<Vec<u8>> = match log_id {
            Some(log_id) => {
                let row = tx
                    .query_row(
                        "SELECT session_id FROM sync_log
                          WHERE log_id = ?1 AND status = 0",
                        [log_id.get()],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .optional()?;
                Some(row.ok_or(StoreError::UnknownSyncLog {
                    log_id: log_id.get(),
                })?)
            }
            None => None,
        };

        let directory_id: i64 = tx
            .query_row(
                "SELECT CASE WHEN origin = 0 THEN source_directory_id ELSE target_directory_id END
                   FROM mappings WHERE mapping_id = ?1",
                [entry.mapping_id.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::MappingNotFound {
                mapping_id: entry.mapping_id.to_hex(),
            })?;

        tx.execute(
            "INSERT INTO trash_index
                 (directory_id, session_id, original_path, path_key, kind, size, hash,
                  trash_path, deleted_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                directory_id,
                session_id,
                entry.original_path,
                entry.path_key,
                entry.kind as i64,
                size,
                entry.hash.map(|hash| hash.as_bytes().to_vec()),
                entry.trash_path,
                entry.deleted_at,
                expires_at,
            ],
        )?;
        let trash_id = tx.last_insert_rowid();

        // 删除后旧基线不再有意义：留着重放会成为"无源端条目"的陈旧状态。
        tx.execute(
            "DELETE FROM sync_state WHERE mapping_id = ?1 AND path_key = ?2",
            params![entry.mapping_id.as_bytes().to_vec(), entry.path_key],
        )?;

        if let Some(log_id) = log_id {
            let changed = tx.execute(
                "UPDATE sync_log
                    SET deleted_items = deleted_items + 1
                  WHERE log_id = ?1 AND status = 0",
                [log_id.get()],
            )?;
            if changed == 0 {
                return Err(StoreError::UnknownSyncLog {
                    log_id: log_id.get(),
                });
            }
        }

        tx.commit()?;
        Ok(trash_id)
    }

    /// 某映射所在目录的回收站记录；默认不包含已恢复的行。
    pub fn trash_entries(
        &self,
        mapping_id: MappingId,
        include_restored: bool,
    ) -> Result<Vec<TrashEntry>> {
        let Some(directory_id) = self.local_directory_for_mapping(mapping_id)? else {
            return Ok(Vec::new());
        };
        self.trash_entries_for_directory(directory_id, include_restored)
    }

    /// 某本机目录的回收站记录；默认不包含已恢复的行。
    ///
    /// 回收站按目录存，同一目录的共享与镜像关系看到同一份列表。
    pub fn trash_entries_for_directory(
        &self,
        directory_id: i64,
        include_restored: bool,
    ) -> Result<Vec<TrashEntry>> {
        let sql = if include_restored {
            "SELECT trash_id, directory_id, session_id, original_path, path_key, kind,
                    size, hash, trash_path, deleted_at, expires_at, restored_at
               FROM trash_index WHERE directory_id = ?1 ORDER BY deleted_at, trash_id"
        } else {
            "SELECT trash_id, directory_id, session_id, original_path, path_key, kind,
                    size, hash, trash_path, deleted_at, expires_at, restored_at
               FROM trash_index WHERE directory_id = ?1 AND restored_at IS NULL
               ORDER BY deleted_at, trash_id"
        };
        let mut statement = self.connection.prepare(sql)?;
        let rows = statement.query_map([directory_id], map_entry)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// 全部有待恢复条目的本机目录；列表分组与过期清理共用。
    ///
    /// 只返回本机目录（`local_path` 非空）。已删除目录的索引行由外键级联清掉。
    pub fn local_directories_with_trash(&self) -> Result<Vec<TrashDirectory>> {
        let mut statement = self.connection.prepare(
            "SELECT DISTINCT d.directory_id, d.local_path, d.name
               FROM trash_index t
               JOIN directories d ON d.directory_id = t.directory_id
              WHERE t.restored_at IS NULL AND d.local_path IS NOT NULL
              ORDER BY d.directory_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(TrashDirectory {
                directory_id: row.get(0)?,
                local_path: row.get(1)?,
                name: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 待恢复条目总数（导航徽标用，不读取路径与哈希）。
    pub fn trash_pending_count(&self) -> Result<usize> {
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM trash_index WHERE restored_at IS NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    /// 按行 ID 读取一条回收站记录。
    pub fn trash_entry(&self, trash_id: i64) -> Result<Option<TrashEntry>> {
        let entry = self
            .connection
            .query_row(
                "SELECT trash_id, directory_id, session_id, original_path, path_key, kind,
                        size, hash, trash_path, deleted_at, expires_at, restored_at
                   FROM trash_index WHERE trash_id = ?1",
                [trash_id],
                map_entry,
            )
            .optional()?;
        Ok(entry)
    }

    /// 标记为已恢复。只允许从未恢复的行迁移一次。
    pub fn mark_trash_restored(&mut self, trash_id: i64, now_ms: i64) -> Result<()> {
        let changed = self.connection.execute(
            "UPDATE trash_index
                SET restored_at = ?2
              WHERE trash_id = ?1 AND restored_at IS NULL",
            params![trash_id, now_ms],
        )?;
        if changed == 0 {
            return Err(StoreError::InvalidMappingState {
                mapping_id: "trash_index".to_owned(),
                detail: format!("回收站记录 {trash_id} 不存在或已恢复"),
            });
        }
        Ok(())
    }

    /// 到期记录（`expires_at <= now`，未恢复），按过期时间排序。
    pub fn expired_trash(&self, mapping_id: MappingId, now_ms: i64) -> Result<Vec<TrashEntry>> {
        let Some(directory_id) = self.local_directory_for_mapping(mapping_id)? else {
            return Ok(Vec::new());
        };
        self.expired_trash_on_directory(directory_id, now_ms)
    }

    /// 某本机目录的到期记录（`expires_at <= now`，未恢复）。
    pub fn expired_trash_on_directory(
        &self,
        directory_id: i64,
        now_ms: i64,
    ) -> Result<Vec<TrashEntry>> {
        let mut statement = self.connection.prepare(
            "SELECT trash_id, directory_id, session_id, original_path, path_key, kind,
                    size, hash, trash_path, deleted_at, expires_at, restored_at
               FROM trash_index
              WHERE directory_id = ?1 AND restored_at IS NULL AND expires_at <= ?2
              ORDER BY expires_at, trash_id",
        )?;
        let rows = statement.query_map(params![directory_id, now_ms], map_entry)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// 一组回收站记录；用于界面按需校验可恢复状态。
    ///
    /// 分块查询，避免 SQLite 变量数上限；返回顺序与入参一致，未知 ID 被跳过。
    pub fn trash_entries_by_ids(&self, trash_ids: &[i64]) -> Result<Vec<TrashEntry>> {
        let mut by_id = std::collections::HashMap::with_capacity(trash_ids.len());
        for chunk in trash_ids.chunks(400) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT trash_id, directory_id, session_id, original_path, path_key, kind,
                        size, hash, trash_path, deleted_at, expires_at, restored_at
                   FROM trash_index WHERE trash_id IN ({placeholders})"
            );
            let mut statement = self.connection.prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), map_entry)?;
            for row in rows {
                let entry = row?;
                by_id.insert(entry.trash_id, entry);
            }
        }
        Ok(trash_ids
            .iter()
            .filter_map(|trash_id| by_id.remove(trash_id))
            .collect())
    }

    /// 待恢复条目的行 ID；`directory_id` 为 `None` 时覆盖全部本机目录。
    ///
    /// 「清空回收站」按执行时的全量取行，不复用界面的分页 / 过滤结果，
    /// 避免用户看到的范围与实际删除范围不一致。
    pub fn pending_trash_ids(&self, directory_id: Option<i64>) -> Result<Vec<i64>> {
        let mut statement = self.connection.prepare(
            "SELECT trash_id FROM trash_index
              WHERE restored_at IS NULL AND (?1 IS NULL OR directory_id = ?1)
              ORDER BY trash_id",
        )?;
        let rows = statement.query_map([directory_id], |row| row.get::<_, i64>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// 删除一条索引行（文件已删除或记录已丢失）。
    pub fn delete_trash_row(&mut self, trash_id: i64) -> Result<bool> {
        let changed = self
            .connection
            .execute("DELETE FROM trash_index WHERE trash_id = ?1", [trash_id])?;
        Ok(changed > 0)
    }

    /// 映射对应的本机目录 ID。
    fn local_directory_for_mapping(&self, mapping_id: MappingId) -> Result<Option<i64>> {
        let directory_id: Option<Option<i64>> = self
            .connection
            .query_row(
                "SELECT CASE WHEN origin = 0 THEN source_directory_id ELSE target_directory_id END
                   FROM mappings WHERE mapping_id = ?1",
                [mapping_id.as_bytes().to_vec()],
                |row| row.get(0),
            )
            .optional()?;
        match directory_id {
            None => Err(StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            }),
            Some(value) => Ok(value),
        }
    }

    /// 待定（`sync_state.status = 1`）的归一化键。
    ///
    /// 一致性校验时这些条目不计入差异：它们本来就是"保留本地"的显式例外。
    pub fn pending_keys(&self, mapping_id: MappingId) -> Result<Vec<Vec<u8>>> {
        let mut statement = self
            .connection
            .prepare("SELECT path_key FROM sync_state WHERE mapping_id = ?1 AND status = 1")?;
        let rows = statement.query_map([mapping_id.as_bytes().to_vec()], |row| row.get(0))?;
        let mut keys = Vec::new();
        for row in rows {
            keys.push(row?);
        }
        Ok(keys)
    }

    /// 该映射是否完成过至少一次一致的严格同步（G3 的"首次严格同步"判据）。
    pub fn has_successful_strict_sync(&self, mapping_id: MappingId) -> Result<bool> {
        let found: i64 = self.connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sync_log
                  WHERE mapping_id = ?1 AND mode = 1 AND status = 1
             )",
            [mapping_id.as_bytes().to_vec()],
            |row| row.get(0),
        )?;
        Ok(found != 0)
    }
}

fn map_entry(row: &Row<'_>) -> rusqlite::Result<TrashEntry> {
    let directory_id: i64 = row.get(1)?;
    let session_id = row
        .get::<_, Option<Vec<u8>>>(2)?
        .map(|bytes| {
            SessionId::try_from(bytes.as_slice())
                .map_err(|error| corrupt("session_id", error.to_string()))
        })
        .transpose()?;
    let kind = match row.get::<_, i64>(5)? {
        0 => EntryKind::File,
        1 => EntryKind::Dir,
        other => return Err(corrupt("kind", format!("未知取值 {other}"))),
    };
    let size = u64::try_from(row.get::<_, i64>(6)?)
        .map_err(|_| corrupt("size", "不能为负数".to_owned()))?;
    let hash = row
        .get::<_, Option<Vec<u8>>>(7)?
        .map(|bytes| {
            Digest::try_from(bytes.as_slice()).map_err(|error| corrupt("hash", error.to_string()))
        })
        .transpose()?;

    Ok(TrashEntry {
        trash_id: row.get(0)?,
        directory_id,
        session_id,
        original_path: row.get(3)?,
        path_key: row.get(4)?,
        kind,
        size,
        hash,
        trash_path: row.get(8)?,
        deleted_at: row.get(9)?,
        expires_at: row.get(10)?,
        restored_at: row.get(11)?,
    })
}

fn corrupt(column: &'static str, detail: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Null,
        Box::new(CorruptTrash { column, detail }),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("列 {column} 损坏：{detail}")]
struct CorruptTrash {
    column: &'static str,
    detail: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{DeviceId, SessionId, SyncMode};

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
            .unwrap()
            .mapping_id;
        (store, mapping)
    }

    fn new_entry(mapping: MappingId) -> NewTrashEntry<'static> {
        NewTrashEntry {
            mapping_id: mapping,
            original_path: b"/root/a.txt",
            path_key: b"a.txt",
            kind: EntryKind::File,
            size: 3,
            hash: Some(Digest::from_bytes([9; 32])),
            trash_path: b"/root/.localsync/trash/1/a.txt",
            deleted_at: 1_000,
        }
    }

    #[test]
    fn record_and_list_pending_trash() {
        let (mut store, mapping) = store();
        let id = store.record_trash(&new_entry(mapping), None).unwrap();
        let entries = store.trash_entries(mapping, false).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].trash_id, id);
        assert_eq!(entries[0].expires_at, 1_000 + TRASH_RETENTION_MS);
        assert_eq!(entries[0].kind, EntryKind::File);
        assert_eq!(entries[0].hash, Some(Digest::from_bytes([9; 32])));

        store.mark_trash_restored(id, 2_000).unwrap();
        assert!(store.trash_entries(mapping, false).unwrap().is_empty());
        assert_eq!(store.trash_entries(mapping, true).unwrap().len(), 1);
        assert!(store.mark_trash_restored(id, 3_000).is_err());
    }

    #[test]
    fn recording_trash_drops_the_old_baseline() {
        let (mut store, mapping) = store();
        store
            .put_baseline(
                mapping,
                b"a.txt",
                &crate::BaselineRecord {
                    size: 3,
                    mtime_ns: 0,
                    hash: Digest::from_bytes([9; 32]),
                    synced_at: 0,
                    status: crate::BaselineStatus::Synced,
                    pending_since: None,
                },
            )
            .unwrap();
        store.record_trash(&new_entry(mapping), None).unwrap();
        assert!(store.baseline(mapping, b"a.txt").unwrap().is_none());
    }

    #[test]
    fn expired_rows_are_selected_by_time() {
        let (mut store, mapping) = store();
        let id = store.record_trash(&new_entry(mapping), None).unwrap();
        assert!(
            store
                .expired_trash(mapping, 1_000 + TRASH_RETENTION_MS)
                .unwrap()
                .iter()
                .any(|entry| entry.trash_id == id)
        );
        assert!(store.expired_trash(mapping, 999).unwrap().is_empty());
        assert!(store.delete_trash_row(id).unwrap());
        assert!(store.trash_entry(id).unwrap().is_none());
    }

    #[test]
    fn directories_with_trash_and_pending_count_are_scoped() {
        let (mut store, first) = store();
        let peer = DeviceId::from_bytes([7; 32]);
        let second = store
            .create_mapping(
                MappingId::from_bytes([2; 16]),
                peer,
                b"/root2",
                SyncMode::Loose,
                0,
            )
            .unwrap()
            .mapping_id;

        let mut entry = new_entry(first);
        store.record_trash(&entry, None).unwrap();
        entry.mapping_id = second;
        entry.original_path = b"/root2/b.txt";
        entry.path_key = b"b.txt";
        entry.trash_path = b"/root2/.localsync/trash/1/b.txt";
        entry.deleted_at = 2_000;
        store.record_trash(&entry, None).unwrap();

        assert_eq!(store.trash_pending_count().unwrap(), 2);
        let directories = store.local_directories_with_trash().unwrap();
        assert_eq!(directories.len(), 2);
        assert!(
            directories
                .iter()
                .all(|directory| !directory.local_path.is_empty())
        );

        let first_directory = store
            .mapping(first)
            .unwrap()
            .unwrap()
            .local_directory_id
            .unwrap();
        let second_directory = store
            .mapping(second)
            .unwrap()
            .unwrap()
            .local_directory_id
            .unwrap();
        assert_eq!(
            store
                .trash_entries_for_directory(first_directory, false)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .trash_entries_by_ids(&[1, 2])
                .unwrap()
                .into_iter()
                .map(|entry| entry.trash_id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(store.trash_entries_by_ids(&[999]).unwrap().is_empty());

        // 过期读取按目录隔离：只有第一条到期时，第二条仍不返回。
        assert_eq!(
            store
                .expired_trash_on_directory(first_directory, 1_000 + TRASH_RETENTION_MS)
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .expired_trash_on_directory(second_directory, 1_000 + TRASH_RETENTION_MS)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pending_trash_ids_follow_directory_scope() {
        let (mut store, first) = store();
        let peer = DeviceId::from_bytes([7; 32]);
        let second = store
            .create_mapping(
                MappingId::from_bytes([2; 16]),
                peer,
                b"/root2",
                SyncMode::Loose,
                0,
            )
            .unwrap()
            .mapping_id;

        let first_directory = store
            .mapping(first)
            .unwrap()
            .unwrap()
            .local_directory_id
            .unwrap();
        let second_directory = store
            .mapping(second)
            .unwrap()
            .unwrap()
            .local_directory_id
            .unwrap();

        let mut entry = new_entry(first);
        let kept = store.record_trash(&entry, None).unwrap();
        entry.path_key = b"b.txt";
        entry.trash_path = b"/root/.localsync/trash/2/b.txt";
        entry.deleted_at = 2_000;
        let restored = store.record_trash(&entry, None).unwrap();
        entry.mapping_id = second;
        entry.original_path = b"/root2/c.txt";
        entry.path_key = b"c.txt";
        entry.trash_path = b"/root2/.localsync/trash/3/c.txt";
        entry.deleted_at = 3_000;
        let other = store.record_trash(&entry, None).unwrap();

        store.mark_trash_restored(restored, 4_000).unwrap();

        assert_eq!(
            store.pending_trash_ids(None).unwrap(),
            vec![kept, other],
            "整批清理只取未恢复行"
        );
        assert_eq!(
            store.pending_trash_ids(Some(first_directory)).unwrap(),
            vec![kept],
            "目录作用域不得波及其它目录"
        );
        assert!(store.pending_trash_ids(Some(second_directory)).unwrap() == vec![other]);
    }

    #[test]
    fn pending_keys_and_strict_success_are_reported() {
        let (mut store, mapping) = store();
        assert!(!store.has_successful_strict_sync(mapping).unwrap());

        store
            .put_pending(mapping, b"a.txt", 3, 0, Digest::from_bytes([1; 32]), 5)
            .unwrap();
        assert_eq!(
            store.pending_keys(mapping).unwrap(),
            vec![b"a.txt".to_vec()]
        );
        assert_eq!(store.pending_count(mapping).unwrap(), 1);

        let log = store
            .begin_sync(
                mapping,
                SessionId::from_bytes([4; 16]),
                [7; 32],
                SyncMode::Strict,
                true,
                0,
            )
            .unwrap();
        store
            .finish_sync(log, crate::SyncStatus::Consistent, Some(0), None, 1)
            .unwrap();
        assert!(store.has_successful_strict_sync(mapping).unwrap());
    }
}
