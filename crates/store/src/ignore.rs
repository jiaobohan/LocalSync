//! `ignore_rules` 表：关系级忽略规则。
//!
//! 规格：`doc/Database.md` 第 10 表。规则属于**本机的一条关系**，只影响本机
//! 生成计划与同步后校验：不进入清单、不跨设备同步、不改变协议消息。
//!
//! `path` 是本机平台编码的展示路径（用于界面还原），`path_key` 是协议归一化键
//! （用于分段前缀匹配）。两列都由调用方派生，`store` 只做存取与唯一性约束。

use localsync_proto::MappingId;
use rusqlite::{OptionalExtension, params};

use crate::{Result, Store, StoreError};

/// 单条关系允许的忽略规则上限。
pub const MAX_IGNORE_RULES: usize = 4096;

/// 一条忽略规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoreRuleRecord {
    /// 协议归一化键。
    pub path_key: Vec<u8>,
    /// 本机平台编码的相对路径（展示用）。
    pub path: Vec<u8>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
}

impl Store {
    /// 读取一条关系的全部忽略规则，按 `path_key` 排序。
    pub fn ignore_rules(&self, mapping_id: MappingId) -> Result<Vec<IgnoreRuleRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT path_key, path, created_at
               FROM ignore_rules
              WHERE mapping_id = ?1
              ORDER BY path_key ASC",
        )?;
        let rows = statement.query_map([mapping_id.as_bytes().to_vec()], |row| {
            Ok(IgnoreRuleRecord {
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

    /// 新增一条忽略规则；已存在同一个键时保持原行不变。
    ///
    /// 返回是否真的插入了新行。调用方负责校验路径非空与条数上限。
    pub fn add_ignore_rule(
        &mut self,
        mapping_id: MappingId,
        path_key: &[u8],
        path: &[u8],
        now_ms: i64,
    ) -> Result<bool> {
        validate_rule(path_key, path)?;
        if self.mapping(mapping_id)?.is_none() {
            return Err(StoreError::MappingNotFound {
                mapping_id: mapping_id.to_hex(),
            });
        }
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM ignore_rules WHERE mapping_id = ?1",
            [mapping_id.as_bytes().to_vec()],
            |row| row.get(0),
        )?;
        let limit = i64::try_from(MAX_IGNORE_RULES).unwrap_or(i64::MAX);
        if count >= limit {
            return Err(StoreError::InvalidMappingField {
                field: "ignore_rules",
                detail: format!("规则数达到上限 {MAX_IGNORE_RULES}"),
            });
        }
        let inserted = self.connection.execute(
            "INSERT INTO ignore_rules (mapping_id, path_key, path, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(mapping_id, path_key) DO NOTHING",
            params![mapping_id.as_bytes().to_vec(), path_key, path, now_ms],
        )?;
        Ok(inserted > 0)
    }

    /// 删除一条忽略规则；返回是否删除了行。
    pub fn remove_ignore_rule(&mut self, mapping_id: MappingId, path_key: &[u8]) -> Result<bool> {
        let removed = self.connection.execute(
            "DELETE FROM ignore_rules WHERE mapping_id = ?1 AND path_key = ?2",
            params![mapping_id.as_bytes().to_vec(), path_key],
        )?;
        Ok(removed > 0)
    }

    /// 该关系是否已有某个键的规则。
    pub fn has_ignore_rule(&self, mapping_id: MappingId, path_key: &[u8]) -> Result<bool> {
        let found: Option<i64> = self
            .connection
            .query_row(
                "SELECT 1 FROM ignore_rules WHERE mapping_id = ?1 AND path_key = ?2",
                params![mapping_id.as_bytes().to_vec(), path_key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }
}

fn validate_rule(path_key: &[u8], path: &[u8]) -> Result<()> {
    if path_key.is_empty() {
        return Err(StoreError::InvalidMappingField {
            field: "ignore_rules.path_key",
            detail: "不能为空".to_owned(),
        });
    }
    if path.is_empty() {
        return Err(StoreError::InvalidMappingField {
            field: "ignore_rules.path",
            detail: "不能为空".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn seeded_store() -> (Store, MappingId) {
        let store = Store::open_in_memory().unwrap();
        let mapping_id = MappingId::from_bytes([0x11; 16]);
        store
            .connection
            .execute(
                "INSERT INTO devices (device_id, public_key, created_at) VALUES (?1, ?2, 0)",
                params![vec![1_u8; 32], vec![2_u8; 44]],
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO directories (peer_device_id, mapping_id, created_at, updated_at)
                 VALUES (?1, ?2, 0, 0)",
                params![vec![1_u8; 32], mapping_id.as_bytes().to_vec()],
            )
            .unwrap();
        let directory_id = store.connection.last_insert_rowid();
        store
            .connection
            .execute(
                "INSERT INTO mappings
                     (mapping_id, peer_device_id, source_directory_id, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 0, 0)",
                params![mapping_id.as_bytes().to_vec(), vec![1_u8; 32], directory_id],
            )
            .unwrap();
        (store, mapping_id)
    }

    #[test]
    fn rules_round_trip_and_are_idempotent() {
        let (mut store, mapping_id) = seeded_store();
        assert!(store.ignore_rules(mapping_id).unwrap().is_empty());

        assert!(
            store
                .add_ignore_rule(mapping_id, b"cache", b"cache", 10)
                .unwrap()
        );
        assert!(
            !store
                .add_ignore_rule(mapping_id, b"cache", b"cache", 20)
                .unwrap(),
            "同一个键重复添加不得产生第二行"
        );
        let rules = store.ignore_rules(mapping_id).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].path_key, b"cache");
        assert_eq!(rules[0].path, b"cache");
        assert_eq!(rules[0].created_at, 10, "重复添加不覆盖创建时间");

        assert!(store.has_ignore_rule(mapping_id, b"cache").unwrap());
        assert!(store.remove_ignore_rule(mapping_id, b"cache").unwrap());
        assert!(!store.remove_ignore_rule(mapping_id, b"cache").unwrap());
        assert!(store.ignore_rules(mapping_id).unwrap().is_empty());
    }

    #[test]
    fn rules_are_scoped_to_the_mapping_and_cascade_on_delete() {
        let (mut store, mapping_id) = seeded_store();
        store.add_ignore_rule(mapping_id, b"a", b"a", 1).unwrap();
        store.add_ignore_rule(mapping_id, b"b", b"b", 2).unwrap();
        let rules = store.ignore_rules(mapping_id).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].path_key, b"a", "按 path_key 稳定排序");
        assert_eq!(rules[1].path_key, b"b");

        store
            .connection
            .execute(
                "DELETE FROM mappings WHERE mapping_id = ?1",
                [mapping_id.as_bytes().to_vec()],
            )
            .unwrap();
        assert!(
            store.ignore_rules(mapping_id).unwrap().is_empty(),
            "删除关系必须级联清理规则"
        );
    }

    #[test]
    fn empty_paths_are_rejected_and_unknown_mapping_is_reported() {
        let (mut store, _) = seeded_store();
        let mapping_id = MappingId::from_bytes([0x11; 16]);
        for (key, path) in [(b"".as_slice(), b"a".as_slice()), (b"a", b"")] {
            match store.add_ignore_rule(mapping_id, key, path, 0) {
                Err(StoreError::InvalidMappingField { field, .. }) => {
                    assert!(field.starts_with("ignore_rules"));
                }
                other => panic!("期望拒绝空路径，实际 {other:?}"),
            }
        }

        let unknown = MappingId::from_bytes([0x22; 16]);
        match store.add_ignore_rule(unknown, b"a", b"a", 0) {
            Err(StoreError::MappingNotFound { .. }) => {}
            other => panic!("期望 MappingNotFound，实际 {other:?}"),
        }
    }
}
