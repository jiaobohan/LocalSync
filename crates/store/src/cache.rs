//! `hash_cache` 表：内容哈希缓存。
//!
//! 规格：`doc/Database.md` 第 4 表。本模块只存取，不决定"要不要重算"：
//! 命中策略（`size` 相同 + `mtime` 在容差内）属于 `fs`。
//!
//! 缓存是可重建数据：结构不兼容或读取失败可以整表清空，代价是重哈希。

use std::collections::HashSet;

use localsync_proto::Digest;
use rusqlite::{OptionalExtension, Row, params};

use crate::{Result, Store, StoreError};

/// 一条哈希缓存。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashCacheEntry {
    /// 计算哈希时的大小。
    pub size: u64,
    /// 计算哈希时的 `mtime_ns`。
    pub mtime_ns: i64,
    /// BLAKE3。
    pub hash: Digest,
}

impl Store {
    /// 读取单条缓存。
    pub fn hash_cache_get(
        &self,
        directory_id: i64,
        path_key: &[u8],
    ) -> Result<Option<HashCacheEntry>> {
        let entry = self
            .connection
            .query_row(
                "SELECT size, mtime_ns, hash FROM hash_cache
                  WHERE directory_id = ?1 AND path_key = ?2",
                params![directory_id, path_key],
                map_entry,
            )
            .optional()?;
        Ok(entry)
    }

    /// 批量 upsert（单个事务）。返回写入条数。
    pub fn hash_cache_put_batch(
        &mut self,
        directory_id: i64,
        entries: &[(Vec<u8>, HashCacheEntry)],
        now_ms: i64,
    ) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let tx = self.connection.transaction()?;
        for (path_key, entry) in entries {
            upsert_hash_cache(
                &tx,
                directory_id,
                path_key,
                entry.size,
                entry.mtime_ns,
                entry.hash,
                now_ms,
            )?;
        }
        tx.commit()?;
        Ok(entries.len())
    }

    /// 删除不在 `keep` 里的缓存行（文件已不存在）。
    ///
    /// 分批删除，避免一次 `DELETE` 携带过多参数。
    pub fn hash_cache_prune(
        &mut self,
        directory_id: i64,
        keep: &HashSet<Vec<u8>>,
    ) -> Result<usize> {
        let mut stale: Vec<Vec<u8>> = Vec::new();
        {
            let mut statement = self
                .connection
                .prepare("SELECT path_key FROM hash_cache WHERE directory_id = ?1")?;
            let rows = statement.query_map([directory_id], |row| row.get::<_, Vec<u8>>(0))?;
            for row in rows {
                let key = row?;
                if !keep.contains(&key) {
                    stale.push(key);
                }
            }
        }
        if stale.is_empty() {
            return Ok(0);
        }

        let tx = self.connection.transaction()?;
        {
            let mut statement =
                tx.prepare("DELETE FROM hash_cache WHERE directory_id = ?1 AND path_key = ?2")?;
            for key in &stale {
                statement.execute(params![directory_id, key])?;
            }
        }
        tx.commit()?;
        Ok(stale.len())
    }

    /// 清空某映射的全部缓存（强制重哈希 / 结构不兼容时）。
    pub fn hash_cache_clear(&mut self, directory_id: i64) -> Result<usize> {
        Ok(self.connection.execute(
            "DELETE FROM hash_cache WHERE directory_id = ?1",
            [directory_id],
        )?)
    }
}

/// 写入 / 更新一条哈希缓存行。
///
/// 拉取落盘与扫描写回共用同一实现：缓存行必须与磁盘上的 `(size, mtime_ns, hash)`
/// 三者一致，否则下一轮扫描会把已经一致的内容误判成变化。
pub(crate) fn upsert_hash_cache(
    connection: &rusqlite::Connection,
    directory_id: i64,
    path_key: &[u8],
    size: u64,
    mtime_ns: i64,
    hash: Digest,
    now_ms: i64,
) -> Result<()> {
    connection.execute(
        "INSERT INTO hash_cache (directory_id, path_key, size, mtime_ns, hash, hashed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (directory_id, path_key) DO UPDATE SET
             size = excluded.size,
             mtime_ns = excluded.mtime_ns,
             hash = excluded.hash,
             hashed_at = excluded.hashed_at",
        params![
            directory_id,
            path_key,
            i64::try_from(size).map_err(|_| size_out_of_range())?,
            mtime_ns,
            hash.as_bytes().to_vec(),
            now_ms,
        ],
    )?;
    Ok(())
}

fn map_entry(row: &Row<'_>) -> rusqlite::Result<HashCacheEntry> {
    let size: i64 = row.get(0)?;
    let mtime_ns: i64 = row.get(1)?;
    let bytes: Vec<u8> = row.get(2)?;
    Ok(HashCacheEntry {
        size: u64::try_from(size).map_err(|_| corrupt("size", "不能为负数"))?,
        mtime_ns,
        hash: Digest::try_from(bytes.as_slice())
            .map_err(|error| corrupt("hash", error.to_string()))?,
    })
}

fn size_out_of_range() -> StoreError {
    StoreError::InvalidMappingField {
        field: "hash_cache.size",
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
    use localsync_proto::{DeviceId, MappingId, SyncMode};

    use crate::{NewDevice, TrustState};

    fn store() -> (Store, i64) {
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
        (store, mapping.local_directory_id.unwrap())
    }

    #[test]
    fn put_get_roundtrip() {
        let (mut store, directory) = store();
        let entry = HashCacheEntry {
            size: 42,
            mtime_ns: 123,
            hash: Digest::from_bytes([9; 32]),
        };
        store
            .hash_cache_put_batch(directory, &[(b"a/b".to_vec(), entry)], 5)
            .unwrap();
        assert_eq!(
            store.hash_cache_get(directory, b"a/b").unwrap(),
            Some(entry)
        );
        assert!(store.hash_cache_get(directory, b"a/c").unwrap().is_none());
    }

    #[test]
    fn prune_removes_only_missing_keys() {
        let (mut store, directory) = store();
        let entry = HashCacheEntry {
            size: 1,
            mtime_ns: 0,
            hash: Digest::from_bytes([1; 32]),
        };
        store
            .hash_cache_put_batch(
                directory,
                &[(b"keep".to_vec(), entry), (b"drop".to_vec(), entry)],
                0,
            )
            .unwrap();
        let keep: HashSet<Vec<u8>> = [b"keep".to_vec()].into_iter().collect();
        assert_eq!(store.hash_cache_prune(directory, &keep).unwrap(), 1);
        assert!(store.hash_cache_get(directory, b"keep").unwrap().is_some());
        assert!(store.hash_cache_get(directory, b"drop").unwrap().is_none());
    }
}
