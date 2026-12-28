//! 版本与能力位协商（见 `doc/Protocol.md` 第二节）。
//!
//! v1 只接受精确相等的 `proto_version`；能力位取交集，缺少必需位即拒绝。

use std::fmt;

use crate::error::{ProtoError, Result};

/// 当前协议版本。
pub const PROTO_VERSION: u16 = 2;

/// 能力位图（`u64`）。未定义位由发送方置 0，接收方忽略。
#[derive(Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Capabilities(u64);

impl Capabilities {
    /// 空能力集。
    pub const NONE: Self = Self(0);

    /// 支持流式清单（`ManifestBegin/Chunk/End`）。M3 落地，是唯一必需位。
    pub const STREAMING_MANIFEST: Self = Self(1 << 0);

    /// 支持按代数 + 摘要跳过清单交换（`ManifestNotModified`）。
    pub const MANIFEST_SKIP: Self = Self(1 << 1);

    /// 支持流内 offset 续传（`FileAccept.offset`）。
    pub const RESUME_OFFSET: Self = Self(1 << 2);

    /// 支持 `ChangesHint` 增量告知。
    pub const DIRTY_HINTS: Self = Self(1 << 3);

    /// 清单携带 `file_id`（二期，v1 恒 0）。
    pub const FILE_ID: Self = Self(1 << 4);

    /// 二期分块哈希（v1 恒 0）。
    pub const CHUNKED_HASH: Self = Self(1 << 5);

    /// 请求流水线：拉取方可以连续发多条 `FileOpen` 而不再等上一条的 `FileDone`。
    ///
    /// 只有双方都声明时拉取方才预取；对端未声明时退回逐文件往返（见
    /// `doc/Protocol.md` 第六节）。
    pub const PIPELINED_TRANSFER: Self = Self(1 << 6);

    /// 支持 `MappingsChanged` 事件：共享 / 映射变更后主动告诉对端重新对账。
    ///
    /// 只有双方都声明时才发送；对端未声明时新变更仍在下一轮会话对账时到达。
    pub const MAPPINGS_NOTIFY: Self = Self(1 << 7);

    /// 支持 `PeerNameChanged` 事件：本端改名后通知当前会话的对端更新展示名。
    ///
    /// 只有双方都声明时才发送；对端未声明时新名字在下次握手的 `Hello` 到达。
    pub const PEER_NAME_NOTIFY: Self = Self(1 << 8);

    /// 支持不依赖共享目录的临时直传（`Transfer*` 消息）。
    ///
    /// 只有双方都声明时才允许发送 `TransferOffer`；旧对端不会收到这类消息。
    pub const FILE_TRANSFER: Self = Self(1 << 9);

    /// 本版本定义的全部位。
    pub const SUPPORTED: Self = Self((1 << 10) - 1);

    /// 必需位：对端缺失任一必需位即拒绝连接。
    pub const REQUIRED: Self = Self::STREAMING_MANIFEST;

    /// 原始位图。
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// 从位图构造，保留未定义位（`Debug` 会显示为 `UNKNOWN`）。
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// `self` 是否包含 `other` 的全部位。
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// 交集。
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// 并集。
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// 本端声明、但对端缺失的必需位。
    #[must_use]
    pub const fn missing_required(self, peer: Self) -> Self {
        self.intersection(Self::REQUIRED)
            .intersection(Self::from_bits(!peer.0))
    }
}

impl fmt::Debug for Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NAMED: [(u64, &str); 10] = [
            (Capabilities::STREAMING_MANIFEST.0, "STREAMING_MANIFEST"),
            (Capabilities::MANIFEST_SKIP.0, "MANIFEST_SKIP"),
            (Capabilities::RESUME_OFFSET.0, "RESUME_OFFSET"),
            (Capabilities::DIRTY_HINTS.0, "DIRTY_HINTS"),
            (Capabilities::FILE_ID.0, "FILE_ID"),
            (Capabilities::CHUNKED_HASH.0, "CHUNKED_HASH"),
            (Capabilities::PIPELINED_TRANSFER.0, "PIPELINED_TRANSFER"),
            (Capabilities::MAPPINGS_NOTIFY.0, "MAPPINGS_NOTIFY"),
            (Capabilities::PEER_NAME_NOTIFY.0, "PEER_NAME_NOTIFY"),
            (Capabilities::FILE_TRANSFER.0, "FILE_TRANSFER"),
        ];

        let mut list = f.debug_list();
        for (bit, name) in NAMED {
            if self.0 & bit != 0 {
                list.entry(&name);
            }
        }
        let unknown = self.0 & !Self::SUPPORTED.0;
        if unknown != 0 {
            list.entry(&format_args!("UNKNOWN({unknown:#x})"));
        }
        list.finish()
    }
}

/// 用本端与对端的声明计算协商结果。
///
/// 规则：版本必须相等；对端必须包含本端要求的全部必需位；结果为三者交集。
pub fn negotiate(
    local_version: u16,
    local: Capabilities,
    peer_version: u16,
    peer: Capabilities,
) -> Result<Capabilities> {
    if local_version != PROTO_VERSION || peer_version != PROTO_VERSION {
        return Err(ProtoError::VersionMismatch {
            local: local_version,
            peer: peer_version,
        });
    }

    let missing = local.missing_required(peer);
    if missing.bits() != 0 {
        return Err(ProtoError::MissingCapability { missing });
    }

    Ok(local
        .intersection(peer)
        .intersection(Capabilities::SUPPORTED))
}

/// 校验对端回显的协商结果与本端复算值一致。
///
/// 避免两端各算一遍却得到不同交集（中间篡改或实现错误）。
pub fn verify_agreement(expected: Capabilities, actual: Capabilities) -> Result<()> {
    if expected == actual {
        Ok(())
    } else {
        Err(ProtoError::CapabilityEchoMismatch { expected, actual })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Capabilities {
        Capabilities::STREAMING_MANIFEST
            .union(Capabilities::MANIFEST_SKIP)
            .union(Capabilities::RESUME_OFFSET)
            .union(Capabilities::DIRTY_HINTS)
    }

    #[test]
    fn mappings_notify_is_optional_and_negotiated_by_intersection() {
        let local = Capabilities::STREAMING_MANIFEST.union(Capabilities::MAPPINGS_NOTIFY);
        // 旧对端未声明：新会话不对它发 MappingsChanged，变更仍靠下一次对账到达。
        let old_peer = Capabilities::STREAMING_MANIFEST;
        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, old_peer).unwrap();
        assert!(!agreed.contains(Capabilities::MAPPINGS_NOTIFY));

        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, local).unwrap();
        assert!(agreed.contains(Capabilities::MAPPINGS_NOTIFY));
    }

    #[test]
    fn peer_name_notify_is_optional_and_negotiated_by_intersection() {
        let local = Capabilities::STREAMING_MANIFEST.union(Capabilities::PEER_NAME_NOTIFY);
        let old_peer = Capabilities::STREAMING_MANIFEST;
        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, old_peer).unwrap();
        assert!(!agreed.contains(Capabilities::PEER_NAME_NOTIFY));

        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, local).unwrap();
        assert!(agreed.contains(Capabilities::PEER_NAME_NOTIFY));
    }

    #[test]
    fn pipelined_transfer_is_optional_and_negotiated_by_intersection() {
        let local = Capabilities::STREAMING_MANIFEST.union(Capabilities::PIPELINED_TRANSFER);
        // 对端未声明：协商结果不含该位，拉取方据此退回逐文件往返。
        let old_peer = Capabilities::STREAMING_MANIFEST;
        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, old_peer).unwrap();
        assert!(!agreed.contains(Capabilities::PIPELINED_TRANSFER));

        // 双方都声明：保留该位。
        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, local).unwrap();
        assert!(agreed.contains(Capabilities::PIPELINED_TRANSFER));

        // 位图之外的能力位一律剔除（向前兼容）。
        let unknown = Capabilities::from_bits(1 << 40);
        let agreed = negotiate(
            PROTO_VERSION,
            local.union(unknown),
            PROTO_VERSION,
            local.union(unknown),
        )
        .unwrap();
        assert_eq!(agreed, local);
    }

    #[test]
    fn negotiate_intersects() {
        let local = full();
        let peer = Capabilities::STREAMING_MANIFEST.union(Capabilities::RESUME_OFFSET);
        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, peer).unwrap();
        assert_eq!(
            agreed,
            Capabilities::STREAMING_MANIFEST.union(Capabilities::RESUME_OFFSET)
        );
    }

    #[test]
    fn negotiate_rejects_version_mismatch() {
        let caps = Capabilities::STREAMING_MANIFEST;
        let err = negotiate(PROTO_VERSION, caps, PROTO_VERSION + 1, caps).unwrap_err();
        assert!(matches!(err, ProtoError::VersionMismatch { .. }));
    }

    #[test]
    fn negotiate_rejects_missing_required_bit() {
        let err = negotiate(
            PROTO_VERSION,
            capa_streaming(),
            PROTO_VERSION,
            Capabilities::NONE,
        )
        .unwrap_err();
        match err {
            ProtoError::MissingCapability { missing } => {
                assert_eq!(missing, Capabilities::STREAMING_MANIFEST);
            }
            other => panic!("期望 MissingCapability，实际 {other:?}"),
        }
    }

    fn capa_streaming() -> Capabilities {
        Capabilities::STREAMING_MANIFEST
    }

    #[test]
    fn unknown_bits_are_masked_from_agreement() {
        let local = Capabilities::STREAMING_MANIFEST;
        let peer = Capabilities::from_bits(Capabilities::STREAMING_MANIFEST.bits() | (1 << 40));
        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, peer).unwrap();
        assert_eq!(agreed, Capabilities::STREAMING_MANIFEST);
    }

    #[test]
    fn verify_agreement_detects_tampering() {
        let expected = Capabilities::STREAMING_MANIFEST;
        let actual = Capabilities::STREAMING_MANIFEST.union(Capabilities::DIRTY_HINTS);
        assert!(verify_agreement(expected, actual).is_err());
        assert!(verify_agreement(expected, expected).is_ok());
    }

    #[test]
    fn debug_lists_names() {
        let text = format!(
            "{:?}",
            Capabilities::STREAMING_MANIFEST.union(Capabilities::RESUME_OFFSET)
        );
        assert!(text.contains("STREAMING_MANIFEST"));
        assert!(text.contains("RESUME_OFFSET"));
        assert!(!text.contains("DIRTY_HINTS"));
    }
    #[test]
    fn file_transfer_is_optional_and_negotiated_by_intersection() {
        let local = Capabilities::STREAMING_MANIFEST.union(Capabilities::FILE_TRANSFER);
        let old_peer = Capabilities::STREAMING_MANIFEST;
        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, old_peer).unwrap();
        assert!(!agreed.contains(Capabilities::FILE_TRANSFER));

        let agreed = negotiate(PROTO_VERSION, local, PROTO_VERSION, local).unwrap();
        assert!(agreed.contains(Capabilities::FILE_TRANSFER));
    }
}
