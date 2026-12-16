//! 持久化层：SQLite schema、迁移、信任库、映射 / 授权、清单暂存、哈希缓存、基线与回收站索引。
//!
//! 规格：`doc/Database.md`。本 crate 只做"存取"与事务边界，不做业务判定：
//! 会话状态归 `engine`，哈希归 `fs`，路径归一化键由 `proto::path` 生成后原样存取。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod cache;
mod devices;
mod ignore;
mod log;
mod mappings;
mod name_filter;
mod reset;
mod schema;
mod settings;
mod share_exclusion;
mod stage;
mod state;
mod trash;

pub use cache::HashCacheEntry;
pub use devices::{DeviceRecord, NewDevice, TrustState};
pub use ignore::{IgnoreRuleRecord, MAX_IGNORE_RULES};
pub use log::{SyncLogId, SyncLogRecord, SyncStatus};
pub use mappings::{DirectoryRecord, ListingChange, MappingOrigin, MappingRecord, ShareRecord};
pub use name_filter::{MAX_NAME_FILTERS, NameFilterRecord};
pub use schema::SCHEMA_VERSION;
pub use share_exclusion::{MAX_SHARE_EXCLUSIONS, ShareExclusionRecord};
pub use stage::{ManifestStage, StageError};
pub use state::{BaselineRecord, BaselineStatus};
pub use trash::{NewTrashEntry, TRASH_RETENTION_MS, TrashDirectory, TrashEntry};

use std::path::Path;

use rusqlite::Connection;

/// 持久化层错误。
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("SQLite 错误：{0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("数据库 schema 版本 {found} 高于本程序支持的 {supported}，请升级程序")]
    SchemaTooNew { found: u32, supported: u32 },

    #[error("设备不存在：{device_id}")]
    UnknownDevice { device_id: String },

    #[error("映射不存在：{mapping_id}")]
    MappingNotFound { mapping_id: String },

    #[error("映射已存在：{mapping_id}")]
    MappingExists { mapping_id: String },

    #[error("映射状态非法（{mapping_id}）：{detail}")]
    InvalidMappingState { mapping_id: String, detail: String },

    #[error("共享目录不存在：{share_id}")]
    ShareNotFound { share_id: i64 },

    #[error("共享目录已存在：{share_id}")]
    ShareExists { share_id: i64 },

    #[error("目录不存在：{directory_id}")]
    DirectoryNotFound { directory_id: i64 },

    #[error("目录 {directory_id} 不能移除：{detail}")]
    DirectoryNotRemovable { directory_id: i64, detail: String },

    #[error("数据库迁移失败：{detail}")]
    MigrationFailed { detail: String },

    #[error("共享目录字段 `{field}` 非法：{detail}")]
    InvalidShareField { field: &'static str, detail: String },

    #[error("对端 {peer_device_id} 的映射数超过上限 {max}")]
    TooManyMappings { peer_device_id: String, max: usize },

    #[error("本地目录已被映射 {mapping_id} 使用")]
    MappingRootConflict { mapping_id: String },

    #[error("映射列表非法：{detail}")]
    InvalidListing { detail: String },

    #[error("清单暂存错误：{0}")]
    Stage(#[from] StageError),

    #[error("同步记录不存在或已结束：{log_id}")]
    UnknownSyncLog { log_id: i64 },

    #[error("协议值非法：{0}")]
    Proto(#[from] localsync_proto::ProtoError),

    #[error("字段 `{field}` 非法：{detail}")]
    InvalidDeviceField { field: &'static str, detail: String },

    #[error("映射字段 `{field}` 非法：{detail}")]
    InvalidMappingField { field: &'static str, detail: String },

    #[error("数据库行损坏：列 `{column}`，{detail}")]
    CorruptRow {
        column: &'static str,
        detail: String,
    },
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// 数据库句柄。每个进程一个，`engine` 内部串行使用（SQLite 连接不是 `Sync`）。
#[derive(Debug)]
pub struct Store {
    connection: Connection,
}

impl Store {
    /// 打开（或创建）文件数据库，应用 PRAGMA 并执行迁移。
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let connection = Connection::open(path)?;
        Self::init(connection)
    }

    /// 内存数据库，供测试与临时会话使用。
    pub fn open_in_memory() -> Result<Self> {
        let connection = Connection::open_in_memory()?;
        Self::init(connection)
    }

    fn init(connection: Connection) -> Result<Self> {
        schema::apply_pragmas(&connection)?;
        schema::migrate(&connection)?;
        Ok(Self { connection })
    }

    /// 当前 schema 版本。
    pub fn schema_version(&self) -> Result<u32> {
        Ok(self
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))?)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn open_in_memory_is_migrated() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn reopening_a_file_database_is_idempotent() {
        let dir = std::env::temp_dir().join(format!(
            "localsync-store-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("localsync.db");

        {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        }
        {
            // 第二次打开不得重建表，也不得复制数据。
            let store = Store::open(&path).unwrap();
            assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
