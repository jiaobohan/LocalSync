//! 清单流式接收：结构校验 + 磁盘暂存。
//!
//! 对端清单是不可信输入。本模块逐块校验序号、字节上限、条目 / 总字节预算，
//! 全部通过后才交给上层；任一步失败整轮作废（暂存随 `ManifestStage` 丢弃）。
//!
//! M3 不重算规范摘要（`doc/Roadmap.md` M3 边界）：只校验 `Begin` / `End`
//! 声明的摘要一致，以及结束时的条目数与总字节数。重算在 M4 由 `fs` 接入。

use localsync_proto::{
    Digest, MAX_CHUNK_BYTES, MAX_ENTRIES_PER_CHUNK, MAX_MANIFEST_BYTES, MAX_MANIFEST_ENTRIES,
    ManifestBegin, ManifestChunk, ManifestEnd, MappingId, codec::encoded_len,
};
use localsync_store::ManifestStage;

use crate::{EngineError, Result};

/// 一次成功接收的清单摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestSummary {
    /// 映射。
    pub mapping_id: MappingId,
    /// 源端代数。
    pub generation: u64,
    /// 清单摘要（源端声明；M4 起可由接收侧重算校验）。
    pub digest: Digest,
    /// 条目总数。
    pub entry_count: u64,
    /// 文件总字节数。
    pub total_bytes: u64,
}

/// 进行中的清单接收。
#[derive(Debug)]
pub(crate) struct ManifestReceiver {
    mapping_id: MappingId,
    generation: u64,
    digest: Digest,
    entry_count: u64,
    total_bytes: u64,
    next_seq: u32,
    entries: u64,
    bytes: u64,
    stage: ManifestStage,
}

impl ManifestReceiver {
    /// 处理 `ManifestBegin`：校验预算并创建暂存。
    pub(crate) fn begin(begin: &ManifestBegin) -> Result<Self> {
        if begin.entry_count > MAX_MANIFEST_ENTRIES {
            return Err(EngineError::ManifestInconsistent {
                detail: format!(
                    "条目数 {} 超过上限 {MAX_MANIFEST_ENTRIES}",
                    begin.entry_count
                ),
            });
        }
        if begin.total_bytes > MAX_MANIFEST_BYTES {
            return Err(EngineError::ManifestInconsistent {
                detail: format!("总字节 {} 超过上限 {MAX_MANIFEST_BYTES}", begin.total_bytes),
            });
        }

        Ok(Self {
            mapping_id: begin.mapping_id,
            generation: begin.generation,
            digest: begin.digest,
            entry_count: begin.entry_count,
            total_bytes: begin.total_bytes,
            next_seq: 0,
            entries: 0,
            bytes: 0,
            stage: ManifestStage::new()?,
        })
    }

    /// 处理一块：序号连续、单块字节上限、累计预算。
    pub(crate) fn push(&mut self, chunk: &ManifestChunk) -> Result<()> {
        if chunk.seq != self.next_seq {
            return Err(EngineError::ManifestInconsistent {
                detail: format!("块序号不连续：期望 {}，收到 {}", self.next_seq, chunk.seq),
            });
        }
        if chunk.entries.len() > MAX_ENTRIES_PER_CHUNK {
            return Err(EngineError::ManifestInconsistent {
                detail: format!(
                    "单块条目 {} 超过上限 {MAX_ENTRIES_PER_CHUNK}",
                    chunk.entries.len()
                ),
            });
        }
        let encoded = encoded_len(chunk)?;
        if encoded > MAX_CHUNK_BYTES {
            return Err(EngineError::ManifestInconsistent {
                detail: format!("单块编码 {encoded} 字节超过上限 {MAX_CHUNK_BYTES}"),
            });
        }

        let added_entries = chunk.entries.len() as u64;
        let added_bytes = chunk
            .entries
            .iter()
            .filter(|entry| !entry.is_dir())
            .fold(0_u64, |total, entry| total.saturating_add(entry.size));

        self.entries = self.entries.checked_add(added_entries).ok_or_else(|| {
            EngineError::ManifestInconsistent {
                detail: "条目数溢出".to_owned(),
            }
        })?;
        self.bytes = self.bytes.checked_add(added_bytes).ok_or_else(|| {
            EngineError::ManifestInconsistent {
                detail: "总字节溢出".to_owned(),
            }
        })?;

        if self.entries > self.entry_count {
            return Err(EngineError::ManifestInconsistent {
                detail: format!(
                    "实际条目 {} 超过 Begin 声明 {}",
                    self.entries, self.entry_count
                ),
            });
        }
        if self.bytes > self.total_bytes {
            return Err(EngineError::ManifestInconsistent {
                detail: format!(
                    "实际字节 {} 超过 Begin 声明 {}",
                    self.bytes, self.total_bytes
                ),
            });
        }

        self.stage.insert_chunk(chunk.seq, &chunk.entries)?;
        self.next_seq =
            self.next_seq
                .checked_add(1)
                .ok_or_else(|| EngineError::ManifestInconsistent {
                    detail: "块数溢出".to_owned(),
                })?;
        Ok(())
    }

    /// 处理 `ManifestEnd`：所有计数、摘要、块数必须与声明一致。
    pub(crate) fn finish(self, end: &ManifestEnd) -> Result<ManifestSummary> {
        if end.mapping_id != self.mapping_id {
            return Err(inconsistent("End.mapping_id 与 Begin 不一致"));
        }
        if end.generation != self.generation {
            return Err(inconsistent("End.generation 与 Begin 不一致"));
        }
        if end.digest != self.digest {
            return Err(inconsistent("End.digest 与 Begin 不一致"));
        }
        if end.chunk_count != self.next_seq {
            return Err(inconsistent(&format!(
                "End.chunk_count {} 与实际块数 {} 不一致",
                end.chunk_count, self.next_seq
            )));
        }
        if self.entries != self.entry_count {
            return Err(inconsistent(&format!(
                "条目数 {} 与 Begin 声明 {} 不一致",
                self.entries, self.entry_count
            )));
        }
        if self.bytes != self.total_bytes {
            return Err(inconsistent(&format!(
                "总字节 {} 与 Begin 声明 {} 不一致",
                self.bytes, self.total_bytes
            )));
        }

        let staged_entries = self.stage.entry_count()?;
        let staged_bytes = self.stage.total_file_bytes()?;
        if staged_entries != self.entry_count || staged_bytes != self.total_bytes {
            return Err(inconsistent("暂存表计数与接收计数不一致"));
        }

        Ok(ManifestSummary {
            mapping_id: self.mapping_id,
            generation: self.generation,
            digest: self.digest,
            entry_count: self.entry_count,
            total_bytes: self.total_bytes,
        })
    }
}

fn inconsistent(detail: &str) -> EngineError {
    EngineError::ManifestInconsistent {
        detail: detail.to_owned(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{ManifestEntry, PathBytes};

    fn mapping() -> MappingId {
        MappingId::from_bytes([1; 16])
    }

    fn digest(seed: u8) -> Digest {
        Digest::from_bytes([seed; 32])
    }

    fn begin(entry_count: u64, total_bytes: u64) -> ManifestBegin {
        ManifestBegin {
            mapping_id: mapping(),
            generation: 5,
            entry_count,
            total_bytes,
            digest: digest(9),
        }
    }

    fn file(name: &str, size: u64) -> ManifestEntry {
        ManifestEntry::file(PathBytes::from_utf8(name).unwrap(), size, 0, digest(1))
    }

    fn end(chunk_count: u32) -> ManifestEnd {
        ManifestEnd {
            mapping_id: mapping(),
            generation: 5,
            digest: digest(9),
            chunk_count,
        }
    }

    #[test]
    fn valid_manifest_matches_counts() {
        let mut receiver = ManifestReceiver::begin(&begin(2, 3)).unwrap();
        receiver
            .push(&ManifestChunk {
                seq: 0,
                entries: vec![file("a", 1), file("b", 2)],
            })
            .unwrap();
        let summary = receiver.finish(&end(1)).unwrap();
        assert_eq!(summary.entry_count, 2);
        assert_eq!(summary.total_bytes, 3);
    }

    #[test]
    fn out_of_order_chunk_is_rejected() {
        let mut receiver = ManifestReceiver::begin(&begin(1, 1)).unwrap();
        let error = receiver
            .push(&ManifestChunk {
                seq: 1,
                entries: vec![file("a", 1)],
            })
            .unwrap_err();
        assert!(matches!(error, EngineError::ManifestInconsistent { .. }));
    }

    #[test]
    fn count_mismatch_is_rejected_at_end() {
        let mut receiver = ManifestReceiver::begin(&begin(2, 1)).unwrap();
        receiver
            .push(&ManifestChunk {
                seq: 0,
                entries: vec![file("a", 1)],
            })
            .unwrap();
        assert!(receiver.finish(&end(1)).is_err());
    }

    #[test]
    fn digest_mismatch_is_rejected_at_end() {
        let mut receiver = ManifestReceiver::begin(&begin(1, 1)).unwrap();
        receiver
            .push(&ManifestChunk {
                seq: 0,
                entries: vec![file("a", 1)],
            })
            .unwrap();
        let mut bad = end(1);
        bad.digest = digest(8);
        assert!(receiver.finish(&bad).is_err());
    }

    #[test]
    fn chunk_count_mismatch_is_rejected_at_end() {
        let mut receiver = ManifestReceiver::begin(&begin(1, 1)).unwrap();
        receiver
            .push(&ManifestChunk {
                seq: 0,
                entries: vec![file("a", 1)],
            })
            .unwrap();
        assert!(receiver.finish(&end(2)).is_err());
    }

    #[test]
    fn over_budget_chunk_is_rejected() {
        let mut receiver = ManifestReceiver::begin(&begin(1, 1)).unwrap();
        let error = receiver
            .push(&ManifestChunk {
                seq: 0,
                entries: vec![file("a", 99)],
            })
            .unwrap_err();
        assert!(matches!(error, EngineError::ManifestInconsistent { .. }));
    }
}
