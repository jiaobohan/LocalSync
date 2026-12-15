//! 分帧与编解码。
//!
//! 线上格式（`doc/Protocol.md` 第一节）：`u32` 大端长度前缀 + bincode 2 `standard()` 载荷。
//! 解码后必须恰好消耗完载荷，且消息内容必须通过 [`Msg::validate`]。

use serde::Serialize;

use crate::{
    error::{ProtoError, Result},
    message::Msg,
};

/// 单帧载荷上限（8 MiB）。
pub const MAX_CONTROL_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// 长度前缀字节数。
pub const FRAME_HEADER_BYTES: usize = 4;

/// 文件数据帧头字节数（`u32` 大端长度前缀）。
pub const FILE_FRAME_HEADER_BYTES: usize = FRAME_HEADER_BYTES;

/// 文件数据帧载荷上限（1 MiB）。
///
/// 数据面与控制面分离：文件字节不经过 bincode，只由本长度前缀分帧
/// （`doc/Protocol.md` 第六节）。上限同时是接收侧的单次分配上界。
pub const MAX_FILE_CHUNK_BYTES: usize = 1024 * 1024;

/// 编码文件数据帧头。零长度与超过 [`MAX_FILE_CHUNK_BYTES`] 都拒绝。
pub fn encode_file_frame_header(payload_len: usize) -> Result<[u8; FILE_FRAME_HEADER_BYTES]> {
    if payload_len == 0 {
        return Err(ProtoError::EmptyFileFrame);
    }
    if payload_len > MAX_FILE_CHUNK_BYTES {
        return Err(ProtoError::FrameTooLarge {
            size: payload_len,
            max: MAX_FILE_CHUNK_BYTES,
        });
    }
    let len = u32::try_from(payload_len).map_err(|_| ProtoError::FrameTooLarge {
        size: payload_len,
        max: MAX_FILE_CHUNK_BYTES,
    })?;
    Ok(len.to_be_bytes())
}

/// 解码文件数据帧头，返回载荷长度。
pub fn decode_file_frame_header(header: [u8; FILE_FRAME_HEADER_BYTES]) -> Result<usize> {
    let declared = u32::from_be_bytes(header) as usize;
    if declared == 0 {
        return Err(ProtoError::EmptyFileFrame);
    }
    if declared > MAX_FILE_CHUNK_BYTES {
        return Err(ProtoError::FrameTooLarge {
            size: declared,
            max: MAX_FILE_CHUNK_BYTES,
        });
    }
    Ok(declared)
}

/// 计算值编码后的字节长度（分块时用来累计块大小）。
pub fn encoded_len<T: Serialize>(value: &T) -> Result<usize> {
    let bytes = bincode::serde::encode_to_vec(value, bincode::config::standard())?;
    Ok(bytes.len())
}

/// 编码为无长度前缀的载荷，并校验消息内容。
pub fn encode_body(msg: &Msg) -> Result<Vec<u8>> {
    msg.validate()?;
    Ok(bincode::serde::encode_to_vec(
        msg,
        bincode::config::standard(),
    )?)
}

/// 解码载荷，拒绝尾部多余字节与非法的消息内容。
pub fn decode_body(payload: &[u8]) -> Result<Msg> {
    let (msg, consumed): (Msg, usize) =
        bincode::serde::decode_from_slice(payload, bincode::config::standard())?;
    if consumed != payload.len() {
        return Err(ProtoError::TrailingBytes {
            consumed,
            total: payload.len(),
        });
    }
    msg.validate()?;
    Ok(msg)
}

/// 编码一整帧（长度前缀 + 载荷）。
pub fn encode_frame(msg: &Msg) -> Result<Vec<u8>> {
    let body = encode_body(msg)?;
    if body.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtoError::FrameTooLarge {
            size: body.len(),
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }

    let mut frame = Vec::with_capacity(FRAME_HEADER_BYTES + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// 解码一整帧，要求帧内长度与实际载荷严格一致。
pub fn decode_frame(frame: &[u8]) -> Result<Msg> {
    if frame.len() < FRAME_HEADER_BYTES {
        return Err(ProtoError::TruncatedFrame {
            needed: FRAME_HEADER_BYTES,
            available: frame.len(),
        });
    }

    let declared = declared_len(&frame[..FRAME_HEADER_BYTES]);
    if declared > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtoError::FrameTooLarge {
            size: declared,
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }

    let actual = frame.len() - FRAME_HEADER_BYTES;
    if actual != declared {
        return Err(ProtoError::FrameLengthMismatch { declared, actual });
    }

    decode_body(&frame[FRAME_HEADER_BYTES..])
}

/// 增量帧缓冲：喂入任意切分的字节流，逐帧取出消息。
///
/// 用于测试与 M1 的流读取；内存上界由长度前缀与 [`MAX_CONTROL_FRAME_BYTES`] 保证。
#[derive(Debug, Default)]
pub struct FrameBuffer {
    buffer: Vec<u8>,
}

impl FrameBuffer {
    /// 空缓冲。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前缓冲的未完成字节数。
    #[must_use]
    pub fn pending_bytes(&self) -> usize {
        self.buffer.len()
    }

    /// 喂入字节；声明长度超限时立即失败，不继续缓存。
    pub fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= FRAME_HEADER_BYTES {
            let declared = declared_len(&self.buffer[..FRAME_HEADER_BYTES]);
            if declared > MAX_CONTROL_FRAME_BYTES {
                return Err(ProtoError::FrameTooLarge {
                    size: declared,
                    max: MAX_CONTROL_FRAME_BYTES,
                });
            }
        }
        Ok(())
    }

    /// 取出一帧；数据不足时返回 `Ok(None)`。
    pub fn next_frame(&mut self) -> Result<Option<Msg>> {
        if self.buffer.len() < FRAME_HEADER_BYTES {
            return Ok(None);
        }

        let declared = declared_len(&self.buffer[..FRAME_HEADER_BYTES]);
        if declared > MAX_CONTROL_FRAME_BYTES {
            return Err(ProtoError::FrameTooLarge {
                size: declared,
                max: MAX_CONTROL_FRAME_BYTES,
            });
        }

        let total = FRAME_HEADER_BYTES + declared;
        if self.buffer.len() < total {
            return Ok(None);
        }

        let msg = decode_body(&self.buffer[FRAME_HEADER_BYTES..total])?;
        self.buffer.drain(..total);
        Ok(Some(msg))
    }
}

fn declared_len(header: &[u8]) -> usize {
    let mut bytes = [0_u8; FRAME_HEADER_BYTES];
    bytes.copy_from_slice(header);
    u32::from_be_bytes(bytes) as usize
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::{
        PROTO_VERSION,
        id::{DeviceId, Digest, MappingId},
        manifest::{EntryKind, ManifestEntry},
        message::*,
        path::PathBytes,
        version::Capabilities,
    };

    fn path(value: &str) -> PathBytes {
        PathBytes::from_utf8(value).unwrap()
    }

    fn samples() -> Vec<Msg> {
        let mapping_id = MappingId::from_bytes([7; 16]);
        let digest = Digest::from_bytes([9; 32]);
        let mut entry = ManifestEntry::file(path("a/b.txt"), 42, 1_700_000_000, digest);
        entry.file_id = Some(crate::manifest::FileId(12345));

        vec![
            Msg::Hello(Hello {
                protocol_version: PROTO_VERSION,
                capabilities: Capabilities::STREAMING_MANIFEST.union(Capabilities::DIRTY_HINTS),
                device_id: DeviceId::from_bytes([1; 32]),
                device_name: PeerName::new("桌面机").unwrap(),
            }),
            Msg::HelloAck(HelloAck {
                protocol_version: PROTO_VERSION,
                capabilities: Capabilities::STREAMING_MANIFEST,
                device_id: DeviceId::from_bytes([2; 32]),
                device_name: PeerName::new("phone").unwrap(),
            }),
            Msg::Fault(Fault {
                code: FaultCode::PathRejected,
                detail: "路径非法".to_owned(),
            }),
            Msg::Bye(Bye {
                reason: ByeReason::SessionEnd,
            }),
            Msg::MappingsGet(MappingsGet),
            Msg::MappingsListing(MappingsListing {
                mappings: vec![MappingInfo {
                    mapping_id,
                    name: ShareName::new("docs").unwrap(),
                    generation: 3,
                    digest: Some(digest),
                    state: MappingState::GrantRevoked,
                }],
            }),
            Msg::ManifestOpen(ManifestOpen {
                mapping_id,
                known_generation: Some(3),
                known_digest: Some(digest),
            }),
            Msg::ManifestNotModified(ManifestNotModified {
                mapping_id,
                generation: 3,
            }),
            Msg::ManifestBegin(ManifestBegin {
                mapping_id,
                generation: 4,
                entry_count: 2,
                total_bytes: 42,
                digest,
            }),
            Msg::ManifestChunk(ManifestChunk {
                seq: 0,
                entries: vec![ManifestEntry::dir(path("a"), 1), entry],
            }),
            Msg::ManifestEnd(ManifestEnd {
                mapping_id,
                generation: 4,
                digest,
                chunk_count: 1,
            }),
            Msg::FileOpen(FileOpen {
                mapping_id,
                path: path("a/b.txt"),
                known_size: Some(1024),
            }),
            Msg::FileAccept(FileAccept {
                offset: 1024,
                total_size: 2048,
                mtime_ns: -1,
                digest,
            }),
            Msg::FileDone(FileDone {
                received_bytes: 1024,
            }),
            Msg::FileAbort(FileAbort {
                code: FaultCode::Aborted,
                detail: "用户取消".to_owned(),
            }),
            Msg::ChangesHint(ChangesHint {
                mapping_id,
                generation: 4,
                paths: vec![path("a/b.txt"), path("c")],
            }),
            Msg::MappingsChanged(MappingsChanged),
            Msg::PeerNameChanged(PeerNameChanged {
                device_name: PeerName::new("新名字").unwrap(),
            }),
        ]
    }

    #[test]
    fn every_variant_roundtrips_through_a_frame() {
        let all = samples();
        assert_eq!(all.len(), 18, "消息表应有 18 个变体");

        for msg in &all {
            let frame = encode_frame(msg).unwrap();
            let declared = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
            assert_eq!(declared, frame.len() - FRAME_HEADER_BYTES);

            let decoded = decode_frame(&frame).unwrap();
            assert_eq!(&decoded, msg, "{} 往返不一致", msg.kind());
        }
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let frame = encode_frame(&Msg::MappingsGet(MappingsGet)).unwrap();
        let mut body = frame[FRAME_HEADER_BYTES..].to_vec();
        body.push(0);

        let mut padded = (body.len() as u32).to_be_bytes().to_vec();
        padded.extend_from_slice(&body);
        assert!(matches!(
            decode_frame(&padded),
            Err(ProtoError::TrailingBytes { .. })
        ));
    }

    #[test]
    fn file_frame_header_roundtrips_and_rejects_bad_lengths() {
        let header = encode_file_frame_header(MAX_FILE_CHUNK_BYTES).unwrap();
        assert_eq!(
            decode_file_frame_header(header).unwrap(),
            MAX_FILE_CHUNK_BYTES
        );

        assert!(matches!(
            encode_file_frame_header(0),
            Err(ProtoError::EmptyFileFrame)
        ));
        assert!(matches!(
            encode_file_frame_header(MAX_FILE_CHUNK_BYTES + 1),
            Err(ProtoError::FrameTooLarge { .. })
        ));
        assert!(matches!(
            decode_file_frame_header([0, 0, 0, 0]),
            Err(ProtoError::EmptyFileFrame)
        ));
        assert!(matches!(
            decode_file_frame_header((MAX_FILE_CHUNK_BYTES as u32 + 1).to_be_bytes()),
            Err(ProtoError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn oversize_frame_is_rejected_before_allocating() {
        let mut buffer = FrameBuffer::new();
        let header = ((MAX_CONTROL_FRAME_BYTES + 1) as u32).to_be_bytes();
        assert!(matches!(
            buffer.feed(&header),
            Err(ProtoError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn truncated_frame_is_rejected() {
        let frame = encode_frame(&Msg::MappingsGet(MappingsGet)).unwrap();
        assert!(matches!(
            decode_frame(&frame[..FRAME_HEADER_BYTES]),
            Err(ProtoError::FrameLengthMismatch { .. })
        ));
        assert!(matches!(
            decode_frame(&frame[..2]),
            Err(ProtoError::TruncatedFrame { .. })
        ));
    }

    #[test]
    fn frame_buffer_handles_byte_by_byte_delivery() {
        let messages = samples();
        let mut stream = Vec::new();
        for msg in &messages {
            stream.extend_from_slice(&encode_frame(msg).unwrap());
        }

        let mut buffer = FrameBuffer::new();
        let mut decoded = Vec::new();
        for byte in &stream {
            buffer.feed(std::slice::from_ref(byte)).unwrap();
            while let Some(msg) = buffer.next_frame().unwrap() {
                decoded.push(msg);
            }
        }

        assert_eq!(buffer.pending_bytes(), 0);
        assert_eq!(decoded, messages);
    }

    #[test]
    fn dir_entry_with_hash_is_rejected_on_decode() {
        // 对端伪造：目录条目带 hash，解码必须拒绝。
        let bogus = ManifestChunk {
            seq: 0,
            entries: vec![ManifestEntry {
                path: PathBytes::from_utf8("d").unwrap(),
                kind: EntryKind::Dir,
                size: 0,
                mtime_ns: 0,
                hash: Some(Digest::from_bytes([1; 32])),
                file_id: None,
            }],
        };
        let body =
            bincode::serde::encode_to_vec(Msg::ManifestChunk(bogus), bincode::config::standard())
                .unwrap();
        assert!(matches!(
            decode_body(&body),
            Err(ProtoError::InvalidEntry { .. })
        ));
    }
}
