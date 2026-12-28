//! 编排层：映射对账、清单交换、扫描编排与差异计划。
//!
//! 范围（`doc/Roadmap.md` M3–M7）：
//! - 映射创建 / 接受 / 删除与双端镜像（`store` 负责事务）、本地根重叠预检；
//! - `MappingsGet` / `MappingsListing` 对账；
//! - `ManifestOpen` / `ManifestNotModified` / `ManifestBegin` / `ManifestChunk` /
//!   `ManifestEnd` 流式交换，接收侧按规范序列重算摘要；
//! - 清单来源由 [`ManifestSource`] 提供：M4 起是 [`LocalManifestSource`] + `fs::scan`，
//!   测试 / 联调仍可用 [`FixtureManifestSource`]；
//! - 扫描编排（[`Engine::refresh_local`]）、代数推进、哈希缓存写回、监听与脏路径；
//! - 基线读取与 `diff::plan_mapping` 计划（[`Engine::plan`]）。
//!
//! - 文件传输与断点续传（M5，`transfer`）；
//! - 严格 / 宽松会话执行、回收站、冲突三选项、G1–G4 与同步后一致性校验（M6，`transfer`）；
//! - 预演 / 执行拆分与用户面宿主（M7，`host`）：命令 / 事件通道、连接、配对、
//!   对账、预演、执行、回收站。
//!
//! 不实现：界面渲染（`ui`）与平台胶水（M8）。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod cancel;
mod clock;
mod direct;
mod discovery_pump;
mod durability;
mod engine;
mod error;
mod hooks;
mod host;
mod local;
mod manifest;
mod receiver;
mod transfer;

pub use cancel::CancelToken;
pub use clock::{Clock, SharedClock, SystemClock, system_clock};
pub use engine::{Engine, ManifestOutcome, generate_mapping_id, generate_session_id};
pub use error::{EngineError, ManifestSourceError, Result};
pub use hooks::{EngineHooks, HookError, HookPoint, NoHooks};
pub use host::{
    ConnectionView, DeletePreviewView, DirectoryView, HostCommand, HostConfig, HostEvent,
    HostHandle, HostTarget, IgnoredPathView, KeyProtectionView, MappingView, PeerView,
    PreviewAction, PreviewClass, PreviewCounts, PreviewItemView, ProgressView, RemoteFileView,
    RemoteFilesView, ShareScopeEntryView, ShareScopeView, SyncPreviewView, SyncSummaryView,
    SyncTerminalView, TransferFileView, TrashStateEntryView, TrashStateView, TrashView,
    TrustedDeviceView,
};
pub use local::{LocalManifestSource, LocalSnapshot, StoreHashCache};
pub use localsync_diff::{CompareMode, ConflictChoice, IgnoreRules, IgnoreScope};
pub use manifest::{
    FixtureManifestSource, ManifestHeader, ManifestSource, ManifestStream, NoManifestSource,
    SnapshotStream,
};
pub use receiver::ManifestSummary;
pub use transfer::{
    DeletePreview, PreparedSync, PullOutcome, PullProgress, PullSummary, PurgeSummary,
    SyncTerminal, purge_all_trash, purge_trash, purge_trash_entries, restore_trash,
};
