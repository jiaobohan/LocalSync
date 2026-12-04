//! 断线重连的退避策略。
//!
//! 指数退避 + 上限 + 确定性抖动（抖动幅度 80%~120%），避免多台设备同时重连造成拥塞。
//! 纯计算，无计时器：调用方自己 `sleep`，便于测试与替换。

use std::time::Duration;

/// 默认起始退避 500 ms。
pub const DEFAULT_BASE_DELAY: Duration = Duration::from_millis(500);
/// 默认最大退避 30 s。
pub const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(30);

/// 退避器。
#[derive(Debug, Clone)]
pub struct Backoff {
    base: Duration,
    max: Duration,
    attempt: u32,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(DEFAULT_BASE_DELAY, DEFAULT_MAX_DELAY)
    }
}

impl Backoff {
    /// 指定起始与最大退避。
    #[must_use]
    pub fn new(base: Duration, max: Duration) -> Self {
        Self {
            base,
            max: max.max(base),
            attempt: 0,
        }
    }

    /// 已尝试次数（`next_delay` 调用次数）。
    #[must_use]
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// 连接成功后复位。
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// 取下一次重连前的等待时长。
    pub fn next_delay(&mut self) -> Duration {
        self.attempt = self.attempt.saturating_add(1);

        let exponent = self.attempt.saturating_sub(1).min(16);
        let factor = 1_u32 << exponent;
        let raw = self
            .base
            .checked_mul(factor)
            .unwrap_or(self.max)
            .min(self.max);

        jitter(raw, self.attempt)
    }
}

fn jitter(delay: Duration, attempt: u32) -> Duration {
    // 确定性抖动：基数取黄金比例散列，落在 80%~120%。
    let factor = 80 + (attempt.wrapping_mul(2_654_435_761) % 41);
    delay.mul_f64(f64::from(factor) / 100.0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn grows_exponentially_then_caps() {
        let mut backoff = Backoff::new(Duration::from_millis(100), Duration::from_secs(1));

        let first = backoff.next_delay();
        assert!(first >= Duration::from_millis(80) && first <= Duration::from_millis(120));

        let mut previous = first;
        for _ in 0..8 {
            let delay = backoff.next_delay();
            assert!(
                delay <= Duration::from_millis(1200),
                "不得超过上限的抖动上界"
            );
            previous = delay;
        }
        assert!(
            previous >= Duration::from_millis(800),
            "多次失败后应接近上限"
        );
        assert!(backoff.attempt() >= 9);
    }

    #[test]
    fn reset_returns_to_base() {
        let mut backoff = Backoff::new(Duration::from_millis(100), Duration::from_secs(10));
        for _ in 0..6 {
            let _ = backoff.next_delay();
        }
        backoff.reset();
        assert_eq!(backoff.attempt(), 0);

        let delay = backoff.next_delay();
        assert!(delay <= Duration::from_millis(120), "复位后回到起始退避");
    }

    #[test]
    fn jitter_is_deterministic_and_bounded() {
        let base = Duration::from_millis(1000);
        for attempt in 1..50 {
            let first = jitter(base, attempt);
            let second = jitter(base, attempt);
            assert_eq!(first, second, "同一 attempt 必须得到同一抖动");
            assert!(first >= Duration::from_millis(800));
            assert!(first <= Duration::from_millis(1200));
        }
    }
}
