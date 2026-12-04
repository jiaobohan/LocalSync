//! 编排层：映射对账、清单交换与会话驱动。
//!
//! M3 范围（`doc/Roadmap.md`）：
//! - 映射创建 / 接受 / 删除与双端镜像（`store` 负责事务）；
//! - `MappingsGet` / `MappingsListing` 对账；
//! - `ManifestOpen` / `ManifestNotModified` / `ManifestBegin` / `ManifestChunk` /
//!   `ManifestEnd` 流式交换；
//! - 清单来源由 [`ManifestSource`] 提供，M3 使用夹具，M4 由 `fs` 扫描实现。
//!
//! 不实现：目录扫描、哈希计算、差异分类、文件传输、严格 / 宽松执行（M4–M6）。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod engine;
mod error;
mod manifest;
mod receiver;

pub use engine::{Engine, ManifestOutcome, generate_mapping_id};
pub use error::{EngineError, ManifestSourceError, Result};
pub use manifest::{
    FixtureManifestSource, ManifestHeader, ManifestSource, ManifestStream, NoManifestSource,
};
pub use receiver::ManifestSummary;
