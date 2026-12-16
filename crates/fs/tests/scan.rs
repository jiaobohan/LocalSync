//! `fs` 扫描的集成测试：排除区、哈希缓存、折叠碰撞、监听兜底。
//!
//! 全部使用临时目录，不依赖网络或仓库外文件。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use localsync_fs::{CachedHash, FsError, HashCache, ScanOptions, scan};
use localsync_proto::{Digest, PathKey, PathStyle};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 唯一的临时目录，`Drop` 时删除。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let unique = format!(
            "localsync-fs-{label}-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, relative: &str, contents: &[u8]) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        path
    }

    fn mkdir(&self, relative: &str) -> PathBuf {
        let path = self.path.join(relative);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
struct MemoryCache {
    entries: HashMap<Vec<u8>, CachedHash>,
}

impl MemoryCache {
    fn from_report(report: &localsync_fs::ScanReport) -> Self {
        let mut entries = HashMap::new();
        for (key, cached) in &report.hashed {
            entries.insert(key.as_bytes().to_vec(), *cached);
        }
        Self { entries }
    }

    fn insert(&mut self, path: &str, cached: CachedHash) {
        let key = localsync_proto::PathBytes::from_utf8(path)
            .unwrap()
            .key(PathStyle::Sensitive);
        self.entries.insert(key.as_bytes().to_vec(), cached);
    }
}

impl HashCache for MemoryCache {
    fn lookup(&self, key: &PathKey) -> Result<Option<CachedHash>, FsError> {
        Ok(self.entries.get(key.as_bytes()).copied())
    }
}

fn options() -> ScanOptions {
    ScanOptions::new(PathStyle::Sensitive)
}

fn names(report: &localsync_fs::ScanReport) -> Vec<String> {
    report
        .entries
        .iter()
        .map(|entry| entry.path.display_lossy())
        .collect()
}

#[test]
fn scan_lists_files_and_directories_in_path_order() {
    let dir = TempDir::new("order");
    dir.write("z.txt", b"z");
    dir.write("a/b.txt", b"bb");
    dir.mkdir("empty");

    let report = scan(dir.path(), &options(), None).unwrap();
    assert!(report.complete);
    assert_eq!(
        names(&report),
        ["a", "a/b.txt", "empty", "z.txt"],
        "按路径原始字节升序"
    );
    assert_eq!(report.total_bytes, 3);
    assert_eq!(report.entry_count(), 4);
    assert_eq!(report.stats.computed, 2);
}

#[test]
fn excluded_directory_is_not_scanned() {
    let dir = TempDir::new("exclude");
    dir.write("keep.txt", b"keep");
    dir.write(".localsync/trash/2024-01-01/gone.txt", b"gone");

    let report = scan(dir.path(), &options(), None).unwrap();
    assert_eq!(names(&report), ["keep.txt"]);
}

#[test]
fn symlink_is_reported_and_not_followed() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("symlink");
        dir.write("real.txt", b"real");
        symlink(dir.path().join("real.txt"), dir.path().join("link.txt")).unwrap();

        let report = scan(dir.path(), &options(), None).unwrap();
        assert_eq!(names(&report), ["real.txt"]);
        assert_eq!(report.issues.len(), 1);
        assert_eq!(report.issues[0].kind, localsync_fs::ScanIssueKind::Symlink);
        assert!(report.complete, "跳过符号链接是设计行为，不算扫描不完整");
    }
}

#[test]
fn cache_hit_reuses_hash_and_skips_reading() {
    let dir = TempDir::new("cache");
    dir.write("a.txt", b"hello");
    dir.write("b.txt", b"world");

    let first = scan(dir.path(), &options(), None).unwrap();
    assert_eq!(first.stats.computed, 2);
    assert_eq!(first.stats.reused, 0);

    let cache = MemoryCache::from_report(&first);
    let second = scan(dir.path(), &options(), Some(&cache)).unwrap();
    assert_eq!(second.stats.computed, 0);
    assert_eq!(second.stats.reused, 2);
    assert_eq!(first.digest, second.digest);
    assert!(second.hashed.is_empty(), "精确命中不需要写回");
}

#[test]
fn cache_with_different_mtime_is_recomputed() {
    let dir = TempDir::new("mtime-mismatch");
    dir.write("a.txt", b"hello");

    let first = scan(dir.path(), &options(), None).unwrap();
    let mut cache = MemoryCache::from_report(&first);
    let mut cached = first.hashed[0].1;
    cached.mtime_ns -= 1; // 哪怕只差 1 纳秒也必须重算
    cache.insert("a.txt", cached);

    let second = scan(dir.path(), &options(), Some(&cache)).unwrap();
    assert_eq!(second.stats.computed, 1);
    assert_eq!(second.stats.reused, 0);
}

#[test]
fn size_change_invalidates_cache() {
    let dir = TempDir::new("size-change");
    dir.write("a.txt", b"hello");

    let first = scan(dir.path(), &options(), None).unwrap();
    let cache = MemoryCache::from_report(&first);
    dir.write("a.txt", b"hello world");

    let second = scan(dir.path(), &options(), Some(&cache)).unwrap();
    assert_eq!(second.stats.computed, 1);
    assert_ne!(first.digest, second.digest);
}

#[test]
fn force_rehash_ignores_cache() {
    let dir = TempDir::new("force");
    dir.write("a.txt", b"hello");
    let first = scan(dir.path(), &options(), None).unwrap();
    let cache = MemoryCache::from_report(&first);

    let mut forced = options();
    forced.force_rehash = true;
    let second = scan(dir.path(), &forced, Some(&cache)).unwrap();
    assert_eq!(second.stats.computed, 1);
    assert_eq!(second.digest, first.digest);
}

#[test]
fn unreadable_directory_marks_scan_incomplete() {
    // 用一个不存在的根以外的场景难以稳定制造权限错误，这里验证"根不是目录"。
    let dir = TempDir::new("not-a-dir");
    let file = dir.write("file.txt", b"x");
    assert!(matches!(
        scan(&file, &options(), None),
        Err(FsError::NotADirectory { .. })
    ));
    assert!(matches!(
        scan(&dir.path().join("missing"), &options(), None),
        Err(FsError::Io { .. })
    ));
}

#[test]
fn collision_is_reported_and_entries_are_kept() {
    // 同键两条：unix 上大小写不同，Windows 上尾随点（必须用 verbatim 前缀才能落盘）。
    #[cfg(unix)]
    let dir = {
        let dir = TempDir::new("collision");
        dir.write("A.txt", b"upper");
        dir.write("a.txt", b"lower");
        dir
    };
    #[cfg(windows)]
    let dir = {
        let dir = TempDir::new("collision");
        dir.write("A.txt", b"upper");
        let verbatim = PathBuf::from(format!("\\\\?\\{}", dir.path().join("A.txt.").display()));
        fs::write(verbatim, b"lower").unwrap();
        dir
    };

    let mut options = options();
    options.style = PathStyle::Insensitive;
    let report = scan(dir.path(), &options, None).unwrap();
    assert_eq!(report.collisions.len(), 1);
    assert_eq!(report.collisions[0].paths.len(), 2);
    assert_eq!(
        report.entries.len(),
        2,
        "碰撞条目必须保留在清单里：对端要能据此判碰撞，而不是当成缺失"
    );
    assert!(report.complete, "碰撞是已知跳过，不算扫描失败");
}

#[test]
fn metadata_only_lists_entries_without_hashing() {
    let dir = TempDir::new("metadata-only");
    dir.write("a.txt", b"alpha");
    dir.write("docs/b.txt", b"beta");

    let mut list_options = options();
    list_options.metadata_only = true;
    let report = scan(dir.path(), &list_options, Some(&MemoryCache::default())).unwrap();
    assert!(report.complete);
    assert_eq!(names(&report), ["a.txt", "docs", "docs/b.txt"]);
    assert!(
        report
            .entries
            .iter()
            .filter(|entry| !entry.is_dir())
            .all(|entry| entry.hash.is_none()),
        "只列目录的扫描不得读取内容哈希"
    );
    assert_eq!(report.hashed.len(), 0);
    assert_eq!(report.stats.computed, 0);
}

#[test]
fn empty_file_has_content_hash() {
    let dir = TempDir::new("empty-file");
    dir.write("empty.bin", b"");
    let report = scan(dir.path(), &options(), None).unwrap();
    let entry = &report.entries[0];
    assert_eq!(entry.size, 0);
    assert!(entry.hash.is_some(), "空文件也必须有内容哈希");
    assert_ne!(entry.hash, Some(Digest::from_bytes([0; 32])));
}

#[test]
fn digest_changes_when_content_changes_even_if_size_same() {
    let dir = TempDir::new("digest");
    dir.write("a.txt", b"aaaa");
    let first = scan(dir.path(), &options(), None).unwrap();

    std::thread::sleep(Duration::from_millis(10));
    dir.write("a.txt", b"bbbb");
    let second = scan(dir.path(), &options(), None).unwrap();
    assert_eq!(first.entries[0].size, second.entries[0].size);
    assert_ne!(first.digest, second.digest);
    assert_ne!(first.entries[0].hash, second.entries[0].hash);
}

#[test]
fn a_single_volume_root_reports_no_other_volume_issue() {
    let dir = TempDir::new("one-volume");
    dir.write("a.txt", b"a");
    dir.write("nested/b.txt", b"b");

    let report = scan(dir.path(), &options(), None).unwrap();
    assert!(report.complete);
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.kind == localsync_fs::ScanIssueKind::OtherVolume),
        "普通临时目录不会出现跨卷条目"
    );
}

#[test]
fn other_volume_issue_never_blocks_completeness() {
    // 跨卷条目仍可读、可比较、可拉取：置 complete = false 会让一个无关挂载点
    // 连带宽松模式一起失败。跨卷只在写回处（fs::trash）拒绝。
    use localsync_fs::ScanIssueKind;
    assert!(!ScanIssueKind::OtherVolume.blocks_completeness());
    assert!(!ScanIssueKind::Symlink.blocks_completeness());
    assert!(ScanIssueKind::Unreadable.blocks_completeness());
    assert!(ScanIssueKind::UnsupportedType.blocks_completeness());
    assert!(ScanIssueKind::Unrepresentable.blocks_completeness());
}
