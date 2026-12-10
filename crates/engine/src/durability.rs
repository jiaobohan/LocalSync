//! 拉取落盘的批量持久化。
//!
//! 规格：`doc/Design.md`「传输与执行」落盘顺序、`doc/Database.md` 三（拉取落盘事务）。
//!
//! 逐文件 `fsync` 是小文件场景里最大的一笔固定开销（实测 2000 × 32 KiB：每文件
//! 0.46 ms，占整轮 22%，关掉后整轮 +28%）。把持久化从关键路径上摘下来：
//!
//! - 原子替换与基线事务照旧：返回成功后内容已可见、差异分类已确定；
//! - `fsync` 交给阻塞线程池，与后续文件的传输 / 落盘重叠；
//! - **哈希缓存延后到 `fsync` 成功之后**写入。断电丢掉内容时缓存行不存在，
//!   下一轮扫描必然重算哈希并自行纠正，不会把坏内容按 `size + mtime` 命中成
//!   "已同步"；这一点是 `commit_pull` 不再写缓存的原因；
//! - 一轮同步在校验前 [`Durability::flush`]，因此"同步返回成功 ⇒ 本轮文件已落盘"。
//!
//! 中途失败时队列被直接丢弃：已提交的 `fsync` 任务由阻塞线程池收尾（只刷盘，
//! 不碰数据库），没写的哈希缓存留给下一轮重算。宁可多算一次哈希，也不把未落盘的
//! 内容标成已同步。

use std::{collections::HashMap, path::PathBuf};

use localsync_fs::{FsError, sync_replaced};
use localsync_store::{HashCacheEntry, Store};
use tokio::task::JoinHandle;

use crate::{EngineError, Result};

struct Pending {
    directory_id: i64,
    path_key: Vec<u8>,
    entry: HashCacheEntry,
    fsync: JoinHandle<std::result::Result<(), FsError>>,
}

/// 一轮同步内的批量持久化队列。
#[derive(Default)]
pub(crate) struct Durability {
    pending: Vec<Pending>,
}

impl Durability {
    /// 登记一个已原子替换的文件：后台线程负责 `fsync`，成功后才写哈希缓存。
    pub(crate) fn queue(
        &mut self,
        target: PathBuf,
        directory_id: i64,
        path_key: Vec<u8>,
        entry: HashCacheEntry,
    ) {
        let fsync = tokio::task::spawn_blocking(move || sync_replaced(&target));
        self.pending.push(Pending {
            directory_id,
            path_key,
            entry,
            fsync,
        });
    }

    /// 等待全部 `fsync` 完成，把成功的条目批量写入哈希缓存，返回第一个持久化错误。
    ///
    /// 失败的条目**不写缓存**（下一轮会重算并自行修复），但同批其它条目照常写入：
    /// 单文件刷盘失败不应让整轮已落盘的结果丢掉缓存。
    pub(crate) async fn flush(&mut self, store: &mut Store, now_ms: i64) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut failure: Option<EngineError> = None;
        let mut durable: HashMap<i64, Vec<(Vec<u8>, HashCacheEntry)>> = HashMap::new();
        for pending in self.pending.drain(..) {
            match pending.fsync.await {
                Ok(Ok(())) => durable
                    .entry(pending.directory_id)
                    .or_default()
                    .push((pending.path_key, pending.entry)),
                Ok(Err(error)) => {
                    failure.get_or_insert(EngineError::Fs(error));
                }
                Err(error) if error.is_cancelled() => {
                    // 运行时正在关闭：不写缓存，下一轮重算。
                }
                Err(error) => {
                    failure.get_or_insert(EngineError::TransferState {
                        detail: format!("持久化任务失败：{error}"),
                    });
                }
            }
        }
        for (directory_id, rows) in durable {
            store.hash_cache_put_batch(directory_id, &rows, now_ms)?;
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
