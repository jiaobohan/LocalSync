//! 引擎故障 / 崩溃注入点。
//!
//! 生产默认使用 [`NoHooks`]（空操作）。测试夹具注入实现，在**持久化边界**
//! 返回错误，模拟该边界上的进程崩溃；返回错误后调用方按普通失败路径退出，
//! 磁盘与数据库保留注入点当时的真实状态，下一轮同步必须能自行修复。
//!
//! 注入点清单与每个点的预期残留状态见 `doc/Testing.md`「崩溃注入点」。
//! 新增注入点必须同步该表，并补上"崩溃后重跑可恢复"的测试。

use std::fmt;

use thiserror::Error;

/// 持久化边界上的故障注入点。
///
/// 变体只追加；名字用于测试日志与断言，不进入协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookPoint {
    /// 扫描完成后、写哈希缓存前。
    ScanBeforeHashPersist,
    /// 哈希缓存写完后、推进代数前。
    ScanBeforeGeneration,
    /// 代数与摘要落库后、发布内存快照前。
    ScanBeforePublish,
    /// 接收完整清单后、写 `peer_generation` / `peer_digest` 前。
    ManifestBeforeStore,
    /// 清单块发送前。
    ManifestBeforeChunk,
    /// 清单结束帧发送前。
    ManifestBeforeEnd,
    /// 文件数据收完后、校验并原子替换前。
    FileBeforeFinalize,
    /// 原子替换完成后、写基线前。
    FileAfterReplace,
    /// 文件移入回收站后、写回收站索引前。
    TrashAfterMove,
    /// 同步执行完成后、一致性校验前。
    SyncBeforeVerify,
}

impl HookPoint {
    /// 稳定名称（日志 / 断言用）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ScanBeforeHashPersist => "scan.before_hash_persist",
            Self::ScanBeforeGeneration => "scan.before_generation",
            Self::ScanBeforePublish => "scan.before_publish",
            Self::ManifestBeforeStore => "manifest.before_store",
            Self::ManifestBeforeChunk => "manifest.before_chunk",
            Self::ManifestBeforeEnd => "manifest.before_end",
            Self::FileBeforeFinalize => "file.before_finalize",
            Self::FileAfterReplace => "file.after_replace",
            Self::TrashAfterMove => "trash.after_move",
            Self::SyncBeforeVerify => "sync.before_verify",
        }
    }
}

impl fmt::Display for HookPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 注入的故障。引擎把它转成普通错误返回，保留注入点当时的持久化状态。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("注入故障 @ {point}：{detail}")]
pub struct HookError {
    /// 注入点。
    pub point: HookPoint,
    /// 说明（测试用）。
    pub detail: String,
}

impl HookError {
    /// 构造。
    #[must_use]
    pub fn new(point: HookPoint, detail: impl Into<String>) -> Self {
        Self {
            point,
            detail: detail.into(),
        }
    }
}

/// 故障注入钩子。默认实现不做任何事。
pub trait EngineHooks: fmt::Debug + Send + Sync {
    /// 到达注入点。返回 `Err` 即中止当前操作。
    fn hit(&self, point: HookPoint) -> Result<(), HookError>;
}

/// 空钩子：生产默认。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

impl EngineHooks for NoHooks {
    #[inline]
    fn hit(&self, _point: HookPoint) -> Result<(), HookError> {
        Ok(())
    }
}
