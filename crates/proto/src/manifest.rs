//! 清单条目与分块（见 `doc/Protocol.md` 第四节）。
//!
//! 分块上限（512 条 / 1 MiB）在这里定义，`transport` 只负责按块发送并施加背压；
//! 清单摘要由 `fs` 计算，本模块承载 32 字节结果与**规范编码**
//! （[`encode_canonical_entry`]，摘要输入的唯一实现）。

use crate::{
    codec::encoded_len,
    error::{ProtoError, Result},
    id::Digest,
    path::PathBytes,
};

/// 每块条目数上限。
pub const MAX_ENTRIES_PER_CHUNK: usize = 512;
/// 每块编码字节上限（1 MiB）。
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
/// 单份清单条目数上限。
pub const MAX_MANIFEST_ENTRIES: u64 = 1_000_000;
/// 单份清单总字节上限（1 TiB）。
pub const MAX_MANIFEST_BYTES: u64 = 1 << 40;
/// 每块的固定开销预算（`seq`、变长头、长度前缀）。
pub const CHUNK_OVERHEAD_BUDGET: usize = 64;

/// 条目类型。链接不同步，未知类型在解码阶段即失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum EntryKind {
    /// 普通文件。
    File = 0,
    /// 目录。
    Dir = 1,
}

/// 文件系统内部标识（`inode` 或 NTFS file ID），二期用于识别重命名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct FileId(pub u128);

/// 清单条目。
///
/// 字段顺序即线上顺序，只允许在末尾追加。`dir` 条目 `size` 恒为 0 且无 `hash`。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestEntry {
    /// 相对映射根的协议路径。
    pub path: PathBytes,
    /// 文件或目录。
    pub kind: EntryKind,
    /// 文件字节数；目录为 0。
    pub size: u64,
    /// 修改时间，Unix 纪元纳秒（不信任跨设备时钟；本地缓存只在 size + mtime 精确匹配时复用哈希）。
    pub mtime_ns: i64,
    /// 文件内容哈希；目录为 `None`。空文件的哈希是空内容的 BLAKE3。
    pub hash: Option<Digest>,
    /// 二期预留；v1 恒为 `None`。
    pub file_id: Option<FileId>,
}

impl ManifestEntry {
    /// 构造文件条目。
    #[must_use]
    pub fn file(path: PathBytes, size: u64, mtime_ns: i64, hash: Digest) -> Self {
        Self {
            path,
            kind: EntryKind::File,
            size,
            mtime_ns,
            hash: Some(hash),
            file_id: None,
        }
    }

    /// 构造目录条目。
    #[must_use]
    pub fn dir(path: PathBytes, mtime_ns: i64) -> Self {
        Self {
            path,
            kind: EntryKind::Dir,
            size: 0,
            mtime_ns,
            hash: None,
            file_id: None,
        }
    }

    /// 是否为目录。
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    /// 校验条目自洽性（对端输入不可信，解码后必检）。
    pub fn validate(&self) -> Result<()> {
        match self.kind {
            EntryKind::Dir => {
                if self.size != 0 {
                    return Err(ProtoError::InvalidEntry {
                        reason: "目录条目的 size 必须为 0",
                    });
                }
                if self.hash.is_some() {
                    return Err(ProtoError::InvalidEntry {
                        reason: "目录条目不得携带 hash",
                    });
                }
            }
            EntryKind::File => {
                if self.hash.is_none() {
                    return Err(ProtoError::InvalidEntry {
                        reason: "文件条目必须携带 hash",
                    });
                }
            }
        }
        Ok(())
    }
}

/// 清单摘要的规范编码域分隔串。
///
/// 摘要是 BLAKE3(`DOMAIN ‖ 逐条规范编码`)，条目顺序为**路径原始字节升序**
/// （不是平台归一化键：归一化键随平台折叠大小写，跨平台无法复现同一顺序）。
/// 本 crate 只定义编码，不实现哈希（哈希归 `fs`）。
/// 规格：`doc/Protocol.md`「清单摘要」。
pub const MANIFEST_DIGEST_DOMAIN: &[u8] = b"localsync.manifest.v1\0";

/// 把一条清单条目写入规范编码（摘要输入）。
///
/// 编码只含内容语义，不含 `PathBytes` 的编码标记：同一字节序列就是同一路径。
/// 字段顺序固定，任何改动都必须升级 [`MANIFEST_DIGEST_DOMAIN`]。
pub fn encode_canonical_entry(entry: &ManifestEntry, out: &mut Vec<u8>) {
    out.push(entry.kind as u8);
    out.extend_from_slice(&(entry.path.len() as u32).to_le_bytes());
    out.extend_from_slice(entry.path.as_bytes());
    out.extend_from_slice(&entry.size.to_le_bytes());
    out.extend_from_slice(&entry.mtime_ns.to_le_bytes());
    match entry.hash {
        Some(digest) => {
            out.push(1);
            out.extend_from_slice(digest.as_bytes());
        }
        None => out.push(0),
    }
    match entry.file_id {
        Some(FileId(value)) => {
            out.push(1);
            out.extend_from_slice(&value.to_le_bytes());
        }
        None => out.push(0),
    }
}

/// 规范条目编码的字节长度（用于预算）。
#[must_use]
pub fn canonical_entry_len(entry: &ManifestEntry) -> usize {
    1 + 4
        + entry.path.len()
        + 8
        + 8
        + 1
        + entry.hash.map_or(0, |_| 32)
        + 1
        + entry.file_id.map_or(0, |_| 16)
}

/// 分块上限。默认值见 [`MAX_ENTRIES_PER_CHUNK`] 与 [`MAX_CHUNK_BYTES`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLimits {
    /// 每块最多条目数。
    pub max_entries: usize,
    /// 每块最多编码字节数。
    pub max_bytes: usize,
}

impl Default for ChunkLimits {
    fn default() -> Self {
        Self {
            max_entries: MAX_ENTRIES_PER_CHUNK,
            max_bytes: MAX_CHUNK_BYTES,
        }
    }
}

/// 流式分块器：逐条喂入，满块即吐出，不把整棵目录树放进内存。
#[derive(Debug)]
pub struct ManifestChunker {
    limits: ChunkLimits,
    pending: Vec<ManifestEntry>,
    pending_bytes: usize,
}

impl ManifestChunker {
    /// 用指定上限创建。
    pub fn new(limits: ChunkLimits) -> Result<Self> {
        if limits.max_entries == 0 || limits.max_bytes <= CHUNK_OVERHEAD_BUDGET {
            return Err(ProtoError::InvalidChunkLimits {
                max_entries: limits.max_entries,
                max_bytes: limits.max_bytes,
            });
        }
        Ok(Self {
            limits,
            pending: Vec::with_capacity(limits.max_entries.min(MAX_ENTRIES_PER_CHUNK)),
            pending_bytes: 0,
        })
    }

    /// 当前块内待发条目数。
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// 喂入一条条目；若触发满块，返回已满的一块。
    ///
    /// 单条条目若自身就超过 `max_bytes`，返回 [`ProtoError::EntryTooLarge`]，
    /// 绝不拆条目。
    pub fn push(&mut self, entry: ManifestEntry) -> Result<Option<Vec<ManifestEntry>>> {
        entry.validate()?;
        let entry_bytes = encoded_len(&entry)?;
        if entry_bytes + CHUNK_OVERHEAD_BUDGET > self.limits.max_bytes {
            return Err(ProtoError::EntryTooLarge {
                size: entry_bytes,
                max: self.limits.max_bytes,
            });
        }

        let would_overflow = !self.pending.is_empty()
            && (self.pending.len() >= self.limits.max_entries
                || self.pending_bytes + entry_bytes + CHUNK_OVERHEAD_BUDGET
                    > self.limits.max_bytes);

        let flushed = if would_overflow {
            Some(self.take())
        } else {
            None
        };

        self.pending.push(entry);
        self.pending_bytes += entry_bytes;
        Ok(flushed)
    }

    /// 取出最后一块（可能为空）。
    pub fn finish(&mut self) -> Option<Vec<ManifestEntry>> {
        if self.pending.is_empty() {
            None
        } else {
            Some(self.take())
        }
    }

    fn take(&mut self) -> Vec<ManifestEntry> {
        self.pending_bytes = 0;
        std::mem::take(&mut self.pending)
    }
}

/// 一次性切分（测试与小块清单用）；大清单请用 [`ManifestChunker`]。
pub fn chunk_all(
    entries: &[ManifestEntry],
    limits: ChunkLimits,
) -> Result<Vec<Vec<ManifestEntry>>> {
    let mut chunker = ManifestChunker::new(limits)?;
    let mut chunks = Vec::new();
    for entry in entries {
        if let Some(chunk) = chunker.push(entry.clone())? {
            chunks.push(chunk);
        }
    }
    if let Some(chunk) = chunker.finish() {
        chunks.push(chunk);
    }
    Ok(chunks)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::path::PathBytes;

    fn digest(seed: u8) -> Digest {
        Digest::from_bytes([seed; 32])
    }

    fn entry(index: usize) -> ManifestEntry {
        ManifestEntry::file(
            PathBytes::from_utf8(&format!("dir/file-{index:05}.bin")).unwrap(),
            index as u64 * 1024,
            1_700_000_000_000_000_000 + index as i64,
            digest((index % 251) as u8),
        )
    }

    #[test]
    fn validate_rejects_inconsistent_entries() {
        let mut dir = ManifestEntry::dir(PathBytes::from_utf8("d").unwrap(), 0);
        assert!(dir.validate().is_ok());

        dir.size = 1;
        assert!(dir.validate().is_err());

        let mut dir = ManifestEntry::dir(PathBytes::from_utf8("d").unwrap(), 0);
        dir.hash = Some(digest(1));
        assert!(dir.validate().is_err());

        let mut file = entry(0);
        file.hash = None;
        assert!(file.validate().is_err());
    }

    #[test]
    fn chunks_respect_entry_limit() {
        let entries: Vec<_> = (0..1200).map(entry).collect();
        let chunks = chunk_all(&entries, ChunkLimits::default()).unwrap();
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), MAX_ENTRIES_PER_CHUNK);
        assert_eq!(chunks[1].len(), MAX_ENTRIES_PER_CHUNK);
        assert_eq!(chunks[2].len(), 1200 - 2 * MAX_ENTRIES_PER_CHUNK);

        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, 1200);
    }

    #[test]
    fn chunks_respect_byte_limit() {
        let limits = ChunkLimits {
            max_entries: MAX_ENTRIES_PER_CHUNK,
            max_bytes: 1024,
        };
        let entries: Vec<_> = (0..64).map(entry).collect();
        let chunks = chunk_all(&entries, limits).unwrap();
        for chunk in &chunks {
            let bytes = encoded_len(chunk).unwrap();
            assert!(bytes <= 1024, "块编码 {bytes} 字节超过上限");
        }
        assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), 64);
    }

    #[test]
    fn oversized_entry_is_rejected() {
        let limits = ChunkLimits {
            max_entries: 8,
            max_bytes: 128,
        };
        let mut chunker = ManifestChunker::new(limits).unwrap();
        let mut entry = entry(0);
        entry.path = PathBytes::from_utf8(&"a".repeat(200)).unwrap();
        assert!(matches!(
            chunker.push(entry),
            Err(ProtoError::EntryTooLarge { .. })
        ));
    }

    #[test]
    fn empty_manifest_has_no_chunks() {
        let entries: Vec<ManifestEntry> = Vec::new();
        assert!(
            chunk_all(&entries, ChunkLimits::default())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn invalid_limits_are_rejected() {
        assert!(
            ManifestChunker::new(ChunkLimits {
                max_entries: 0,
                max_bytes: 1024
            })
            .is_err()
        );
        assert!(
            ManifestChunker::new(ChunkLimits {
                max_entries: 8,
                max_bytes: 0
            })
            .is_err()
        );
    }

    #[test]
    fn file_id_roundtrips_through_codec() {
        // 二期字段：确认 u128 在当前 bincode 配置下可编解码、不变形。
        let mut entry = entry(1);
        entry.file_id = Some(FileId(u128::MAX - 7));
        let bytes = bincode::serde::encode_to_vec(&entry, bincode::config::standard()).unwrap();
        let (decoded, used): (ManifestEntry, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(decoded, entry);
    }
}
