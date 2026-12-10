//! 差异分类与动作决策的**唯一实现**。
//!
//! 规格：`doc/StateMachine.md` 第一至三节。本 crate 是纯函数库：
//!
//! - 不做 IO，不读数据库，不持有会话；
//! - 输入是两侧条目（[`localsync_proto::ManifestEntry`]）与基线（[`Baseline`]）；
//! - 输出是四类差异（[`DiffClass`]）与动作（[`Action`]）；
//! - 折叠碰撞按 `proto::path::PathKey` 判定，绝不静默合并。
//!
//! UI 与 CLI 不得自行判定差异：要分类就调用这里。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod classify;
mod ignore;
mod merge;
mod plan;

pub use classify::{
    Baseline, ChangeSide, CompareMode, DiffClass, classify, classify_with, same_content,
};
pub use ignore::{IgnoreRules, IgnoreScope};
pub use merge::{
    Collision, MappingPlan, PHASE_CREATE_DIR, PHASE_NONE, PHASE_PULL_FILE, PHASE_TRASH_DIR,
    PHASE_TRASH_FILE, PlanSummary, PlannedItem, plan_mapping, plan_mapping_with,
    plan_mapping_with_ignores,
};
pub use plan::{Action, ConflictChoice, plan};
