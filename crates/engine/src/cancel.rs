//! 执行阶段的协作式取消令牌。
//!
//! 取消**不是**丢弃 future：`execute_sync_with_cancel` 在文件 / 帧边界检查令牌，
//! 命中后沿现有错误路径返回 `EngineError::SyncCancelled`，由 `execute_sync`
//! 统一收尾（清空预取窗口、释放严格方向租约、跑完落盘屏障）。直接 drop 执行
//! future 会泄漏 `strict_leases` 里的方向租约，并让对端继续发送没人读取的
//! 文件流；两者都不是普通错误路径能收拾的状态。
//!
//! 语义与断线 / 杀进程保持一致（`doc/StateMachine.md`「失败与中断」）：
//! 已完成文件不回滚，当前文件保留临时前缀供续传，一致性校验跳过。

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// 协作式取消令牌；`clone` 共享同一个标记。
#[derive(Clone, Debug)]
pub struct CancelToken(Option<Arc<AtomicBool>>);

impl CancelToken {
    /// 新建可取消令牌。
    #[must_use]
    pub fn new() -> Self {
        Self(Some(Arc::new(AtomicBool::new(false))))
    }

    /// 永不取消：CLI 与只读调用方共用，避免每次调用分配。
    #[must_use]
    pub fn never() -> Self {
        Self(Option::None)
    }

    /// 请求取消；可重复调用。
    pub fn cancel(&self) {
        if let Some(flag) = &self.0 {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// 是否已请求取消。
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_cancel_flag() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!clone.is_cancelled());
        clone.cancel();
        assert!(token.is_cancelled());
    }

    #[test]
    fn never_token_stays_uncancelled() {
        let token = CancelToken::never();
        token.cancel();
        assert!(!token.is_cancelled());
    }
}
