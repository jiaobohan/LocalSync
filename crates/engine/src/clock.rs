//! 引擎时钟。
//!
//! 生产代码默认用 [`SystemClock`]；测试夹具注入 [`TestClock`]（在
//! `localsync-testkit`）以获得确定性时间戳。时钟只影响**记录型时间字段**
//! （`created_at` / `synced_at` / `deleted_at` / 回收站过期判定），不参与内容一致性
//! 判定——内容是否相同始终由哈希裁决（`AGENTS.md` 第 4 节）。
//!
//! 规格：`doc/Testing.md`「可控时钟」。

use std::{
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

/// 引擎时间源（Unix 毫秒）。
pub trait Clock: fmt::Debug + Send + Sync {
    /// 当前 Unix 毫秒。
    fn now_ms(&self) -> i64;
}

/// 系统时钟：生产默认实现。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
            Err(_) => 0,
        }
    }
}

/// 共享时钟句柄。
pub type SharedClock = Arc<dyn Clock>;

/// 创建系统时钟句柄。
#[must_use]
pub fn system_clock() -> SharedClock {
    Arc::new(SystemClock)
}
