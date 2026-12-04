//! 配对：短码派生与失败限速。
//!
//! 规格：`doc/Design.md`「设备身份与配对」、`doc/Protocol.md`「配对」节。
//!
//! - 短码 = `HKDF-SHA256(TLS exporter ‖ 双方公钥)` 的数字投影；中间人终结两条
//!   独立 TLS 连接，两端 exporter 不同，短码必然不同；
//! - 本 crate **不**建立连接（TLS exporter 由 `transport` 提供），
//!   **不**持久化信任（信任库在 `store`），只做纯计算与限速状态。
//!
//! 上限：失败达到 [`AttemptGate::default`] 的阈值后进入冷却，冷却时长指数增长并封顶；
//! 冷却计数只在内存中，进程重启即清零——会话型程序本就没有常驻进程。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod code;
mod gate;

pub use code::{
    EXPORTER_BYTES, EXPORTER_CONTEXT, EXPORTER_LABEL, PairingError, Result, ShortCode,
    derive_short_code,
};
pub use gate::{
    AttemptGate, DEFAULT_BASE_COOLDOWN, DEFAULT_MAX_COOLDOWN, DEFAULT_MAX_FAILURES, GateState,
};
