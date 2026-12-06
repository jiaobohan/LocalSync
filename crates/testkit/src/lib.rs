//! T2 测试基建（仅测试使用，不进入发布产物）。
//!
//! 提供四类夹具，规格与使用方式见 `doc/Testing.md`：
//!
//! - [`TempDir`]：唯一命名的临时目录，`Drop` 时清理；
//! - [`TestClock`]：可推进的确定性时钟，注入 [`localsync_engine::Engine`]；
//! - [`FaultScript`]：在引擎持久化边界注入故障；
//! - [`DualEngine`]：两个真实 `Engine` + 真实 QUIC 回环 + 已接受的映射。
//!
//! 本 crate 只允许作为 `dev-dependencies` 使用。

#![forbid(unsafe_code)]
// 夹具 crate 只在测试中链接：失败即测试失败，允许直接 unwrap / expect / panic。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod clock;
pub mod corpus;
mod fault;
mod fixture;
pub mod model;
mod temp;

pub use clock::TestClock;
pub use fault::FaultScript;
pub use fixture::{DualEngine, Peer, capabilities, connect, loopback, store_with_peer};
pub use localsync_engine::{Clock, EngineHooks, HookError, HookPoint};
pub use localsync_proto::{Capabilities, DeviceId, MappingId, PathKey, SyncMode};
pub use localsync_store::TrustState;
pub use temp::TempDir;
