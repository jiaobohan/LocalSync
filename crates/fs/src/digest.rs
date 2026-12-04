//! 清单摘要：规范序列的 BLAKE3。
//!
//! 规格：`doc/Protocol.md`「清单摘要」。规范编码由 `proto` 提供
//! （[`localsync_proto::encode_canonical_entry`]），本模块只负责哈希与顺序约束：
//!
//! - 条目按**路径原始字节升序**；这是跨平台可复现的顺序
//!   （平台归一化键的大小写折叠随平台不同，不能用来定义线上摘要）；
//! - 编码前加域分隔串 [`localsync_proto::MANIFEST_DIGEST_DOMAIN`]。

use blake3::Hasher;
use localsync_proto::{
    Digest, MANIFEST_DIGEST_DOMAIN, ManifestEntry, canonical_entry_len, encode_canonical_entry,
};

/// 增量计算清单摘要。
#[derive(Debug)]
pub struct ManifestDigest {
    hasher: Hasher,
    scratch: Vec<u8>,
    entries: u64,
}

impl Default for ManifestDigest {
    fn default() -> Self {
        Self::new()
    }
}

impl ManifestDigest {
    /// 新建（已写入域分隔串）。
    #[must_use]
    pub fn new() -> Self {
        let mut hasher = Hasher::new();
        hasher.update(MANIFEST_DIGEST_DOMAIN);
        Self {
            hasher,
            scratch: Vec::with_capacity(256),
            entries: 0,
        }
    }

    /// 追加一条条目。调用方负责按路径字节升序喂入。
    pub fn update(&mut self, entry: &ManifestEntry) {
        self.scratch.clear();
        self.scratch.reserve(canonical_entry_len(entry));
        encode_canonical_entry(entry, &mut self.scratch);
        self.hasher.update(&self.scratch);
        self.entries = self.entries.saturating_add(1);
    }

    /// 已计入的条目数。
    #[must_use]
    pub const fn entries(&self) -> u64 {
        self.entries
    }

    /// 收尾。
    #[must_use]
    pub fn finish(self) -> Digest {
        Digest::from_bytes(*self.hasher.finalize().as_bytes())
    }
}

/// 一次性计算（输入必须已按路径字节升序）。
#[must_use]
pub fn digest_entries<'a>(entries: impl IntoIterator<Item = &'a ManifestEntry>) -> Digest {
    let mut digest = ManifestDigest::new();
    for entry in entries {
        digest.update(entry);
    }
    digest.finish()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{PathBytes, PathEncoding};

    fn file(name: &str, seed: u8) -> ManifestEntry {
        ManifestEntry::file(
            PathBytes::from_utf8(name).unwrap(),
            1,
            0,
            Digest::from_bytes([seed; 32]),
        )
    }

    #[test]
    fn digest_depends_on_order() {
        let a = file("a", 1);
        let b = file("b", 2);
        assert_ne!(
            digest_entries([&a, &b]),
            digest_entries([&b, &a]),
            "顺序必须影响摘要，规范序列是唯一顺序"
        );
    }

    #[test]
    fn digest_is_deterministic() {
        let a = file("a", 1);
        assert_eq!(digest_entries([&a]), digest_entries([&a]));
    }

    #[test]
    fn path_encoding_marker_does_not_change_digest() {
        let utf8 = file("a", 1);
        let mut raw = utf8.clone();
        raw.path = PathBytes::new(PathEncoding::Raw, b"a".to_vec()).unwrap();
        assert_eq!(digest_entries([&utf8]), digest_entries([&raw]));
    }

    #[test]
    fn digest_changes_with_content() {
        assert_ne!(
            digest_entries([&file("a", 1)]),
            digest_entries([&file("a", 2)])
        );
    }
}
