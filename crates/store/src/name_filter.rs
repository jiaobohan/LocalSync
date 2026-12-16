//! `name_filters` 表：全局同名文件过滤规则。
//!
//! 规格：`doc/Database.md` 第 11 表。与关系级 `ignore_rules` 不同，名称过滤属于
//! 本机全部同步：只按文件 / 目录名匹配，只影响本机计划与校验，不进入清单、
//! 不跨设备同步、不改变协议消息。`name_key` 是平台归一化后的单段名键（用于
//! 大小写 / 尾随点空格折叠匹配），`name` 是界面展示与回传命令的原始名称。

use rusqlite::{OptionalExtension, params};

use crate::{Result, Store, StoreError};

/// 本机允许的名称过滤条数上限。
pub const MAX_NAME_FILTERS: usize = 256;

/// 一条全局名称过滤规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameFilterRecord {
    /// 平台归一化后的单段名称键（匹配用）。
    pub name_key: Vec<u8>,
    /// 本机展示名（原始 UTF-8 文件名）。
    pub name: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
}

impl Store {
    /// 读取全部名称过滤规则，按 `name_key` 排序。
    pub fn name_filters(&self) -> Result<Vec<NameFilterRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT name_key, name, created_at
               FROM name_filters
              ORDER BY name_key ASC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(NameFilterRecord {
                name_key: row.get(0)?,
                name: row.get(1)?,
                created_at: row.get(2)?,
            })
        })?;
        let mut filters = Vec::new();
        for row in rows {
            filters.push(row?);
        }
        Ok(filters)
    }

    /// 新增一条名称过滤规则；同名键已存在时保持原行不变。
    ///
    /// 返回是否真的插入了新行。调用方负责校验名称可规范化并限制条数上限。
    pub fn add_name_filter(&mut self, name_key: &[u8], name: &str, now_ms: i64) -> Result<bool> {
        validate_filter(name_key, name)?;
        if self.has_name_filter(name_key)? {
            return Ok(false);
        }
        let count: i64 =
            self.connection
                .query_row("SELECT COUNT(*) FROM name_filters", [], |row| row.get(0))?;
        let limit = i64::try_from(MAX_NAME_FILTERS).unwrap_or(i64::MAX);
        if count >= limit {
            return Err(StoreError::InvalidMappingField {
                field: "name_filters",
                detail: format!("名称过滤数达到上限 {MAX_NAME_FILTERS}"),
            });
        }
        let inserted = self.connection.execute(
            "INSERT INTO name_filters (name_key, name, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(name_key) DO NOTHING",
            params![name_key, name, now_ms],
        )?;
        Ok(inserted > 0)
    }

    /// 删除一条名称过滤规则；返回是否删除了行。
    pub fn remove_name_filter(&mut self, name_key: &[u8]) -> Result<bool> {
        let removed = self
            .connection
            .execute("DELETE FROM name_filters WHERE name_key = ?1", [name_key])?;
        Ok(removed > 0)
    }

    /// 是否已有某个名称键的过滤规则。
    pub fn has_name_filter(&self, name_key: &[u8]) -> Result<bool> {
        let found: Option<i64> = self
            .connection
            .query_row(
                "SELECT 1 FROM name_filters WHERE name_key = ?1",
                [name_key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }
}

fn validate_filter(name_key: &[u8], name: &str) -> Result<()> {
    if name_key.is_empty() {
        return Err(StoreError::InvalidMappingField {
            field: "name_filters.name_key",
            detail: "不能为空".to_owned(),
        });
    }
    if name.is_empty() || name.len() > 255 {
        return Err(StoreError::InvalidMappingField {
            field: "name_filters.name",
            detail: "长度必须在 1..=255 字节".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn filters_round_trip_are_sorted_and_idempotent() {
        let mut store = Store::open_in_memory().unwrap();
        assert!(store.name_filters().unwrap().is_empty());

        assert!(
            store
                .add_name_filter(b"thumbs.db", "Thumbs.db", 10)
                .unwrap()
        );
        assert!(store.add_name_filter(b"a.tmp", "a.tmp", 20).unwrap());
        assert!(
            !store
                .add_name_filter(b"thumbs.db", "THUMBS.DB", 30)
                .unwrap(),
            "同一归一化键重复添加不得产生第二行"
        );
        let filters = store.name_filters().unwrap();
        assert_eq!(filters.len(), 2);
        assert_eq!(filters[0].name_key, b"a.tmp");
        assert_eq!(filters[0].name, "a.tmp");
        assert_eq!(filters[1].name_key, b"thumbs.db");
        assert_eq!(filters[1].name, "Thumbs.db");
        assert_eq!(filters[1].created_at, 10, "重复添加不覆盖创建时间");

        assert!(store.has_name_filter(b"thumbs.db").unwrap());
        assert!(store.remove_name_filter(b"thumbs.db").unwrap());
        assert!(!store.remove_name_filter(b"thumbs.db").unwrap());
        assert!(!store.has_name_filter(b"thumbs.db").unwrap());
        assert_eq!(store.name_filters().unwrap().len(), 1);
    }

    #[test]
    fn invalid_filters_are_rejected_and_limit_is_enforced() {
        let mut store = Store::open_in_memory().unwrap();
        for (key, name) in [(b"".as_slice(), "a"), (b"a", "")] {
            match store.add_name_filter(key, name, 0) {
                Err(StoreError::InvalidMappingField { field, .. }) => {
                    assert!(field.starts_with("name_filters"));
                }
                other => panic!("期望拒绝非法过滤规则，实际 {other:?}"),
            }
        }
        assert!(
            store.add_name_filter(b"a", &"x".repeat(256), 0).is_err(),
            "名称超过单段上限应拒绝"
        );

        for index in 0..MAX_NAME_FILTERS {
            let key = format!("f{index}");
            store.add_name_filter(key.as_bytes(), &key, 0).unwrap();
        }
        assert!(matches!(
            store.add_name_filter(b"overflow", "overflow", 0),
            Err(StoreError::InvalidMappingField {
                field: "name_filters",
                ..
            })
        ));
    }
}
