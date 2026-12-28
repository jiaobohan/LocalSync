//! 控制面消息表（见 `doc/Protocol.md` 第三节）。
//!
//! 变体顺序即线上 tag，**只追加到末尾**。数据结构只含纯数据，不含连接或句柄。

use std::fmt;

use crate::{
    error::{ProtoError, Result},
    id::{DeviceId, Digest, MappingId, TransferId},
    manifest::{MAX_ENTRIES_PER_CHUNK, MAX_MANIFEST_BYTES, MAX_MANIFEST_ENTRIES, ManifestEntry},
    path::PathBytes,
    version::Capabilities,
};

/// 一次 `MappingsListing` 的条目上限。
pub const MAX_MAPPINGS: usize = 256;
/// 一次 `ChangesHint` 的路径上限。
pub const MAX_HINT_PATHS: usize = 1024;
/// 设备名的字节上限。
pub const MAX_PEER_NAME_BYTES: usize = 64;
/// 共享目录名的字节上限。
pub const MAX_SHARE_NAME_BYTES: usize = 128;
/// `Fault` / `FileAbort` 详情的字节上限。
pub const MAX_DETAIL_BYTES: usize = 256;
/// 一次直传的文件数上限。
pub const MAX_TRANSFER_FILES: usize = 256;
/// 单次直传清单的最大文件总字节数（16 TiB）；单文件上限沿用清单总字节上限。
pub const MAX_TRANSFER_BYTES: u64 = 1 << 44;

/// 同步模式。差异只在"本机有、源端无"的文件上，见 `doc/StateMachine.md`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SyncMode {
    /// 宽松（默认）：只增不删。
    Loose = 0,
    /// 严格：同步后与源端完全一致，本机独有文件先入回收站。
    Strict = 1,
}

impl SyncMode {
    /// 是否为严格模式。
    #[must_use]
    pub const fn is_strict(self) -> bool {
        matches!(self, Self::Strict)
    }
}

/// 映射在对端视角下的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum MappingState {
    /// 正常可用。
    Active = 0,
    /// 授权已撤销，仅降级展示，不可同步。
    GrantRevoked = 1,
}

/// 映射的镜像信息。授权的本地字段（根路径）不出现在协议里。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MappingInfo {
    /// 映射标识。
    pub mapping_id: MappingId,
    /// 共享目录展示名；接收端只看到名称，看不到源端路径。
    pub name: ShareName,
    /// 源端目录代数。
    pub generation: u64,
    /// 源端当前代数清单摘要；尚未扫描完成时为 `None`。
    pub digest: Option<Digest>,
    /// 对端视角的可用状态。
    pub state: MappingState,
}

/// 设备名：≤64 字节 UTF-8，不含控制字符，仅用于展示。
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
#[serde(transparent)]
pub struct PeerName(String);

impl PeerName {
    /// 校验并构造。
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        if name.len() > MAX_PEER_NAME_BYTES {
            return Err(ProtoError::OutOfLimit {
                field: "device_name",
                actual: name.len() as u64,
                max: MAX_PEER_NAME_BYTES as u64,
            });
        }
        if name.chars().any(char::is_control) {
            return Err(ProtoError::InvalidName {
                reason: "设备名含控制字符",
            });
        }
        Ok(Self(name))
    }

    /// 名称文本。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PeerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PeerName").field(&self.0).finish()
    }
}

impl fmt::Display for PeerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for PeerName {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// 共享目录名：≤128 字节 UTF-8，不含控制字符，仅用于展示。
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct ShareName(String);

impl ShareName {
    /// 校验并构造。
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        if name.is_empty() {
            return Err(ProtoError::InvalidName {
                reason: "共享目录名不能为空",
            });
        }
        if name.len() > MAX_SHARE_NAME_BYTES {
            return Err(ProtoError::OutOfLimit {
                field: "share_name",
                actual: name.len() as u64,
                max: MAX_SHARE_NAME_BYTES as u64,
            });
        }
        if name.chars().any(char::is_control) {
            return Err(ProtoError::InvalidName {
                reason: "共享目录名含控制字符",
            });
        }
        Ok(Self(name))
    }

    /// 名称文本。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ShareName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ShareName").field(&self.0).finish()
    }
}

impl fmt::Display for ShareName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for ShareName {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// 握手首帧。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Hello {
    /// 本端协议版本，必须等于 [`crate::PROTO_VERSION`]。
    pub protocol_version: u16,
    /// 本端能力位。
    pub capabilities: Capabilities,
    /// 本端设备 ID（声称值，最终由传输层 SPKI 固定确认）。
    pub device_id: DeviceId,
    /// 展示用设备名。
    pub device_name: PeerName,
}

/// 握手响应。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HelloAck {
    /// 本端协议版本。
    pub protocol_version: u16,
    /// 协商结果（`local ∩ peer ∩ SUPPORTED`）。
    pub capabilities: Capabilities,
    /// 本端设备 ID。
    pub device_id: DeviceId,
    /// 展示用设备名。
    pub device_name: PeerName,
}

/// 错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FaultCode {
    /// 版本不兼容、缺少必需能力位。
    UpgradeRequired = 0,
    /// 未配对或超出授权范围。
    Unauthorized = 1,
    /// 映射不存在或已删除。
    UnknownMapping = 2,
    /// 路径校验失败、折叠碰撞、Windows 不兼容。
    PathRejected = 3,
    /// 严格模式方向被占、并发超限。
    Busy = 4,
    /// 主动中止。
    Aborted = 5,
    /// 本端内部错误。
    Internal = 6,
}

/// 错误事件。`detail` 不得包含路径以外的敏感信息。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Fault {
    /// 错误码。
    pub code: FaultCode,
    /// 可读原因，≤256 字节。
    pub detail: String,
}

impl Fault {
    /// 校验详情长度。
    pub fn validate(&self) -> Result<()> {
        validate_detail(&self.detail)
    }
}

/// 断开原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ByeReason {
    /// 会话正常结束。
    SessionEnd = 0,
    /// 本端退出。
    Shutdown = 1,
    /// 空闲超时。
    IdleTimeout = 2,
    /// 协议错误后断开。
    ProtocolFault = 3,
}

/// 断开事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Bye {
    /// 断开原因。
    pub reason: ByeReason,
}

/// 请求对端列出它对本端开放的映射。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MappingsGet;

/// 映射列表响应。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MappingsListing {
    /// 映射列表，≤256 条。
    pub mappings: Vec<MappingInfo>,
}

/// 本端发布的映射集合、展示名或授权状态已变化（事件，无载荷）。
///
/// 接收方在空闲点重新发 `MappingsGet` 拉取完整列表；通知本身不携带快照，
/// 也不占用请求 / 响应槽（见 `doc/Protocol.md`「映射发现与对账」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MappingsChanged;

/// 请求清单，可带上次已知的代数与摘要以跳过交换。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestOpen {
    /// 目标映射。
    pub mapping_id: MappingId,
    /// 上次拿到的代数；首次为 `None`。
    pub known_generation: Option<u64>,
    /// 上次拿到的摘要；首次为 `None`。
    pub known_digest: Option<Digest>,
}

/// 代数与摘要都未变时的响应：后续不发任何 `ManifestChunk`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestNotModified {
    /// 目标映射。
    pub mapping_id: MappingId,
    /// 源端当前代数。
    pub generation: u64,
}

/// 清单起始（相当于头部）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestBegin {
    /// 目标映射。
    pub mapping_id: MappingId,
    /// 源端当前代数。
    pub generation: u64,
    /// 条目总数。
    pub entry_count: u64,
    /// 文件总字节数。
    pub total_bytes: u64,
    /// 整份清单摘要。
    pub digest: Digest,
}

/// 清单分块。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestChunk {
    /// 块序号，从 0 连续递增。
    pub seq: u32,
    /// 条目，≤512 条且编码后 ≤1 MiB。
    pub entries: Vec<ManifestEntry>,
}

/// 清单结束，用于对账。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestEnd {
    /// 目标映射。
    pub mapping_id: MappingId,
    /// 源端当前代数。
    pub generation: u64,
    /// 整份清单摘要，必须与 `ManifestBegin.digest` 相同。
    pub digest: Digest,
    /// 实际块数。
    pub chunk_count: u32,
}

/// 请求拉取单个文件；`offset` 协商由 `FileAccept` 给出。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileOpen {
    /// 目标映射。
    pub mapping_id: MappingId,
    /// 目标路径。
    pub path: PathBytes,
    /// 本机已有临时文件长度，用于续传协商；不续传时为 `None`。
    pub known_size: Option<u64>,
}

/// 接受拉取，给出起始 offset 与文件元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileAccept {
    /// 数据流从文件第几字节开始。
    pub offset: u64,
    /// 文件总长度。
    pub total_size: u64,
    /// 文件修改时间，Unix 纪元纳秒。
    pub mtime_ns: i64,
    /// 文件内容哈希，落盘前校验用。
    pub digest: Digest,
}

/// 文件流结束。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileDone {
    /// 实际收到的字节数。
    pub received_bytes: u64,
}

/// 中止单个文件传输。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileAbort {
    /// 错误码。
    pub code: FaultCode,
    /// 可读原因，≤256 字节。
    pub detail: String,
}

/// 会话中的增量变更告知（M4）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChangesHint {
    /// 目标映射。
    pub mapping_id: MappingId,
    /// 提示所属代数。
    pub generation: u64,
    /// 变化路径，≤1024 条。
    pub paths: Vec<PathBytes>,
}

/// 配对确认：声明"本端看到的短码派生值"。
///
/// 短码本身不上线、不落库：只传 `BLAKE3(短码)`，两端各自复算后比对。
/// 派生规则见 `doc/Protocol.md`「配对」节。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PairConfirm {
    /// 短码派生值（BLAKE3），不是短码本身。
    pub code_hash: Digest,
}

/// 对端在本会话中修改了展示名。
///
/// 事件可随时到达，不占请求槽；接收方只更新信任库中的展示名与界面，
/// 不触发对账或清单刷新。发送方必须已协商 `PEER_NAME_NOTIFY`。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerNameChanged {
    /// 新的展示名。
    pub device_name: PeerName,
}

/// 直传清单中的一个文件：只有文件名（单段路径），不携带源端目录。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransferFile {
    /// 文件名（协议路径的单段，不含 `/`）。
    pub name: PathBytes,
    /// 文件长度。
    pub size: u64,
    /// 文件修改时间，Unix 纪元纳秒。
    pub mtime_ns: i64,
    /// 文件内容哈希。
    pub digest: Digest,
}

/// 发起一次临时直传：先报文件清单，等待接收端确认保存后再逐文件发送。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransferOffer {
    /// 本次直传标识（仅当前会话内有效）。
    pub transfer_id: TransferId,
    /// 文件清单，1..=256 条。
    pub files: Vec<TransferFile>,
}

/// 接收端同意接收（可只接受部分文件）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransferAccepted {
    /// 直传标识。
    pub transfer_id: TransferId,
    /// 接受的文件下标，严格升序且不重复。
    pub indices: Vec<u32>,
}

/// 接收端拒绝整次直传。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransferRejected {
    /// 直传标识。
    pub transfer_id: TransferId,
    /// 可读原因，≤256 字节。
    pub detail: String,
}

/// 发送端开始发送一个文件；紧接着打开一条数据流。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransferFileStart {
    /// 直传标识。
    pub transfer_id: TransferId,
    /// 文件下标（对应 `TransferOffer.files`）。
    pub index: u32,
}

/// 接收端校验并原子落盘一个文件后确认。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransferFileDone {
    /// 直传标识。
    pub transfer_id: TransferId,
    /// 文件下标。
    pub index: u32,
}

/// 中止整次直传（任一端取消或某文件失败）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransferAbort {
    /// 直传标识。
    pub transfer_id: TransferId,
    /// 错误码。
    pub code: FaultCode,
    /// 可读原因，≤256 字节。
    pub detail: String,
}

/// 控制面消息。变体顺序即线上 tag，只追加。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Msg {
    /// tag 0：握手请求。
    Hello(Hello),
    /// tag 1：握手响应。
    HelloAck(HelloAck),
    /// tag 2：错误事件。
    Fault(Fault),
    /// tag 3：断开事件。
    Bye(Bye),
    /// tag 4：请求映射列表。
    MappingsGet(MappingsGet),
    /// tag 5：映射列表响应。
    MappingsListing(MappingsListing),
    /// tag 6：请求清单。
    ManifestOpen(ManifestOpen),
    /// tag 7：清单未变。
    ManifestNotModified(ManifestNotModified),
    /// tag 8：清单开始。
    ManifestBegin(ManifestBegin),
    /// tag 9：清单分块。
    ManifestChunk(ManifestChunk),
    /// tag 10：清单结束。
    ManifestEnd(ManifestEnd),
    /// tag 11：请求文件。
    FileOpen(FileOpen),
    /// tag 12：接受文件。
    FileAccept(FileAccept),
    /// tag 13：文件结束。
    FileDone(FileDone),
    /// tag 14：文件中止。
    FileAbort(FileAbort),
    /// tag 15：增量变更告知。
    ChangesHint(ChangesHint),
    /// tag 16：配对确认。
    PairConfirm(PairConfirm),
    /// tag 17：本端映射列表已变化（事件）。
    MappingsChanged(MappingsChanged),
    /// tag 18：对端展示名已变化（事件）。
    PeerNameChanged(PeerNameChanged),
    /// tag 19：直传文件清单。
    TransferOffer(TransferOffer),
    /// tag 20：接收端接受直传。
    TransferAccepted(TransferAccepted),
    /// tag 21：接收端拒绝直传。
    TransferRejected(TransferRejected),
    /// tag 22：开始发送某个直传文件。
    TransferFileStart(TransferFileStart),
    /// tag 23：某个直传文件已完成。
    TransferFileDone(TransferFileDone),
    /// tag 24：中止直传。
    TransferAbort(TransferAbort),
}

impl Msg {
    /// 变体名，用于日志与测试断言。
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Hello(_) => "Hello",
            Self::HelloAck(_) => "HelloAck",
            Self::Fault(_) => "Fault",
            Self::Bye(_) => "Bye",
            Self::MappingsGet(_) => "MappingsGet",
            Self::MappingsListing(_) => "MappingsListing",
            Self::ManifestOpen(_) => "ManifestOpen",
            Self::ManifestNotModified(_) => "ManifestNotModified",
            Self::ManifestBegin(_) => "ManifestBegin",
            Self::ManifestChunk(_) => "ManifestChunk",
            Self::ManifestEnd(_) => "ManifestEnd",
            Self::FileOpen(_) => "FileOpen",
            Self::FileAccept(_) => "FileAccept",
            Self::FileDone(_) => "FileDone",
            Self::FileAbort(_) => "FileAbort",
            Self::ChangesHint(_) => "ChangesHint",
            Self::PairConfirm(_) => "PairConfirm",
            Self::MappingsChanged(_) => "MappingsChanged",
            Self::PeerNameChanged(_) => "PeerNameChanged",
            Self::TransferOffer(_) => "TransferOffer",
            Self::TransferAccepted(_) => "TransferAccepted",
            Self::TransferRejected(_) => "TransferRejected",
            Self::TransferFileStart(_) => "TransferFileStart",
            Self::TransferFileDone(_) => "TransferFileDone",
            Self::TransferAbort(_) => "TransferAbort",
        }
    }

    /// 校验消息内容（解码后必经，编码前也调用以尽早暴露本地错误）。
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Fault(fault) => fault.validate(),
            Self::FileAbort(abort) => validate_detail(&abort.detail),
            Self::MappingsListing(listing) => {
                if listing.mappings.len() > MAX_MAPPINGS {
                    return Err(ProtoError::OutOfLimit {
                        field: "mappings",
                        actual: listing.mappings.len() as u64,
                        max: MAX_MAPPINGS as u64,
                    });
                }
                Ok(())
            }
            Self::ManifestBegin(begin) => {
                if begin.entry_count > MAX_MANIFEST_ENTRIES {
                    return Err(ProtoError::OutOfLimit {
                        field: "manifest.entry_count",
                        actual: begin.entry_count,
                        max: MAX_MANIFEST_ENTRIES,
                    });
                }
                if begin.total_bytes > MAX_MANIFEST_BYTES {
                    return Err(ProtoError::OutOfLimit {
                        field: "manifest.total_bytes",
                        actual: begin.total_bytes,
                        max: MAX_MANIFEST_BYTES,
                    });
                }
                Ok(())
            }
            Self::ManifestChunk(chunk) => {
                if chunk.entries.len() > MAX_ENTRIES_PER_CHUNK {
                    return Err(ProtoError::OutOfLimit {
                        field: "manifest_chunk.entries",
                        actual: chunk.entries.len() as u64,
                        max: MAX_ENTRIES_PER_CHUNK as u64,
                    });
                }
                chunk.entries.iter().try_for_each(ManifestEntry::validate)
            }
            Self::ChangesHint(hint) => {
                if hint.paths.len() > MAX_HINT_PATHS {
                    return Err(ProtoError::OutOfLimit {
                        field: "changes_hint.paths",
                        actual: hint.paths.len() as u64,
                        max: MAX_HINT_PATHS as u64,
                    });
                }
                Ok(())
            }
            Self::TransferOffer(offer) => {
                if offer.files.is_empty() || offer.files.len() > MAX_TRANSFER_FILES {
                    return Err(ProtoError::OutOfLimit {
                        field: "transfer_offer.files",
                        actual: offer.files.len() as u64,
                        max: MAX_TRANSFER_FILES as u64,
                    });
                }
                let mut total = 0_u64;
                for file in &offer.files {
                    validate_transfer_name(&file.name)?;
                    if file.size > crate::manifest::MAX_MANIFEST_BYTES {
                        return Err(ProtoError::OutOfLimit {
                            field: "transfer_file.size",
                            actual: file.size,
                            max: crate::manifest::MAX_MANIFEST_BYTES,
                        });
                    }
                    total = total.checked_add(file.size).ok_or(ProtoError::OutOfLimit {
                        field: "transfer_offer.total_bytes",
                        actual: u64::MAX,
                        max: MAX_TRANSFER_BYTES,
                    })?;
                }
                if total > MAX_TRANSFER_BYTES {
                    return Err(ProtoError::OutOfLimit {
                        field: "transfer_offer.total_bytes",
                        actual: total,
                        max: MAX_TRANSFER_BYTES,
                    });
                }
                Ok(())
            }
            Self::TransferAccepted(accepted) => {
                if accepted.indices.len() > MAX_TRANSFER_FILES {
                    return Err(ProtoError::OutOfLimit {
                        field: "transfer_accepted.indices",
                        actual: accepted.indices.len() as u64,
                        max: MAX_TRANSFER_FILES as u64,
                    });
                }
                for pair in accepted.indices.windows(2) {
                    if pair[0] >= pair[1] {
                        return Err(ProtoError::InvalidName {
                            reason: "直传接受下标必须严格升序且不重复",
                        });
                    }
                }
                Ok(())
            }
            Self::TransferRejected(rejected) => validate_detail(&rejected.detail),
            Self::TransferAbort(abort) => validate_detail(&abort.detail),
            _ => Ok(()),
        }
    }
}

/// 直传文件名必须是单段协议路径，且不能命中保留排除区 `.localsync`。
fn validate_transfer_name(name: &PathBytes) -> Result<()> {
    if name.segments().count() != 1 {
        return Err(ProtoError::InvalidName {
            reason: "直传文件名必须是单段路径",
        });
    }
    let is_reserved = match name.encoding() {
        crate::path::PathEncoding::Utf8 => std::str::from_utf8(name.as_bytes())
            .is_ok_and(|text| text.eq_ignore_ascii_case(".localsync")),
        crate::path::PathEncoding::Raw => name.as_bytes().eq_ignore_ascii_case(b".localsync"),
    };
    if is_reserved {
        return Err(ProtoError::InvalidName {
            reason: "直传文件名不能是保留的 .localsync",
        });
    }
    Ok(())
}

fn validate_detail(detail: &str) -> Result<()> {
    if detail.len() > MAX_DETAIL_BYTES {
        return Err(ProtoError::OutOfLimit {
            field: "detail",
            actual: detail.len() as u64,
            max: MAX_DETAIL_BYTES as u64,
        });
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{PROTO_VERSION, path::PathBytes};

    fn device(seed: u8) -> DeviceId {
        DeviceId::from_bytes([seed; 32])
    }

    #[test]
    fn peer_name_is_bounded_and_clean() {
        assert!(PeerName::new("笔记本").is_ok());
        assert!(PeerName::new("x".repeat(MAX_PEER_NAME_BYTES)).is_ok());
        assert!(PeerName::new("x".repeat(MAX_PEER_NAME_BYTES + 1)).is_err());
        assert!(PeerName::new("a\nb").is_err());
    }

    #[test]
    fn share_name_is_bounded_and_clean() {
        assert!(ShareName::new("共享文档").is_ok());
        assert!(ShareName::new("x".repeat(MAX_SHARE_NAME_BYTES)).is_ok());
        assert!(ShareName::new("x".repeat(MAX_SHARE_NAME_BYTES + 1)).is_err());
        assert!(ShareName::new("").is_err());
        assert!(ShareName::new("a\nb").is_err());
    }

    #[test]
    fn chunk_over_limit_is_rejected() {
        let entry = ManifestEntry::dir(PathBytes::from_utf8("d").unwrap(), 0);
        let msg = Msg::ManifestChunk(ManifestChunk {
            seq: 0,
            entries: vec![entry; MAX_ENTRIES_PER_CHUNK + 1],
        });
        assert!(matches!(msg.validate(), Err(ProtoError::OutOfLimit { .. })));
    }

    #[test]
    fn oversized_listing_is_rejected() {
        let mapping = MappingInfo {
            mapping_id: MappingId::from_bytes([1; 16]),
            name: ShareName::new("docs").unwrap(),
            generation: 1,
            digest: None,
            state: MappingState::Active,
        };
        let msg = Msg::MappingsListing(MappingsListing {
            mappings: vec![mapping; MAX_MAPPINGS + 1],
        });
        assert!(msg.validate().is_err());
    }

    #[test]
    fn hello_validates() {
        let hello = Msg::Hello(Hello {
            protocol_version: PROTO_VERSION,
            capabilities: Capabilities::STREAMING_MANIFEST,
            device_id: device(1),
            device_name: PeerName::new("桌面").unwrap(),
        });
        assert_eq!(hello.kind(), "Hello");
        assert!(hello.validate().is_ok());
    }

    #[test]
    fn peer_name_changed_roundtrips() {
        let msg = Msg::PeerNameChanged(PeerNameChanged {
            device_name: PeerName::new("工作机").unwrap(),
        });
        assert_eq!(msg.kind(), "PeerNameChanged");
        assert!(msg.validate().is_ok());
        assert_eq!(
            crate::decode_body(&crate::encode_body(&msg).unwrap()).unwrap(),
            msg
        );
    }

    #[test]
    fn pair_confirm_roundtrips() {
        let confirm = Msg::PairConfirm(PairConfirm {
            code_hash: Digest::from_bytes([0x5a; 32]),
        });
        assert_eq!(confirm.kind(), "PairConfirm");
        assert!(confirm.validate().is_ok());
        assert_eq!(
            crate::decode_body(&crate::encode_body(&confirm).unwrap()).unwrap(),
            confirm
        );
    }
    #[test]
    fn transfer_messages_roundtrip_and_validate() {
        let file = TransferFile {
            name: PathBytes::from_utf8("report.pdf").unwrap(),
            size: 3,
            mtime_ns: 42,
            digest: Digest::from_bytes([7; 32]),
        };
        let offer = Msg::TransferOffer(TransferOffer {
            transfer_id: TransferId::from_bytes([9; 16]),
            files: vec![file],
        });
        assert_eq!(offer.kind(), "TransferOffer");
        assert!(offer.validate().is_ok());
        assert_eq!(
            crate::decode_body(&crate::encode_body(&offer).unwrap()).unwrap(),
            offer
        );

        let accepted = Msg::TransferAccepted(TransferAccepted {
            transfer_id: TransferId::from_bytes([9; 16]),
            indices: vec![0],
        });
        assert_eq!(
            crate::decode_body(&crate::encode_body(&accepted).unwrap()).unwrap(),
            accepted
        );
    }

    #[test]
    fn transfer_rejects_path_like_and_reserved_names() {
        let base = TransferFile {
            name: PathBytes::from_utf8("a.txt").unwrap(),
            size: 1,
            mtime_ns: 0,
            digest: Digest::from_bytes([1; 32]),
        };
        for name in ["dir/a.txt", ".localsync", ".LOCALSYNC"] {
            let msg = Msg::TransferOffer(TransferOffer {
                transfer_id: TransferId::from_bytes([1; 16]),
                files: vec![TransferFile {
                    name: PathBytes::from_utf8(name).unwrap(),
                    ..base.clone()
                }],
            });
            assert!(msg.validate().is_err(), "{name}");
        }
        let duplicate = Msg::TransferAccepted(TransferAccepted {
            transfer_id: TransferId::from_bytes([1; 16]),
            indices: vec![1, 1],
        });
        assert!(duplicate.validate().is_err());
    }
}
