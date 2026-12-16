//! 应用数据清理：清空全部持久化表，保留 schema 与迁移版本。
//!
//! 规格：`doc/Database.md` 第三节「事务边界」。这里只做本机状态的删除，
//! 不触碰磁盘目录；回收站副本由 `engine` 在调用前按清空规则删除。

use rusqlite::Transaction;

use crate::{Result, Store};

impl Store {
    /// 清空全部应用数据（设备、目录、映射、授权、缓存、基线、日志、回收站、
    /// 忽略规则与设置），并重置自增序列；schema 版本与表结构保持不变。
    pub fn clear_app_data(&mut self) -> Result<()> {
        let tx = self.connection.transaction()?;
        clear_tables(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

fn clear_tables(tx: &Transaction<'_>) -> Result<()> {
    // 外键开启：先删引用方，再删被引用方；sqlite_sequence 一并归零，
    // 让清理后的目录 / 回收站 ID 从初始值重新分配。
    tx.execute_batch(
        "DELETE FROM sync_log;
         DELETE FROM ignore_rules;
         DELETE FROM share_exclusions;
         DELETE FROM name_filters;
         DELETE FROM sync_state;
         DELETE FROM mappings;
         DELETE FROM grants;
         DELETE FROM trash_index;
         DELETE FROM hash_cache;
         DELETE FROM directories;
         DELETE FROM devices;
         DELETE FROM settings;
         DELETE FROM sqlite_sequence;",
    )?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{BaselineRecord, BaselineStatus, NewDevice, SCHEMA_VERSION, Store, TrustState};
    use localsync_proto::{DeviceId, Digest, MappingId, SyncMode};

    fn table_counts(store: &Store) -> Vec<(String, i64)> {
        let mut statement = store
            .connection
            .prepare(
                "SELECT name FROM sqlite_master
                  WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                  ORDER BY name",
            )
            .unwrap();
        let names: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        names
            .into_iter()
            .map(|name| {
                let count: i64 = store
                    .connection
                    .query_row(&format!("SELECT COUNT(*) FROM \"{name}\""), [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                (name, count)
            })
            .collect()
    }

    fn populate(store: &mut Store) {
        let peer = DeviceId::from_bytes([0x0a; 32]);
        let mapping = MappingId::from_bytes([0x0b; 16]);
        store
            .upsert_device(&NewDevice {
                device_id: peer,
                public_key: vec![1; 44],
                display_name: "peer".to_owned(),
                trust_state: TrustState::Trusted,
                now_ms: 1,
            })
            .unwrap();
        let directory = store.add_local_directory(b"/tmp/root", "docs", 1).unwrap();
        store.set_device_name("改名").unwrap();
        store
            .connection
            .execute(
                "INSERT INTO hash_cache
                     (directory_id, path_key, size, mtime_ns, hash, hashed_at)
                 VALUES (?1, ?2, 1, 1, ?3, 1)",
                rusqlite::params![directory.directory_id, b"a", [9_u8; 32].to_vec()],
            )
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO trash_index
                     (directory_id, original_path, path_key, kind, trash_path, deleted_at, expires_at)
                 VALUES (?1, ?2, ?3, 0, ?4, 1, 2)",
                rusqlite::params![directory.directory_id, b"b", b"b", b".localsync/trash/1/b"],
            )
            .unwrap();
        // 建一条本端关系，连带授权、基线、同步日志、忽略规则。
        store
            .create_mapping(mapping, peer, b"/tmp/root", SyncMode::Loose, 1)
            .unwrap();
        store
            .put_baseline(
                mapping,
                b"a",
                &BaselineRecord {
                    size: 1,
                    mtime_ns: 1,
                    hash: Digest::from_bytes([7; 32]),
                    synced_at: 1,
                    status: BaselineStatus::Synced,
                    pending_since: None,
                },
            )
            .unwrap();
        store.add_ignore_rule(mapping, b"a", b"a", 1).unwrap();
        store.add_name_filter(b"thumbs.db", "Thumbs.db", 1).unwrap();
        store
            .add_share_exclusion(directory.directory_id, b"secret", b"secret", 1)
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO sync_log
                     (mapping_id, session_id, peer_device_id, mode, started_at)
                 VALUES (?1, ?2, ?3, 0, 1)",
                rusqlite::params![
                    mapping.as_bytes().to_vec(),
                    [5_u8; 16].to_vec(),
                    peer.as_bytes().to_vec()
                ],
            )
            .unwrap();
    }

    #[test]
    fn clear_app_data_empties_every_table_and_resets_ids() {
        let mut store = Store::open_in_memory().unwrap();
        populate(&mut store);
        let before = table_counts(&store);
        assert!(
            before.iter().all(|(_, count)| *count > 0),
            "测试准备必须覆盖全部业务表：{before:?}"
        );

        store.clear_app_data().unwrap();

        for (table, count) in table_counts(&store) {
            assert_eq!(count, 0, "清理后表 {table} 仍残留 {count} 行");
        }
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(store.device_name().unwrap(), None);

        // 清理后可以重新开始：目录 ID 从 1 重新分配。
        let fresh = store
            .add_local_directory(b"/tmp/again", "again", 2)
            .unwrap();
        assert_eq!(fresh.directory_id, 1);
    }
}
