//! 清单来源抽象与 M3 夹具。
//!
//! `ManifestSource` 由 `engine` 定义，M4 起由真实扫描（[`crate::LocalManifestSource`]）
//! 实现；本模块保留接口、夹具与"快照流"。
//!
//! M4 起夹具也使用**规范摘要**（`fs::ManifestDigest`），因此接收侧重算校验对夹具
//! 同样生效；不再有"假 32 字节值"。

use std::sync::Arc;

use localsync_fs::ManifestDigest;
use localsync_proto::{Digest, ManifestEntry, MappingId, PathBytes};
use localsync_store::MappingRecord;

use crate::ManifestSourceError;

/// 清单头部：代数、摘要与总量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestHeader {
    /// 目录代数。
    pub generation: u64,
    /// 整份清单摘要（BLAKE3，规范序列见 `doc/Protocol.md`）。
    pub digest: Digest,
    /// 条目总数（文件 + 目录）。
    pub entry_count: u64,
    /// 文件总字节数（目录不计）。
    pub total_bytes: u64,
}

/// 清单来源。真实实现是 [`crate::LocalManifestSource`]，测试可用 [`FixtureManifestSource`]。
pub trait ManifestSource: Send + Sync {
    /// 当前清单头部；尚未扫描完成时返回 `None`。
    fn header(&self, mapping: &MappingRecord) -> Option<ManifestHeader>;

    /// 打开条目流；返回 `None` 表示清单尚未就绪。
    fn stream(&self, mapping: &MappingRecord) -> Option<Box<dyn ManifestStream + Send>>;
}

/// 逐条读取清单。编码后的整份清单不得进内存；扫描快照（条目索引）允许常驻。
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
    digest: Digest,
}

impl FixtureManifestSource {
    /// 创建夹具。`entries` 是条目数，`generation` 是目录代数。
    ///
    /// 摘要在构造时按规范序列算好，与真实扫描走同一条路径。
    #[must_use]
    pub fn new(entries: u64, generation: u64) -> Self {
        let total_bytes = (0..entries).fold(0_u64, |total, index| {
            total.saturating_add(fixture_size(index))
        });
        let mut digest = ManifestDigest::new();
        for index in 0..entries {
            digest.update(&fixture_entry(index));
        }
        Self {
            generation,
            entries,
            total_bytes,
            digest: digest.finish(),
        }
    }

    fn header_for(&self) -> ManifestHeader {
        ManifestHeader {
            generation: self.generation,
            digest: self.digest,
            entry_count: self.entries,
            total_bytes: self.total_bytes,
        }
    }
}

impl ManifestSource for FixtureManifestSource {
    fn header(&self, _mapping: &MappingRecord) -> Option<ManifestHeader> {
        Some(self.header_for())
    }

    fn stream(&self, _mapping: &MappingRecord) -> Option<Box<dyn ManifestStream + Send>> {
        Some(Box::new(FixtureStream {
            header: self.header_for(),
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
        Ok(Some(fixture_entry(index)))
    }
}

/// 夹具条目。格式是常量，构造必定成功；这里用 `expect` 是唯一允许的例外，
/// 失败即测试夹具损坏，不是生产输入。
#[allow(clippy::expect_used)]
fn fixture_entry(index: u64) -> ManifestEntry {
    let path = PathBytes::from_utf8(&format!("fixture/{index:07}.bin"))
        .expect("夹具路径 `fixture/<7位数字>.bin` 恒定合法");
    let hash = Digest::from_bytes([(index % 251) as u8; 32]);
    ManifestEntry::file(
        path,
        fixture_size(index),
        1_700_000_000_000_000_000_i64.saturating_add(index as i64),
        hash,
    )
}

/// 由已扫描快照提供条目流：只持有 `Arc<Vec<_>>`，不复制条目。
#[derive(Debug)]
pub struct SnapshotStream {
    header: ManifestHeader,
    entries: Arc<Vec<ManifestEntry>>,
    next: usize,
}

impl SnapshotStream {
    /// 基于快照条目与头部创建流。
    #[must_use]
    pub fn new(entries: Arc<Vec<ManifestEntry>>, header: ManifestHeader) -> Self {
        Self {
            header,
            entries,
            next: 0,
        }
    }
}

impl ManifestStream for SnapshotStream {
    fn header(&self) -> ManifestHeader {
        self.header
    }

    fn next_entry(&mut self) -> std::result::Result<Option<ManifestEntry>, ManifestSourceError> {
        let entry = self.entries.get(self.next).cloned();
        if entry.is_some() {
            self.next += 1;
        }
        Ok(entry)
    }
}

fn fixture_size(index: u64) -> u64 {
    1 + index % 4096
}

impl FixtureManifestSource {
    /// 夹具摘要（测试用）。
    #[must_use]
    pub fn digest_for(&self, _mapping_id: MappingId) -> Digest {
        self.digest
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
            local_root: b"fixture/root".to_vec(),
            local_directory_id: None,
            remote_directory_id: 0,
            grant_id: None,
            share_id: None,
            name: "docs".to_owned(),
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
