//! 故障注入脚本。
//!
//! 只命中显式登记的注入点；未登记的点直接放行。记录命中序列，便于断言
//! "代码确实走到了这个边界"。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

use localsync_engine::{EngineHooks, HookError, HookPoint};

/// 每个注入点的故障次数。
#[derive(Debug, Clone, Copy)]
enum Limit {
    /// 失败固定次数后放行。
    Times(usize),
    /// 每次到达都失败。
    Always,
}

#[derive(Debug, Default)]
struct Inner {
    limits: HashMap<HookPoint, Limit>,
    hits: Vec<HookPoint>,
    failures: usize,
}

/// 可在线程间共享的故障注入脚本。
#[derive(Debug, Default)]
pub struct FaultScript {
    inner: Mutex<Inner>,
}

impl FaultScript {
    /// 空脚本：不注入任何故障。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 共享句柄。
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    /// 在指定注入点失败一次。
    pub fn fail_once(self: &Arc<Self>, point: HookPoint) -> Arc<Self> {
        self.add(point, Limit::Times(1));
        Arc::clone(self)
    }

    /// 在指定注入点失败 `times` 次。
    pub fn fail_times(self: &Arc<Self>, point: HookPoint, times: usize) -> Arc<Self> {
        self.add(point, Limit::Times(times));
        Arc::clone(self)
    }

    /// 在指定注入点永远失败（用于验证错误路径不会死循环）。
    pub fn fail_always(self: &Arc<Self>, point: HookPoint) -> Arc<Self> {
        self.add(point, Limit::Always);
        Arc::clone(self)
    }

    fn add(&self, point: HookPoint, limit: Limit) {
        self.lock().limits.insert(point, limit);
    }

    /// 命中序列。
    #[must_use]
    pub fn hits(&self) -> Vec<HookPoint> {
        self.lock().hits.clone()
    }

    /// 某个注入点的命中次数。
    #[must_use]
    pub fn hit_count(&self, point: HookPoint) -> usize {
        self.lock().hits.iter().filter(|hit| **hit == point).count()
    }

    /// 实际注入失败的次数。
    #[must_use]
    pub fn failures(&self) -> usize {
        self.lock().failures
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl EngineHooks for FaultScript {
    fn hit(&self, point: HookPoint) -> Result<(), HookError> {
        let mut inner = self.lock();
        inner.hits.push(point);
        let Some(limit) = inner.limits.get(&point).copied() else {
            return Ok(());
        };
        match limit {
            Limit::Always => {
                inner.failures += 1;
                Err(HookError::new(point, "FaultScript 注入"))
            }
            Limit::Times(0) => Ok(()),
            Limit::Times(remaining) => {
                inner
                    .limits
                    .insert(point, Limit::Times(remaining.saturating_sub(1)));
                inner.failures += 1;
                Err(HookError::new(point, "FaultScript 注入"))
            }
        }
    }
}
