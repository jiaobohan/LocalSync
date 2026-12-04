//! 类型化错误。生产代码不得用字符串错误，也不得无条件 `unwrap`。

use crate::version::Capabilities;

/// `proto` 层的统一错误类型。
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("协议版本不兼容：本端 {local}，对端 {peer}")]
    VersionMismatch { local: u16, peer: u16 },

    #[error("对端缺少必需能力位：{missing:?}")]
    MissingCapability { missing: Capabilities },

    #[error("握手协商结果不一致：期望 {expected:?}，收到 {actual:?}")]
    CapabilityEchoMismatch {
        expected: Capabilities,
        actual: Capabilities,
    },

    #[error("帧头不完整：需要 {needed} 字节，实际 {available}")]
    TruncatedFrame { needed: usize, available: usize },

    #[error("帧长度不符：声明 {declared} 字节，实际 {actual} 字节")]
    FrameLengthMismatch { declared: usize, actual: usize },

    #[error("帧过大：{size} 字节 > 上限 {max} 字节")]
    FrameTooLarge { size: usize, max: usize },

    #[error("文件数据帧长度为 0")]
    EmptyFileFrame,

    #[error("载荷尾部有多余字节：已解析 {consumed}，总长 {total}")]
    TrailingBytes { consumed: usize, total: usize },

    #[error("编码失败：{0}")]
    Encode(#[from] bincode::error::EncodeError),

    #[error("解码失败：{0}")]
    Decode(#[from] bincode::error::DecodeError),

    #[error("路径非法：{0}")]
    Path(#[from] PathError),

    #[error("ID 长度不符：期望 {expected} 字节，实际 {actual} 字节")]
    InvalidIdLength { expected: usize, actual: usize },

    #[error("{field} 超出上限：{actual} > {max}")]
    OutOfLimit {
        field: &'static str,
        actual: u64,
        max: u64,
    },

    #[error("清单条目不合法：{reason}")]
    InvalidEntry { reason: &'static str },

    #[error("条目编码后 {size} 字节，超过单块上限 {max} 字节")]
    EntryTooLarge { size: usize, max: usize },

    #[error("名称非法：{reason}")]
    InvalidName { reason: &'static str },

    #[error("分块上限非法：max_entries={max_entries}，max_bytes={max_bytes}")]
    InvalidChunkLimits {
        max_entries: usize,
        max_bytes: usize,
    },
}

/// 协议路径的结构性错误。
///
/// 这些错误在**解码阶段**就会产生，非法路径不会进入引擎（见 `doc/Protocol.md` 第五节）。
#[derive(Debug, Clone, thiserror::Error)]
pub enum PathError {
    #[error("路径为空")]
    Empty,

    #[error("路径为绝对路径")]
    Absolute,

    #[error("路径以分隔符结尾")]
    TrailingSeparator,

    #[error("路径含空段（连续分隔符）")]
    EmptySegment,

    #[error("路径含 `.` 段")]
    DotSegment,

    #[error("路径含 `..` 段")]
    ParentSegment,

    #[error("路径含反斜杠（协议只用 `/` 作分隔符）")]
    Backslash,

    #[error("路径含 NUL 字节")]
    Nul,

    #[error("路径含控制字符 0x{byte:02x}")]
    ControlCharacter { byte: u8 },

    #[error("路径标记为 UTF-8，但不是合法 UTF-8")]
    InvalidUtf8,

    #[error("路径过长：{len} 字节 > 上限 {max} 字节")]
    PathTooLong { len: usize, max: usize },

    #[error("路径段过长：{len} 字节 > 上限 {max} 字节")]
    SegmentTooLong { len: usize, max: usize },

    #[error("路径段数过多：{count} > 上限 {max}")]
    TooManySegments { count: usize, max: usize },

    #[error("Windows 保留名：`{name}`")]
    WindowsReservedName { name: String },

    #[error("Windows 非法字符 0x{byte:02x}")]
    WindowsIllegalCharacter { byte: u8 },

    #[error("Windows 不允许段尾的点或空格")]
    WindowsTrailingDotOrSpace,
}

pub type Result<T, E = ProtoError> = std::result::Result<T, E>;
