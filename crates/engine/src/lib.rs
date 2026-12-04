//! 编排层：映射对账、清单交换、扫描编排与差异计划。
//!
//! 范围（`doc/Roadmap.md` M3 / M4）：
//! - 映射创建 / 接受 / 删除与双端镜像（`store` 负责事务）、本地根重叠预检；
//! - `MappingsGet` / `MappingsListing` 对账；
//! - `ManifestOpen` / `ManifestNotModified` / `ManifestBegin` / `ManifestChunk` /
//!   `ManifestEnd` 流式交换，接收侧按规范序列重算摘要；
//! - 清单来源由 [`ManifestSource`] 提供：M4 起是 [`LocalManifestSource`] + `fs::scan`，
//!   测试 / 联调仍可用 [`FixtureManifestSource`]；
//! - 扫描编排（[`Engine::refresh_local`]）、代数推进、哈希缓存写回、监听与脏路径；
//! - 基线读取与 `diff::plan_mapping` 计划（[`Engine::plan`]）。
//!
//! 不实现：文件传输、回收站执行、严格 / 宽松会话终局（M5 / M6）。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod engine;
mod error;
mod local;
mod manifest;
mod receiver;
mod transfer;

pub use engine::{Engine, ManifestOutcome, generate_mapping_id, generate_session_id};
pub use error::{EngineError, ManifestSourceError, Result};
pub use local::{LocalManifestSource, LocalSnapshot, StoreHashCache};
pub use manifest::{
    FixtureManifestSource, ManifestHeader, ManifestSource, ManifestStream, NoManifestSource,
    SnapshotStream,
};
pub use receiver::ManifestSummary;
pub use transfer::{PullOutcome, PullProgress, PullSummary};
