//! 配对失败的限速与冷却。
//!
//! 状态只存在内存：配对是会话型动作，进程退出即清零。
//! 时间是外部传入的 [`Instant`]，测试不依赖真实时钟。

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use localsync_proto::DeviceId;

use crate::code::{PairingError, Result};

/// 默认允许的连续失败次数（达到即进入冷却）。
pub const DEFAULT_MAX_FAILURES: u32 = 5;
/// 默认首次冷却时长。
pub const DEFAULT_BASE_COOLDOWN: Duration = Duration::from_secs(30);
/// 默认冷却上限。
pub const DEFAULT_MAX_COOLDOWN: Duration = Duration::from_secs(15 * 60);
/// 冷却阶段上限，防止移位溢出（30s × 2^15 已远超上限，实际由 `max_cooldown` 封顶）。
const MAX_STAGE: u32 = 16;

/// 某个对端当前能否尝试配对。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateState {
    /// 可以尝试。
    Ready,
    /// 冷却中；剩余时间随每次触发递增。
    Cooling {
        /// 还需等待多久。
        remaining: Duration,
        /// 第几次进入冷却（从 1 开始），仅用于展示。
        stage: u32,
    },
}

impl GateState {
    /// 是否允许尝试。
    #[must_use]
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }

    /// 冷却剩余时间；可尝试时为 `None`。
    #[must_use]
    pub const fn remaining(self) -> Option<Duration> {
        match self {
            Self::Ready => None,
            Self::Cooling { remaining, .. } => Some(remaining),
        }
    }
}

/// 按设备维护的失败计数与冷却窗口。
///
/// 只有"收到错误短码"或"对端明确拒绝"才调用 [`Self::record_failure`]；
/// 配对成功后调用 [`Self::record_success`] 清零，避免历史失败影响下次配对。
#[derive(Debug)]
pub struct AttemptGate {
    max_failures: u32,
    base_cooldown: Duration,
    max_cooldown: Duration,
    entries: HashMap<DeviceId, Entry>,
}

#[derive(Debug)]
struct Entry {
    failures: u32,
    stage: u32,
    blocked_until: Option<Instant>,
}

impl AttemptGate {
    /// 自定义参数。`max_failures` 必须 ≥ 1，`base_cooldown` 必须 ≤ `max_cooldown`。
    pub fn new(max_failures: u32, base_cooldown: Duration, max_cooldown: Duration) -> Result<Self> {
        if max_failures == 0 {
            return Err(PairingError::GateConfig {
                detail: "max_failures 必须 ≥ 1",
            });
        }
        if base_cooldown.is_zero() {
            return Err(PairingError::GateConfig {
                detail: "base_cooldown 必须 > 0",
            });
        }
        if base_cooldown > max_cooldown {
            return Err(PairingError::GateConfig {
                detail: "base_cooldown 不得大于 max_cooldown",
            });
        }
        Ok(Self {
            max_failures,
            base_cooldown,
            max_cooldown,
            entries: HashMap::new(),
        })
    }

    /// 当前状态。冷却已过时返回 `Ready`，但不改动计数（由 [`Self::record_failure`] 惰性重置）。
    #[must_use]
    pub fn state(&self, peer: DeviceId, now: Instant) -> GateState {
        match self.entries.get(&peer) {
            Some(Entry {
                blocked_until: Some(until),
                stage,
                ..
            }) if *until > now => GateState::Cooling {
                remaining: until.duration_since(now),
                stage: *stage,
            },
            _ => GateState::Ready,
        }
    }

    /// 记录一次失败；达到阈值时进入冷却并返回冷却状态。
    pub fn record_failure(&mut self, peer: DeviceId, now: Instant) -> GateState {
        let entry = self.entries.entry(peer).or_insert_with(|| Entry {
            failures: 0,
            stage: 0,
            blocked_until: None,
        });

        // 冷却期内重复调用视为同一次失败，不叠加。
        if let Some(until) = entry.blocked_until {
            if until > now {
                return GateState::Cooling {
                    remaining: until.duration_since(now),
                    stage: entry.stage,
                };
            }
            entry.blocked_until = None;
            entry.failures = 0;
        }

        entry.failures = entry.failures.saturating_add(1);
        if entry.failures < self.max_failures {
            return GateState::Ready;
        }

        entry.failures = 0;
        entry.stage = entry.stage.saturating_add(1).min(MAX_STAGE);
        let factor = 1_u32 << (entry.stage - 1);
        let cooldown = self
            .base_cooldown
            .saturating_mul(factor)
            .min(self.max_cooldown);
        let until = now + cooldown;
        entry.blocked_until = Some(until);

        GateState::Cooling {
            remaining: cooldown,
            stage: entry.stage,
        }
    }

    /// 配对成功：清空该对端的失败与冷却记录。
    pub fn record_success(&mut self, peer: DeviceId) {
        self.entries.remove(&peer);
    }

    /// 当前跟踪的对端数量（诊断用）。
    #[must_use]
    pub fn tracked_peers(&self) -> usize {
        self.entries.len()
    }
}

impl Default for AttemptGate {
    fn default() -> Self {
        Self {
            max_failures: DEFAULT_MAX_FAILURES,
            base_cooldown: DEFAULT_BASE_COOLDOWN,
            max_cooldown: DEFAULT_MAX_COOLDOWN,
            entries: HashMap::new(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const PEER: DeviceId = DeviceId::from_bytes([0x42; 32]);
    const OTHER: DeviceId = DeviceId::from_bytes([0x43; 32]);

    fn gate() -> AttemptGate {
        AttemptGate::new(3, Duration::from_secs(10), Duration::from_secs(60)).unwrap()
    }

    #[test]
    fn allows_attempts_below_threshold() {
        let mut gate = gate();
        let now = Instant::now();

        for attempt in 0..2 {
            assert!(gate.state(PEER, now).is_ready(), "第 {attempt} 次应允许");
            assert_eq!(gate.record_failure(PEER, now), GateState::Ready);
        }
    }

    #[test]
    fn locks_out_after_threshold_and_expires() {
        let mut gate = gate();
        let now = Instant::now();

        for _ in 0..3 {
            gate.record_failure(PEER, now);
        }

        let locked = gate.state(PEER, now);
        assert_eq!(
            locked,
            GateState::Cooling {
                remaining: Duration::from_secs(10),
                stage: 1
            }
        );
        assert!(
            gate.state(PEER, now + Duration::from_secs(9))
                .remaining()
                .is_some()
        );
        assert!(gate.state(PEER, now + Duration::from_secs(10)).is_ready());

        // 冷却期内的重复失败不叠加：剩余时间只减不增，阶段不变。
        let repeated = gate.record_failure(PEER, now + Duration::from_secs(1));
        assert_eq!(
            repeated,
            GateState::Cooling {
                remaining: Duration::from_secs(9),
                stage: 1
            }
        );
    }

    #[test]
    fn cooldown_escalates_and_caps() {
        let mut gate = gate();
        let mut now = Instant::now();

        for expected_stage in 1..=5 {
            for _ in 0..3 {
                gate.record_failure(PEER, now);
            }
            let remaining = gate.state(PEER, now).remaining().unwrap();
            let expected = Duration::from_secs(10)
                .saturating_mul(1 << (expected_stage - 1))
                .min(Duration::from_secs(60));
            assert_eq!(remaining, expected, "第 {expected_stage} 次冷却时长");
            now += remaining;
            assert!(gate.state(PEER, now).is_ready());
        }
    }

    #[test]
    fn success_resets_history() {
        let mut gate = gate();
        let now = Instant::now();

        for _ in 0..3 {
            gate.record_failure(PEER, now);
        }
        assert!(!gate.state(PEER, now).is_ready());

        gate.record_success(PEER);
        assert!(gate.state(PEER, now).is_ready());
        assert_eq!(gate.tracked_peers(), 0);
    }

    #[test]
    fn peers_are_independent() {
        let mut gate = gate();
        let now = Instant::now();

        for _ in 0..3 {
            gate.record_failure(PEER, now);
        }
        assert!(!gate.state(PEER, now).is_ready());
        assert!(gate.state(OTHER, now).is_ready());
        assert_eq!(gate.tracked_peers(), 1);
    }

    #[test]
    fn rejects_invalid_config() {
        assert!(AttemptGate::new(0, Duration::from_secs(1), Duration::from_secs(2)).is_err());
        assert!(AttemptGate::new(1, Duration::ZERO, Duration::from_secs(2)).is_err());
        assert!(AttemptGate::new(1, Duration::from_secs(3), Duration::from_secs(2)).is_err());
    }
}
