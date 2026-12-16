//! `share_exclusions` 表：本机目录对外共享时的排除规则。
//!
//! 规格：`doc/Database.md` 第 12 表。规则属于一个本机目录，决定该目录生成
//! 对外清单时剔除哪些文件 / 目录；与关系级 `ignore_rules` 不同，规则会改变
//! 对端看到的清单（剔除条目及其子树），但本机文件与目录扫描缓存不变。
//!
//! `path` 是本机平台编码的相对路径（用于界面展示），`path_key` 是协议归一化
//! 键（用于分段前缀匹配）。两列都由调用方派生，`store` 只做存取与唯一性约束。

use rusqlite::{OptionalExtension, params};

use crate::{Result, Store, StoreError};

/// 单个本机目录允许的共享排除规则上限。
pub const MAX_SHARE_EXCLUSIONS: usize = 4096;

/// 一条共享排除规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareExclusionRecord {
    /// 协议归一化键。
    pub path_key: Vec<u8>,
    /// 本机平台编码的相对路径（展示用）。
    pub path: Vec<u8>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
}

impl Store {
    /// 读取一个本机目录的全部共享排除规则，按 `path_key` 排序。
    pub fn share_exclusions(&self, directory_id: i64) -> Result<Vec<ShareExclusionRecord>> {
        self.require_local_directory(directory_id)?;
        let mut statement = self.connection.prepare(
            "SELECT path_key, path, created_at
               FROM share_exclusions
              WHERE directory_id = ?1
              ORDER BY path_key ASC",
        )?;
        let rows = statement.query_map([directory_id], |row| {
            Ok(ShareExclusionRecord {
                path_key: row.get(0)?,
                path: row.get(1)?,
                created_at: row.get(2)?,
            })
        })?;
        let mut rules = Vec::new();
        for row in rows {
            rules.push(row?);
        }
        Ok(rules)
    }

    /// 新增一条共享排除规则；已存在同一个键时保持原行不变。
    ///
    /// 返回是否真的插入了新行。调用方负责校验路径非空与条数上限。
    pub fn add_share_exclusion(
        &mut self,
        directory_id: i64,
        path_key: &[u8],
        path: &[u8],
        now_ms: i64,
    ) -> Result<bool> {
        validate_rule(path_key, path)?;
        self.require_local_directory(directory_id)?;
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM share_exclusions WHERE directory_id = ?1",
            [directory_id],
            |row| row.get(0),
        )?;
        let limit = i64::try_from(MAX_SHARE_EXCLUSIONS).unwrap_or(i64::MAX);
        if count >= limit {
            return Err(StoreError::InvalidMappingField {
                field: "share_exclusions",
                detail: format!("排除规则数达到上限 {MAX_SHARE_EXCLUSIONS}"),
            });
        }
        let inserted = self.connection.execute(
            "INSERT INTO share_exclusions (directory_id, path_key, path, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(directory_id, path_key) DO NOTHING",
            params![directory_id, path_key, path, now_ms],
        )?;
        Ok(inserted > 0)
    }

    /// 删除一条共享排除规则；返回是否删除了行。
    pub fn remove_share_exclusion(&mut self, directory_id: i64, path_key: &[u8]) -> Result<bool> {
        self.require_local_directory(directory_id)?;
        let removed = self.connection.execute(
            "DELETE FROM share_exclusions WHERE directory_id = ?1 AND path_key = ?2",
            params![directory_id, path_key],
        )?;
        Ok(removed > 0)
    }

    /// 该本机目录是否已有某个键的排除规则。
    pub fn has_share_exclusion(&self, directory_id: i64, path_key: &[u8]) -> Result<bool> {
        self.require_local_directory(directory_id)?;
        let found: Option<i64> = self
            .connection
            .query_row(
                "SELECT 1 FROM share_exclusions WHERE directory_id = ?1 AND path_key = ?2",
                params![directory_id, path_key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    fn require_local_directory(&self, directory_id: i64) -> Result<()> {
        let found: Option<Option<Vec<u8>>> = self
            .connection
            .query_row(
                "SELECT local_path FROM directories WHERE directory_id = ?1",
                [directory_id],
                |row| row.get(0),
            )
            .optional()?;
        match found {
            None => Err(StoreError::DirectoryNotFound { directory_id }),
            Some(None) => Err(StoreError::InvalidMappingField {
                field: "share_exclusions.directory_id",
                detail: "只能为本机目录设置共享排除".to_owned(),
            }),
            Some(Some(_)) => Ok(()),
        }
    }
}

fn validate_rule(path_key: &[u8], path: &[u8]) -> Result<()> {
    if path_key.is_empty() {
        return Err(StoreError::InvalidMappingField {
            field: "share_exclusions.path_key",
            detail: "不能为空".to_owned(),
        });
    }
    if path.is_empty() {
        return Err(StoreError::InvalidMappingField {
            field: "share_exclusions.path",
            detail: "不能为空".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::MappingId;

    fn seeded_store() -> (Store, i64) {
        let mut store = Store::open_in_memory().unwrap();
        let directory = store
            .add_local_directory(b"/tmp/share", "share", 0)
            .unwrap();
        (store, directory.directory_id)
    }

    #[test]
    fn rules_round_trip_and_are_idempotent() {
        let (mut store, directory_id) = seeded_store();
        assert!(store.share_exclusions(directory_id).unwrap().is_empty());

        assert!(
            store
                .add_share_exclusion(directory_id, b"cache", b"cache", 10)
                .unwrap()
        );
        assert!(
            !store
                .add_share_exclusion(directory_id, b"cache", b"cache", 20)
                .unwrap(),
            "同一个键重复添加不得产生第二行"
        );
        let rules = store.share_exclusions(directory_id).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].path_key, b"cache");
        assert_eq!(rules[0].path, b"cache");
        assert_eq!(rules[0].created_at, 10, "重复添加不覆盖创建时间");

        assert!(store.has_share_exclusion(directory_id, b"cache").unwrap());
        assert!(
            store
                .remove_share_exclusion(directory_id, b"cache")
                .unwrap()
        );
        assert!(
            !store
                .remove_share_exclusion(directory_id, b"cache")
                .unwrap()
        );
        assert!(store.share_exclusions(directory_id).unwrap().is_empty());
    }

    #[test]
    fn rules_are_scoped_to_directory_and_cascade_on_delete() {
        let (mut store, directory_id) = seeded_store();
        let other = store
            .add_local_directory(b"/tmp/other", "other", 0)
            .unwrap();
        store
            .add_share_exclusion(directory_id, b"a", b"a", 1)
            .unwrap();
        store
            .add_share_exclusion(directory_id, b"b", b"b", 2)
            .unwrap();
        store
            .add_share_exclusion(other.directory_id, b"a", b"a", 3)
            .unwrap();

        let rules = store.share_exclusions(directory_id).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].path_key, b"a", "按 path_key 稳定排序");
        assert_eq!(rules[1].path_key, b"b");
        assert_eq!(store.share_exclusions(other.directory_id).unwrap().len(), 1);

        store.remove_local_directory(directory_id, 10).unwrap();
        assert!(
            store.share_exclusions(directory_id).is_err(),
            "目录删除后其规则随外键级联清理"
        );
        let count: i64 = store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM share_exclusions WHERE directory_id = ?1",
                [directory_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "级联删除旧目录的规则");
        assert_eq!(store.share_exclusions(other.directory_id).unwrap().len(), 1);
    }

    #[test]
    fn empty_paths_and_remote_directories_are_rejected() {
        let (mut store, directory_id) = seeded_store();
        for (key, path) in [(b"".as_slice(), b"a".as_slice()), (b"a", b"")] {
            match store.add_share_exclusion(directory_id, key, path, 0) {
                Err(StoreError::InvalidMappingField { field, .. }) => {
                    assert!(field.starts_with("share_exclusions"));
                }
                other => panic!("期望拒绝空路径，实际 {other:?}"),
            }
        }

        // 远端目录不能设置本机共享排除。
        let peer = localsync_proto::DeviceId::from_bytes([1; 32]);
        store
            .connection
            .execute(
                "INSERT INTO devices (device_id, public_key, created_at) VALUES (?1, ?2, 0)",
                params![peer.as_bytes().to_vec(), vec![2_u8; 44]],
            )
            .unwrap();
        let mapping_id = MappingId::from_bytes([1; 16]);
        store
            .connection
            .execute(
                "INSERT INTO directories (peer_device_id, mapping_id, created_at, updated_at)
                 VALUES (?1, ?2, 0, 0)",
                params![peer.as_bytes().to_vec(), mapping_id.as_bytes().to_vec()],
            )
            .unwrap();
        let remote_id = store.connection.last_insert_rowid();
        match store.add_share_exclusion(remote_id, b"a", b"a", 0) {
            Err(StoreError::InvalidMappingField { field, .. }) => {
                assert_eq!(field, "share_exclusions.directory_id");
            }
            other => panic!("期望拒绝远端目录，实际 {other:?}"),
        }
    }
}
