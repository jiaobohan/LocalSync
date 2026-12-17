//! 本地清单来源：真实目录扫描的快照与哈希缓存适配。
//!
//! 规格：`doc/Roadmap.md` M4（`ManifestSource` 由 `fs` 扫描结果实现）、
//! `doc/Database.md` 第三节（扫描并更新缓存、代数推进）。
//!
//! 分工：
//!
//! - [`LocalManifestSource`] 只保存"最近一次扫描的快照"，是 `ManifestSource` 的实现；
//! - 扫描本身由 `engine` 编排（需要 `store` 的缓存与代数），见 `Engine::refresh_local`；
//! - [`StoreHashCache`] 把 `store::hash_cache` 适配成 `fs::HashCache`，不做判定。

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
};

use localsync_fs::{CachedHash, FsError, HashCache};
use localsync_proto::{Digest, ManifestEntry, PathKey};
use localsync_store::{MappingRecord, Store};

use crate::{ManifestHeader, ManifestSource, ManifestStream, manifest::SnapshotStream};

/// 一次扫描后发布的本地清单快照。
#[derive(Debug, Clone)]
pub struct LocalSnapshot {
    /// 本机目录节点。
    pub directory_id: i64,
    /// 推进后的代数。
    pub generation: u64,
    /// 对外发布清单的规范摘要（应用共享排除后）。
    pub digest: Digest,
    /// 本机完整扫描条目（按路径字节升序，已剔除碰撞键）；本机镜像计划使用。
    pub entries: Arc<Vec<ManifestEntry>>,
    /// 对外发布的清单条目（应用共享范围排除后）；清单服务与 `FileOpen` 查找使用。
    pub published_entries: Arc<Vec<ManifestEntry>>,
    /// 发布清单的归一化键 → 条目下标，服务端按 `FileOpen.path` 定位用。
    pub(crate) index: HashMap<PathKey, usize>,
    /// 发布清单的折叠碰撞键：同一键下有多条路径。清单保留这些条目（对端据此判碰撞），
    /// 但本机不能按歧义键提供文件：`FileOpen` 请求命中时直接拒绝。
    pub(crate) collision_keys: HashSet<PathKey>,
    /// 发布清单的文件总字节数。
    pub total_bytes: u64,
    /// 本机视图是否完整。
    pub complete: bool,
    /// 折叠碰撞键数。
    pub collisions: usize,
    /// 本轮写回缓存的条数。
    pub hashed: usize,
    /// 扫描问题数（符号链接、不可读项等）。
    pub issues: usize,
    /// 复用缓存条数。
    pub reused: u64,
    /// 重算哈希条数。
    pub computed: u64,
}

impl LocalSnapshot {
    /// 按归一化键查条目。
    ///
    /// 碰撞键返回 `None`：同一键下有多条路径，按键取任意一条都会把错误的文件
    /// 当作另一条路径的内容发出去。
    #[must_use]
    pub fn entry(&self, key: &PathKey) -> Option<&ManifestEntry> {
        if self.is_collided(key) {
            return None;
        }
        // `index` 是发布清单的位次：共享排除会改变条目数量与下标，
        // 必须回查 `published_entries`，否则会取到错位后的本机条目。
        self.index
            .get(key)
            .and_then(|position| self.published_entries.get(*position))
    }

    /// 该归一化键是否存在折叠碰撞。
    #[must_use]
    pub fn is_collided(&self, key: &PathKey) -> bool {
        self.collision_keys.contains(key)
    }

    /// 清单头。
    #[must_use]
    pub fn header(&self) -> ManifestHeader {
        ManifestHeader {
            generation: self.generation,
            digest: self.digest,
            entry_count: u64::try_from(self.published_entries.len()).unwrap_or(u64::MAX),
            total_bytes: self.total_bytes,
        }
    }
}

/// 本地快照仓库。线程安全：清单流可以在持有读锁的独立线程里消费。
#[derive(Debug, Default)]
pub struct LocalManifestSource {
    snapshots: RwLock<HashMap<i64, Arc<LocalSnapshot>>>,
}

impl LocalManifestSource {
    /// 空仓库。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 发布（替换）一份快照。
    pub fn publish(&self, snapshot: LocalSnapshot) {
        let directory_id = snapshot.directory_id;
        let mut snapshots = match self.snapshots.write() {
            Ok(snapshots) => snapshots,
            Err(poisoned) => poisoned.into_inner(),
        };
        snapshots.insert(directory_id, Arc::new(snapshot));
    }

    /// 取一份快照。
    #[must_use]
    pub fn snapshot(&self, directory_id: i64) -> Option<Arc<LocalSnapshot>> {
        let snapshots = match self.snapshots.read() {
            Ok(snapshots) => snapshots,
            Err(poisoned) => poisoned.into_inner(),
        };
        snapshots.get(&directory_id).cloned()
    }

    /// 丢弃一份快照（映射删除 / 授权撤销）。
    pub fn remove(&self, directory_id: i64) {
        let mut snapshots = match self.snapshots.write() {
            Ok(snapshots) => snapshots,
            Err(poisoned) => poisoned.into_inner(),
        };
        snapshots.remove(&directory_id);
    }

    /// 丢弃全部快照（清理应用数据）。
    pub fn clear(&self) {
        let mut snapshots = match self.snapshots.write() {
            Ok(snapshots) => snapshots,
            Err(poisoned) => poisoned.into_inner(),
        };
        snapshots.clear();
    }
}

impl ManifestSource for LocalManifestSource {
    fn header(&self, mapping: &MappingRecord) -> Option<ManifestHeader> {
        self.snapshot(mapping.local_directory_id?)
            .map(|snapshot| snapshot.header())
    }

    fn stream(&self, mapping: &MappingRecord) -> Option<Box<dyn ManifestStream + Send>> {
        let snapshot = self.snapshot(mapping.local_directory_id?)?;
        Some(Box::new(SnapshotStream::new(
            Arc::clone(&snapshot.published_entries),
            snapshot.header(),
        )))
    }
}

/// 把 `store` 的哈希缓存适配为 `fs::HashCache`。
///
/// 读失败返回 [`FsError::Cache`]：本轮扫描中止，而不是静默重算——重算虽然安全，
/// 但把数据库故障藏起来会让后续判定基于不完整状态。
#[derive(Debug)]
pub struct StoreHashCache<'a> {
    store: &'a Store,
    directory_id: i64,
}

impl<'a> StoreHashCache<'a> {
    /// 绑定到一个本机目录。
    #[must_use]
    pub fn new(store: &'a Store, directory_id: i64) -> Self {
        Self {
            store,
            directory_id,
        }
    }
}

impl HashCache for StoreHashCache<'_> {
    fn lookup(&self, key: &PathKey) -> Result<Option<CachedHash>, FsError> {
        let entry = self
            .store
            .hash_cache_get(self.directory_id, key.as_bytes())
            .map_err(|error| FsError::Cache {
                detail: error.to_string(),
            })?;
        Ok(entry.map(|entry| CachedHash {
            size: entry.size,
            mtime_ns: entry.mtime_ns,
            hash: entry.hash,
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{Digest, EntryKind, ManifestEntry, PathBytes, PathStyle};

    fn file(name: &str, seed: u8) -> ManifestEntry {
        ManifestEntry {
            path: PathBytes::from_utf8(name).unwrap(),
            kind: EntryKind::File,
            size: 1,
            mtime_ns: 0,
            hash: Some(Digest::from_bytes([seed; 32])),
            file_id: None,
        }
    }

    fn snapshot(entries: Vec<ManifestEntry>, collision_keys: HashSet<PathKey>) -> LocalSnapshot {
        let index = entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.path.key(PathStyle::Insensitive), position))
            .collect();
        let entries = Arc::new(entries);
        LocalSnapshot {
            directory_id: 1,
            generation: 1,
            digest: Digest::from_bytes([0; 32]),
            entries: Arc::clone(&entries),
            published_entries: entries,
            index,
            collision_keys,
            total_bytes: 0,
            complete: true,
            collisions: 1,
            hashed: 0,
            reused: 0,
            computed: 0,
            issues: 0,
        }
    }

    #[test]
    fn collided_keys_refuse_entry_lookup() {
        let upper = file("A.txt", 1);
        let key = upper.path.key(PathStyle::Insensitive);
        let dotted = file("A.txt.", 2);
        assert_eq!(key, dotted.path.key(PathStyle::Insensitive));

        let snapshot = snapshot(vec![upper, dotted], HashSet::from([key.clone()]));
        assert!(snapshot.is_collided(&key));
        assert!(
            snapshot.entry(&key).is_none(),
            "碰撞键不能按 key 取条目：无法确定该发哪一条"
        );
    }

    #[test]
    fn published_entry_lookup_skips_excluded_entries() {
        let excluded = file("a-secret.bin", 1);
        let keep = file("keep.txt", 2);
        let keep_key = keep.path.key(PathStyle::Insensitive);
        let excluded_key = excluded.path.key(PathStyle::Insensitive);
        let entries = vec![excluded, keep.clone()];
        let published = vec![keep];
        let index = published
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.path.key(PathStyle::Insensitive), position))
            .collect();
        let snapshot = LocalSnapshot {
            directory_id: 1,
            generation: 1,
            digest: Digest::from_bytes([0; 32]),
            entries: Arc::new(entries),
            published_entries: Arc::new(published),
            index,
            collision_keys: HashSet::new(),
            total_bytes: 1,
            complete: true,
            collisions: 0,
            hashed: 0,
            reused: 0,
            computed: 0,
            issues: 0,
        };
        assert!(
            snapshot.entry(&excluded_key).is_none(),
            "排除条目不在发布清单中"
        );
        assert_eq!(
            snapshot
                .entry(&keep_key)
                .map(|entry| entry.path.display_lossy()),
            Some("keep.txt".to_owned()),
            "发布清单下标只能定位发布条目，不能用同一序号回查完整条目"
        );
    }

    #[test]
    fn unique_keys_keep_entry_lookup() {
        let entry = file("a.txt", 1);
        let key = entry.path.key(PathStyle::Insensitive);
        let snapshot = snapshot(vec![entry], HashSet::new());
        assert!(!snapshot.is_collided(&key));
        assert_eq!(
            snapshot.entry(&key).map(|entry| entry.path.display_lossy()),
            Some("a.txt".to_owned())
        );
    }
}
