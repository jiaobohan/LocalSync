//! 可控时钟。

use std::sync::atomic::{AtomicI64, Ordering};

use localsync_engine::Clock;

/// 确定性时钟：默认停在 `2023-11-14T22:13:20Z`，可按毫秒推进。
#[derive(Debug)]
pub struct TestClock {
    now_ms: AtomicI64,
}

impl Default for TestClock {
    fn default() -> Self {
        Self::at(1_700_000_000_000)
    }
}

impl TestClock {
    /// 从指定 Unix 毫秒开始。
    #[must_use]
    pub fn at(now_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(now_ms),
        }
    }

    /// 当前值。
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    /// 推进（可为负，但不能越过 0 以下；仅供测试）。
    pub fn advance_ms(&self, delta: i64) -> i64 {
        self.now_ms.fetch_add(delta, Ordering::SeqCst) + delta
    }

    /// 直接设置。
    pub fn set_ms(&self, now_ms: i64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.now_ms()
    }
}
