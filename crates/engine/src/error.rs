//! 引擎错误。生产路径禁止无条件 `unwrap` / `expect`。

use localsync_proto::{ByeReason, Digest, FaultCode, MappingId};
use localsync_store::{StageError, StoreError};
use localsync_transport::TransportError;

use crate::HookError;

/// 引擎层错误。
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("存储：{0}")]
    Store(#[from] StoreError),

    #[error("传输：{0}")]
    Transport(#[from] TransportError),

    #[error("协议：{0}")]
    Proto(#[from] localsync_proto::ProtoError),

    #[error("清单源：{0}")]
    Manifest(#[from] ManifestSourceError),

    #[error("文件系统：{0}")]
    Fs(#[from] localsync_fs::FsError),

    #[error("平台：{0}")]
    Platform(#[from] localsync_platform::PlatformError),

    #[error("发现：{0}")]
    Discovery(#[from] localsync_discovery::DiscoveryError),

    #[error("配对：{0}")]
    Pairing(#[from] localsync_pairing::PairingError),

    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),

    #[error("清单暂存：{0}")]
    Stage(#[from] StageError),

    #[error("映射不存在：{0}")]
    UnknownMapping(MappingId),

    #[error("对端无权访问映射 {0}")]
    UnauthorizedMapping(MappingId),

    #[error("映射 {0} 尚未接受")]
    MappingNotAccepted(MappingId),

    #[error("共享目录 {share_id} 不存在")]
    UnknownShare { share_id: i64 },

    #[error("目录 {directory_id} 不存在")]
    UnknownDirectory { directory_id: i64 },

    #[error("该目录已在共享（共享项 {share_id}）")]
    ShareExists { share_id: i64 },

    #[error("本机目录与已有目录 {share_id} 重叠")]
    ShareRootConflict { share_id: i64 },

    #[error("清单源不可用：{0}")]
    ManifestUnavailable(String),

    #[error("协议错误：{0}")]
    Protocol(String),

    #[error("对端返回 {code:?}：{detail}")]
    PeerFault { code: FaultCode, detail: String },

    #[error("对端中止文件传输 {code:?}：{detail}")]
    PeerFileAbort { code: FaultCode, detail: String },

    #[error("剩余空间不足：需要 {needed} 字节，可用 {available} 字节")]
    NotEnoughSpace { needed: u64, available: u64 },

    #[error("文件过大：{size} 字节 > 上限 {max} 字节")]
    FileTooLarge { size: u64, max: u64 },

    #[error("传输状态非法：{detail}")]
    TransferState { detail: String },

    #[error("对端断开：{reason:?}")]
    PeerBye { reason: ByeReason },

    #[error("清单不自洽：{detail}")]
    ManifestInconsistent { detail: String },

    #[error("映射数量超过上限：{detail}")]
    TooManyMappings { detail: String },

    #[error("引擎未启用目录扫描")]
    ScanningDisabled,

    #[error("映射 {mapping_id} 扫描不完整（{issues} 个问题），拒绝发布清单")]
    ScanIncomplete { mapping_id: MappingId, issues: u64 },

    #[error("本地目录与已有映射 {existing} 重叠")]
    MappingRootConflict { existing: MappingId },

    /// 兼容命名：严格与宽松同步共用的方向互斥错误。
    #[error("映射 {mapping_id} 已有活动的同步方向")]
    StrictBusy { mapping_id: MappingId },

    #[error("用户取消了严格模式的删除")]
    SyncCancelled,

    #[error("对端请求重新配对")]
    PeerPairConfirm {
        /// 对端 `PairConfirm` 携带的短码哈希。
        code_hash: Digest,
    },

    #[error("系统随机源不可用")]
    Random,

    #[error("{0}")]
    Hook(#[from] HookError),
}

/// 清单来源错误。M4 的 `fs` 实现用它携带扫描 / IO 失败。
#[derive(Debug, thiserror::Error)]
pub enum ManifestSourceError {
    #[error("{0}")]
    Message(String),
}

/// 引擎结果。
pub type Result<T, E = EngineError> = std::result::Result<T, E>;
