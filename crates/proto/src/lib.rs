//! LocalSync 协议契约。
//!
//! 本 crate 只放"线上字节长什么样"：消息、编解码、路径编码、版本与能力协商。
//! 不依赖任何内部模块，不含业务判定（差异分类在 `diff`，会话在 `engine`），
//! 也不实现哈希（`Digest` 只是 32 字节不透明值，哈希归 `fs`）。
//!
//! 规格文件：`doc/Protocol.md`。

#![forbid(unsafe_code)]
// 测试与夹具允许直接 unwrap：失败即测试失败，不会进入生产路径。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod codec;
pub mod error;
pub mod id;
pub mod manifest;
pub mod message;
pub mod path;
pub mod version;

pub use codec::{
    FILE_FRAME_HEADER_BYTES, FRAME_HEADER_BYTES, FrameBuffer, MAX_CONTROL_FRAME_BYTES,
    MAX_FILE_CHUNK_BYTES, decode_body, decode_file_frame_header, decode_frame, encode_body,
    encode_file_frame_header, encode_frame,
};
pub use error::{PathError, ProtoError, Result};
pub use id::{DeviceId, Digest, MappingId, SessionId, TransferId};
pub use manifest::{
    ChunkLimits, EntryKind, FileId, MANIFEST_DIGEST_DOMAIN, MAX_CHUNK_BYTES, MAX_ENTRIES_PER_CHUNK,
    MAX_MANIFEST_BYTES, MAX_MANIFEST_ENTRIES, ManifestChunker, ManifestEntry, canonical_entry_len,
    chunk_all, encode_canonical_entry,
};
pub use message::{
    Bye, ByeReason, ChangesHint, Fault, FaultCode, FileAbort, FileAccept, FileDone, FileOpen,
    Hello, HelloAck, MAX_DETAIL_BYTES, MAX_HINT_PATHS, MAX_MAPPINGS, MAX_PEER_NAME_BYTES,
    MAX_SHARE_NAME_BYTES, MAX_TRANSFER_BYTES, MAX_TRANSFER_FILES, ManifestBegin, ManifestChunk,
    ManifestEnd, ManifestNotModified, ManifestOpen, MappingInfo, MappingState, MappingsChanged,
    MappingsGet, MappingsListing, Msg, PairConfirm, PeerName, PeerNameChanged, ShareName, SyncMode,
    TransferAbort, TransferAccepted, TransferFile, TransferFileDone, TransferFileStart,
    TransferOffer, TransferRejected,
};
pub use path::{PathBytes, PathEncoding, PathKey, PathStyle};
pub use version::{Capabilities, PROTO_VERSION, negotiate, verify_agreement};
