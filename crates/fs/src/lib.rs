//! 文件系统层：全量扫描、内容哈希、清单摘要、拉取落盘与回收站。
//!
//! 规格：`doc/Design.md`「变更检测」、`doc/StateMachine.md` 第一节、
//! `doc/Protocol.md`「清单摘要」。边界：
//!
//! - 只做"把目录变成条目列表 + 哈希"，不判定差异（`diff`）、不落盘清单（`engine`）；
//! - 哈希缓存是**优化**：命中条件由本模块决定（`size` 与 `mtime_ns` 完全一致），
//!   一致性最终只由哈希裁决；
//! - 路径一律经 `platform` 无损编码，平台差异不在这里出现 `cfg`；
//! - 扫描不完整（`ScanReport::complete = false`）时，调用方必须拒绝任何删除决策。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod digest;
mod scan;
mod transfer;
mod trash;

pub use digest::{ManifestDigest, digest_entries};
pub use scan::EXCLUDED_DIR;
pub use scan::{
    CachedHash, FileStamp, FsError, HashCache, HashStats, ScanCollision, ScanIssue, ScanIssueKind,
    ScanOptions, ScanReport, digest_file_stable, file_stamp, scan,
};
pub use transfer::{
    FileSink, MAX_FILE_BYTES, PullReceipt, PullTarget, STALE_TEMP_AGE, TEMP_DIR, TEMP_SUFFIX,
    check_reserved_area, cleanup_stale_temps, ensure_directory, sync_replaced,
};
pub use trash::{
    CONFLICT_DIR, MovedEntry, TRASH_DIR, TRASH_META_FILE, TrashItem, archive_conflict, list_trash,
    move_to_trash, remove_trash, restore_available, restore_from_trash, trash_exists,
};
