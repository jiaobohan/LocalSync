//! 清单来源抽象与 M3 夹具。
//!
//! `ManifestSource` 由 `engine` 定义、M4 的 `fs` 扫描结果实现；本模块只负责
//! "某条映射当前代数 / 摘要 / 条目流"的接口与测试夹具。
//!
//! 注意：M3 **不计算哈希**（`doc/Roadmap.md` M3 边界）。夹具摘要只是确定性的
//! 32 字节值，不是 BLAKE3；真正的规范摘要重算在 M4 由 `fs` 接入。

use localsync_proto::{Digest, ManifestEntry, MappingId, PathBytes};
use localsync_store::MappingRecord;

use crate::ManifestSourceError;

/// 清单头部：代数、摘要与总量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestHeader {
    /// 目录代数。
    pub generation: u64,
    /// 整份清单摘要（M3 夹具值，M4 为 BLAKE3）。
    pub digest: Digest,
    /// 条目总数（文件 + 目录）。
    pub entry_count: u64,
    /// 文件总字节数（目录不计）。
    pub total_bytes: u64,
}

/// 清单来源。M4 由 `fs` 实现；M3 用 [`FixtureManifestSource`]。
pub trait ManifestSource: Send + Sync {
    /// 当前清单头部；尚未扫描完成时返回 `None`。
    fn header(&self, mapping: &MappingRecord) -> Option<ManifestHeader>;

    /// 打开条目流；返回 `None` 表示清单尚未就绪。
    fn stream(&self, mapping: &MappingRecord) -> Option<Box<dyn ManifestStream + Send>>;
}

/// 逐条读取清单。实现者不得把整棵目录树一次性放进内存。
pub trait ManifestStream: Send {
    /// 与 [`ManifestSource::header`] 返回相同值。
    fn header(&self) -> ManifestHeader;

    /// 取下一条；结束返回 `None`。
    fn next_entry(&mut self) -> std::result::Result<Option<ManifestEntry>, ManifestSourceError>;
}

/// 不提供任何清单：M3 未传夹具时的默认实现。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoManifestSource;

impl ManifestSource for NoManifestSource {
    fn header(&self, _mapping: &MappingRecord) -> Option<ManifestHeader> {
        None
    }

    fn stream(&self, _mapping: &MappingRecord) -> Option<Box<dyn ManifestStream + Send>> {
        None
    }
}

/// M3 夹具：为任意映射生成确定性的合成清单。
///
/// 仅用于验证清单交换协议与内存行为，不代表真实目录。真实扫描在 M4 落地。
#[derive(Debug, Clone)]
pub struct FixtureManifestSource {
    generation: u64,
    entries: u64,
    total_bytes: u64,
}

impl FixtureManifestSource {
    /// 创建夹具。`entries` 是条目数，`generation` 是目录代数。
    #[must_use]
    pub fn new(entries: u64, generation: u64) -> Self {
        let total_bytes = (0..entries).fold(0_u64, |total, index| {
            total.saturating_add(fixture_size(index))
        });
        Self {
            generation,
            entries,
            total_bytes,
        }
    }

    fn header_for(&self, mapping_id: MappingId) -> ManifestHeader {
        ManifestHeader {
            generation: self.generation,
            digest: fixture_digest(mapping_id, self.generation, self.entries),
            entry_count: self.entries,
            total_bytes: self.total_bytes,
        }
    }
}

impl ManifestSource for FixtureManifestSource {
    fn header(&self, mapping: &MappingRecord) -> Option<ManifestHeader> {
        Some(self.header_for(mapping.mapping_id))
    }

    fn stream(&self, mapping: &MappingRecord) -> Option<Box<dyn ManifestStream + Send>> {
        Some(Box::new(FixtureStream {
            header: self.header_for(mapping.mapping_id),
            next: 0,
        }))
    }
}

#[derive(Debug)]
struct FixtureStream {
    header: ManifestHeader,
    next: u64,
}

impl ManifestStream for FixtureStream {
    fn header(&self) -> ManifestHeader {
        self.header
    }

    fn next_entry(&mut self) -> std::result::Result<Option<ManifestEntry>, ManifestSourceError> {
        if self.next >= self.header.entry_count {
            return Ok(None);
        }

        let index = self.next;
        self.next += 1;
        let path = PathBytes::from_utf8(&format!("fixture/{index:07}.bin"))
            .map_err(|error| ManifestSourceError::Message(error.to_string()))?;
        let hash = Digest::from_bytes([(index % 251) as u8; 32]);
        Ok(Some(ManifestEntry::file(
            path,
            fixture_size(index),
            1_700_000_000_000_000_000_i64.saturating_add(index as i64),
            hash,
        )))
    }
}

fn fixture_size(index: u64) -> u64 {
    1 + index % 4096
}

fn fixture_digest(mapping_id: MappingId, generation: u64, entries: u64) -> Digest {
    let id = mapping_id.as_bytes();
    let generation = generation.to_le_bytes();
    let entries = entries.to_le_bytes();
    let mut bytes = [0_u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = id[index % id.len()]
            ^ generation[index % generation.len()]
            ^ entries[index % entries.len()]
            ^ (index as u8).wrapping_mul(31);
    }
    Digest::from_bytes(bytes)
}

impl FixtureManifestSource {
    /// 夹具摘要（测试用）。
    #[must_use]
    pub fn digest_for(&self, mapping_id: MappingId) -> Digest {
        self.header_for(mapping_id).digest
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{MappingId, SyncMode};
    use localsync_store::MappingOrigin;

    fn record(id: MappingId) -> MappingRecord {
        MappingRecord {
            mapping_id: id,
            peer_device_id: localsync_proto::DeviceId::from_bytes([9; 32]),
            local_root: b"/tmp/root".to_vec(),
            grant_id: None,
            default_mode: SyncMode::Loose,
            generation: 0,
            manifest_digest: None,
            peer_generation: 0,
            peer_digest: None,
            created_at: 0,
            updated_at: 0,
            origin: MappingOrigin::Created,
            accepted: true,
            missing_listings: 0,
            grant_revoked: false,
        }
    }

    #[test]
    fn fixture_stream_matches_header() {
        let source = FixtureManifestSource::new(10, 7);
        let mapping = record(MappingId::from_bytes([1; 16]));
        let header = source.header(&mapping).unwrap();
        assert_eq!(header.entry_count, 10);
        assert_eq!(header.generation, 7);

        let mut stream = source.stream(&mapping).unwrap();
        let mut count = 0;
        let mut bytes = 0;
        while let Some(entry) = stream.next_entry().unwrap() {
            count += 1;
            bytes += entry.size;
        }
        assert_eq!(count, header.entry_count);
        assert_eq!(bytes, header.total_bytes);
    }
}
