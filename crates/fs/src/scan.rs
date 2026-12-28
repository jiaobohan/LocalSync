//! 全量扫描：遍历映射根、计算哈希、产出规范清单。
//!
//! 规格：`doc/Design.md`「变更检测」「差异判定与基线」、`doc/StateMachine.md` 第一节。
//!
//! 关键约定：
//!
//! - **哈希缓存只影响性能**：命中条件是 `size` 与 `mtime_ns` **完全一致**
//!   （`doc/Database.md` 第 4 表）。容差不参与命中：同大小且 mtime 接近的改写
//!   必须重算，否则会把变化漏判成一致；
//! - **扫描必须完整**：任何读不了的目录 / 文件、无法表示的路径都记 issue 并置
//!   `complete = false`；严格模式的删除决策只能基于 `complete = true` 的结果；
//! - 符号链接不跟随、不进入清单；根下的 `.localsync/` 是排除区；
//! - 位于另一个卷的目录（Unix 嵌套挂载点）只记一条问题，条目仍进清单：
//!   拿掉它会被对端严格模式当成"源端不存在"而删掉对端副本（与忽略规则同一取舍）。
//! - 折叠碰撞（同一归一化键下多条路径）整键报告；条目**保留在清单里**，由计划
//!   标记 `PathCollision` 并跳过。绝不能悄悄从清单里删掉——对端的镜像模式会把
//!   "源端没有"当成"本机独有"，从而误删自己的同名文件。

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use blake3::Hasher;
use localsync_platform::{encode_relative_path, volume_id, volumes_differ};
use localsync_proto::{
    Digest, EntryKind, MAX_MANIFEST_BYTES, MAX_MANIFEST_ENTRIES, ManifestEntry, PathBytes, PathKey,
    PathStyle,
};

use crate::ManifestDigest;

/// 哈希读取块大小。
pub const HASH_CHUNK_BYTES: usize = 1024 * 1024;
/// 文件在哈希期间被改写时的最大重试次数。
pub const MAX_HASH_ATTEMPTS: u32 = 2;
/// 排除区目录名（映射根下一层）。
pub const EXCLUDED_DIR: &str = ".localsync";

/// `fs` 层错误。生产路径不 panic：所有失败都返回类型化错误。
#[derive(Debug, thiserror::Error)]
pub enum FsError {
    #[error("IO 错误（{path}）：{source}")]
    Io {
        path: String,
        source: std::io::Error,
    },

    #[error("映射根不是目录：{path}")]
    NotADirectory { path: String },

    #[error("不是普通文件：{path}")]
    NotAFile { path: String },

    #[error("路径被拒绝（{path}）：{detail}")]
    PathRejected { path: String, detail: String },

    #[error("跨卷不支持（{path}）：{detail}")]
    CrossDevice { path: String, detail: String },

    #[error("落盘前哈希校验失败：{path}")]
    DigestMismatch { path: String },

    #[error("字节数与声明不符（{path}）：期望 {expected}，实际 {actual}")]
    SizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },

    #[error("清单条目数超过上限 {limit}（映射根 {path}）")]
    TooManyEntries { path: String, limit: u64 },

    #[error("清单总字节超过上限 {limit}（映射根 {path}）")]
    TooManyBytes { path: String, limit: u64 },

    #[error("哈希缓存不可用：{detail}")]
    Cache { detail: String },

    #[error("文件在哈希期间持续变化：{path}")]
    Unstable { path: String },

    #[error("哈希工作线程失败：{detail}")]
    Worker { detail: String },

    #[error("平台：{0}")]
    Platform(#[from] localsync_platform::PlatformError),
}

/// 一条哈希缓存记录（与 `store::HashCacheEntry` 结构相同，但归属 `fs` 的是判定规则）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedHash {
    /// 计算哈希时的文件大小。
    pub size: u64,
    /// 计算哈希时的 `mtime_ns`。
    pub mtime_ns: i64,
    /// 内容哈希。
    pub hash: Digest,
}

/// 哈希缓存读取接口。持久化由 `store` 实现，`engine` 负责适配。
pub trait HashCache {
    /// 查询一条缓存。读失败必须返回错误（调用方会中止本轮，而不是静默重算）。
    fn lookup(&self, key: &PathKey) -> Result<Option<CachedHash>, FsError>;
}

/// 扫描选项。
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// 路径归一化风格（`platform::path_style()`）。
    pub style: PathStyle,
    /// 映射根下一层的排除目录名。
    pub exclude_root_dirs: Vec<OsString>,
    /// 忽略缓存强制重哈希。
    pub force_rehash: bool,
    /// 哈希线程数；`0` 表示按 CPU 自动（上限 8）。
    pub hash_threads: usize,
    /// 只列条目、不读取文件内容计算哈希：仅供界面目录树（如共享范围选择器）使用。
    ///
    /// 产物没有可用哈希与摘要，**不得**作为清单发布或差异计划输入。
    pub metadata_only: bool,
}

impl ScanOptions {
    /// 以路径风格构造，默认排除 `.localsync/`、按 CPU 并行。
    #[must_use]
    pub fn new(style: PathStyle) -> Self {
        Self {
            style,
            exclude_root_dirs: vec![OsString::from(EXCLUDED_DIR)],
            force_rehash: false,
            hash_threads: 0,
            metadata_only: false,
        }
    }
}

/// 扫描问题的种类。`complete = false` 由其中"读不全"的种类决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanIssueKind {
    /// 符号链接：按设计不跟随、不同步。
    Symlink,
    /// 目录 / 文件不可读。
    Unreadable,
    /// 特殊文件（fifo、socket、设备）。
    UnsupportedType,
    /// 路径无法无损表示（超长、含控制字符、非法段）。
    Unrepresentable,
    /// 位于映射根之外的卷（Unix 嵌套挂载点）：条目不跨卷搬运，但仍进清单。
    OtherVolume,
}

impl ScanIssueKind {
    /// 是否代表"本机视图不完整"。
    ///
    /// `OtherVolume` 不算：它虽然不能入回收站，但条目本身可读、可比较、可拉取，
    /// 若在这里置 `complete = false`，一个无关的挂载点会让整场同步（含宽松模式）
    /// 失败。跨卷只在写回处（`fs::trash`）拒绝。
    #[must_use]
    pub const fn blocks_completeness(self) -> bool {
        matches!(
            self,
            Self::Unreadable | Self::UnsupportedType | Self::Unrepresentable
        )
    }
}

/// 一条扫描问题。
#[derive(Debug, Clone)]
pub struct ScanIssue {
    /// 出问题的绝对路径（展示用）。
    pub path: PathBuf,
    /// 种类。
    pub kind: ScanIssueKind,
    /// 详情。
    pub detail: String,
}

/// 一处折叠碰撞。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanCollision {
    /// 冲突的归一化键。
    pub key: PathKey,
    /// 同一键下的原始路径。
    pub paths: Vec<PathBytes>,
}

/// 哈希统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HashStats {
    /// 复用缓存的条目数。
    pub reused: u64,
    /// 实际重算的条目数。
    pub computed: u64,
    /// 读取并哈希的字节数。
    pub bytes_read: u64,
}

/// 哈希结果：(条目下标, (内容哈希, 读取字节数))。
type HashResult = (usize, (Digest, u64));

/// 文件元数据戳：大小与修改时间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    /// 文件字节数。
    pub size: u64,
    /// Unix 纪元纳秒。
    pub mtime_ns: i64,
}

/// 读取普通文件的大小与 mtime；符号链接与其他类型一律拒绝。
pub fn file_stamp(path: &Path) -> Result<FileStamp, FsError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(FsError::NotAFile {
            path: path.display().to_string(),
        });
    }
    Ok(FileStamp {
        size: metadata.len(),
        mtime_ns: mtime_ns(path, &metadata)?,
    })
}

/// 一次扫描的结果。
#[derive(Debug, Clone)]
pub struct ScanReport {
    /// 清单条目，已按路径原始字节升序排列，已剔除碰撞键。
    pub entries: Vec<ManifestEntry>,
    /// 规范摘要。
    pub digest: Digest,
    /// 文件总字节数（目录不计）。
    pub total_bytes: u64,
    /// 本机视图是否完整（`false` 时禁止任何删除决策）。
    pub complete: bool,
    /// 扫描问题。
    pub issues: Vec<ScanIssue>,
    /// 折叠碰撞。
    pub collisions: Vec<ScanCollision>,
    /// 需要写回哈希缓存的行（本轮新算出的哈希）。
    pub hashed: Vec<(PathKey, CachedHash)>,
    /// 哈希统计。
    pub stats: HashStats,
}

impl ScanReport {
    /// 条目数。
    #[must_use]
    pub fn entry_count(&self) -> u64 {
        u64::try_from(self.entries.len()).unwrap_or(u64::MAX)
    }

    /// 需要写回缓存的条数。
    #[must_use]
    pub fn hashed_count(&self) -> usize {
        self.hashed.len()
    }
}

/// 扫描一个映射根。
pub fn scan(
    root: &Path,
    options: &ScanOptions,
    cache: Option<&dyn HashCache>,
) -> Result<ScanReport, FsError> {
    let metadata = fs::metadata(root).map_err(|source| io_error(root, source))?;
    if !metadata.is_dir() {
        return Err(FsError::NotADirectory {
            path: root.display().to_string(),
        });
    }

    let mut issues = Vec::new();
    let mut complete = true;
    let root_volume = volume_id(&metadata);
    let mut entries: Vec<ManifestEntry> = Vec::new();
    let mut stack: Vec<(PathBuf, PathBuf)> = vec![(root.to_path_buf(), PathBuf::new())];

    while let Some((abs_dir, rel_dir)) = stack.pop() {
        let read_dir = match fs::read_dir(&abs_dir) {
            Ok(read_dir) => read_dir,
            Err(source) => {
                issues.push(ScanIssue {
                    path: abs_dir.clone(),
                    kind: ScanIssueKind::Unreadable,
                    detail: source.to_string(),
                });
                complete = false;
                continue;
            }
        };

        for entry in read_dir {
            let entry = match entry {
                Ok(entry) => entry,
                Err(source) => {
                    issues.push(ScanIssue {
                        path: abs_dir.clone(),
                        kind: ScanIssueKind::Unreadable,
                        detail: source.to_string(),
                    });
                    complete = false;
                    continue;
                }
            };

            let name = entry.file_name();
            let is_root_child = rel_dir.as_os_str().is_empty();
            if is_root_child && options.exclude_root_dirs.iter().any(|dir| dir == &name) {
                continue;
            }

            let abs = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(source) => {
                    issues.push(ScanIssue {
                        path: abs,
                        kind: ScanIssueKind::Unreadable,
                        detail: source.to_string(),
                    });
                    complete = false;
                    continue;
                }
            };

            if file_type.is_symlink() {
                issues.push(ScanIssue {
                    path: abs,
                    kind: ScanIssueKind::Symlink,
                    detail: "符号链接不跟随、不同步".to_owned(),
                });
                continue;
            }

            if !file_type.is_dir() && !file_type.is_file() {
                issues.push(ScanIssue {
                    path: abs,
                    kind: ScanIssueKind::UnsupportedType,
                    detail: "仅同步普通文件与目录".to_owned(),
                });
                complete = false;
                continue;
            }

            let rel = rel_dir.join(&name);
            let path = match encode_relative_path(&rel) {
                Ok(path) => path,
                Err(error) => {
                    issues.push(ScanIssue {
                        path: abs,
                        kind: ScanIssueKind::Unrepresentable,
                        detail: error.to_string(),
                    });
                    complete = false;
                    continue;
                }
            };

            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(source) => {
                    issues.push(ScanIssue {
                        path: abs,
                        kind: ScanIssueKind::Unreadable,
                        detail: source.to_string(),
                    });
                    complete = false;
                    continue;
                }
            };
            // 跨卷目录（Unix bind mount / 单独分区）仍要被扫描：条目可读、可比较，
            // 只是不能在删除 / 覆盖时 `rename` 进回收站。这里只记一条，不阻断完整性。
            if file_type.is_dir() && volumes_differ(root_volume, volume_id(&metadata)) {
                issues.push(ScanIssue {
                    path: abs.clone(),
                    kind: ScanIssueKind::OtherVolume,
                    detail:
                        "位于映射根之外的卷（嵌套挂载点）：不跨卷搬运，请移出共享目录或加入忽略规则"
                            .to_owned(),
                });
            }
            let mtime_ns = match mtime_ns(&abs, &metadata) {
                Ok(value) => value,
                Err(error) => {
                    issues.push(ScanIssue {
                        path: abs,
                        kind: ScanIssueKind::Unreadable,
                        detail: error.to_string(),
                    });
                    complete = false;
                    continue;
                }
            };

            if file_type.is_dir() {
                entries.push(ManifestEntry::dir(path, mtime_ns));
                stack.push((abs, rel));
            } else {
                entries.push(ManifestEntry {
                    path,
                    kind: EntryKind::File,
                    size: metadata.len(),
                    mtime_ns,
                    hash: None,
                    file_id: None,
                });
            }

            if entries.len() as u64 > MAX_MANIFEST_ENTRIES {
                return Err(FsError::TooManyEntries {
                    path: root.display().to_string(),
                    limit: MAX_MANIFEST_ENTRIES,
                });
            }
        }
    }

    let total = entries
        .iter()
        .filter(|entry| !entry.is_dir())
        .map(|entry| entry.size)
        .sum::<u64>();
    if total > MAX_MANIFEST_BYTES {
        return Err(FsError::TooManyBytes {
            path: root.display().to_string(),
            limit: MAX_MANIFEST_BYTES,
        });
    }

    let (hashed, stats) = if options.metadata_only {
        (Vec::new(), HashStats::default())
    } else {
        fill_hashes(root, options, cache, &mut entries)?
    };

    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));

    // 碰撞键**保留**在清单里：接收侧要能看到两侧都存在，才能判 `PathCollision` 并跳过；
    // 本机计划同理（`merge` 对同键多条直接判碰撞），两侧都不会静默覆盖或误删。
    let collisions = detect_collisions(&entries, options.style);

    let mut digest = ManifestDigest::new();
    let mut total_bytes = 0_u64;
    for entry in &entries {
        digest.update(entry);
        if !entry.is_dir() {
            total_bytes = total_bytes.saturating_add(entry.size);
        }
    }

    Ok(ScanReport {
        digest: digest.finish(),
        entries,
        total_bytes,
        complete,
        issues,
        collisions,
        hashed,
        stats,
    })
}

// 需要按下标回填 entries[index].hash，因此不能用 iter().enumerate()（借用冲突）。
#[allow(clippy::needless_range_loop)]
fn fill_hashes(
    root: &Path,
    options: &ScanOptions,
    cache: Option<&dyn HashCache>,
    entries: &mut [ManifestEntry],
) -> Result<(Vec<(PathKey, CachedHash)>, HashStats), FsError> {
    let mut hashed: Vec<(PathKey, CachedHash)> = Vec::new();
    let mut to_hash: Vec<(usize, PathBuf)> = Vec::new();
    let mut stats = HashStats::default();

    for index in 0..entries.len() {
        let (key, size, mtime_ns, path) = {
            let entry = &entries[index];
            if entry.is_dir() {
                continue;
            }
            (
                entry.path.key(options.style),
                entry.size,
                entry.mtime_ns,
                absolute_path(root, &entry.path)?,
            )
        };

        if !options.force_rehash
            && let Some(cache) = cache
            && let Some(cached) = cache.lookup(&key)?
            && cached.size == size
            && cached.mtime_ns == mtime_ns
        {
            stats.reused = stats.reused.saturating_add(1);
            entries[index].hash = Some(cached.hash);
            continue;
        }
        to_hash.push((index, path));
    }

    if to_hash.is_empty() {
        return Ok((hashed, stats));
    }

    let threads = hash_threads(options.hash_threads, to_hash.len());
    let results = hash_parallel(&to_hash, threads)?;
    for (index, (digest, bytes)) in results {
        entries[index].hash = Some(digest);
        stats.computed = stats.computed.saturating_add(1);
        stats.bytes_read = stats.bytes_read.saturating_add(bytes);
        hashed.push((
            entries[index].path.key(options.style),
            CachedHash {
                size: entries[index].size,
                mtime_ns: entries[index].mtime_ns,
                hash: digest,
            },
        ));
    }
    Ok((hashed, stats))
}

/// 把协议路径还原为绝对路径。扫描产物已经过结构校验，这里不再做安全判定。
fn absolute_path(root: &Path, path: &PathBytes) -> Result<PathBuf, FsError> {
    let relative = localsync_platform::decode_relative_path(path)?;
    Ok(root.join(relative))
}

fn detect_collisions(entries: &[ManifestEntry], style: PathStyle) -> Vec<ScanCollision> {
    let mut index: BTreeMap<PathKey, Vec<usize>> = BTreeMap::new();
    for (position, entry) in entries.iter().enumerate() {
        index
            .entry(entry.path.key(style))
            .or_default()
            .push(position);
    }

    let mut collisions = Vec::new();
    for (key, positions) in index {
        if positions.len() <= 1 {
            continue;
        }
        let mut paths: Vec<PathBytes> = Vec::new();
        for position in positions {
            let path = &entries[position].path;
            if !paths.iter().any(|seen| seen.as_bytes() == path.as_bytes()) {
                paths.push(path.clone());
            }
        }
        collisions.push(ScanCollision { key, paths });
    }
    collisions
}

fn hash_threads(configured: usize, jobs: usize) -> usize {
    let threads = if configured == 0 {
        std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
            .min(8)
    } else {
        configured
    };
    threads.clamp(1, jobs.max(1))
}

fn hash_parallel(jobs: &[(usize, PathBuf)], threads: usize) -> Result<Vec<HashResult>, FsError> {
    if threads <= 1 || jobs.len() <= 1 {
        return jobs
            .iter()
            .map(|(index, path)| Ok((*index, hash_stable(path)?)))
            .collect();
    }

    let chunk_size = jobs.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in jobs.chunks(chunk_size) {
            handles.push(scope.spawn(move || {
                let mut results = Vec::with_capacity(chunk.len());
                for (index, path) in chunk {
                    results.push((*index, hash_stable(path)?));
                }
                Ok::<_, FsError>(results)
            }));
        }

        let mut results = Vec::with_capacity(jobs.len());
        for handle in handles {
            match handle.join() {
                Ok(chunk) => results.extend(chunk?),
                Err(_) => {
                    return Err(FsError::Worker {
                        detail: "哈希线程 panic".to_owned(),
                    });
                }
            }
        }
        Ok(results)
    })
}

/// 读取并哈希单个文件；期间文件被改写则重试，持续变化则报错。
///
/// 唯一文件哈希实现：同步扫描与临时直传共用。
pub fn digest_file_stable(path: &Path) -> Result<(Digest, u64), FsError> {
    hash_stable(path)
}

/// 读取并哈希一个文件；期间文件被改写则重试，持续变化则报错。
fn hash_stable(path: &Path) -> Result<(Digest, u64), FsError> {
    for _ in 0..=MAX_HASH_ATTEMPTS {
        let before = fs::metadata(path).map_err(|source| io_error(path, source))?;
        let before_mtime = mtime_ns(path, &before)?;
        let (digest, bytes) = hash_file(path)?;
        let after = fs::metadata(path).map_err(|source| io_error(path, source))?;
        let after_mtime = mtime_ns(path, &after)?;
        if before.len() == after.len() && before_mtime == after_mtime {
            return Ok((digest, bytes));
        }
    }
    Err(FsError::Unstable {
        path: path.display().to_string(),
    })
}

fn hash_file(path: &Path) -> Result<(Digest, u64), FsError> {
    use std::io::Read as _;

    let mut file = fs::File::open(path).map_err(|source| io_error(path, source))?;
    let mut hasher = Hasher::new();
    let mut buffer = vec![0_u8; HASH_CHUNK_BYTES];
    let mut total = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| io_error(path, source))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(read as u64);
    }
    Ok((Digest::from_bytes(*hasher.finalize().as_bytes()), total))
}

pub(crate) fn mtime_ns(path: &Path, metadata: &fs::Metadata) -> Result<i64, FsError> {
    let modified = metadata
        .modified()
        .map_err(|source| io_error(path, source))?;
    let nanos: i128 = match modified.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i128::try_from(elapsed_nanos(elapsed)).unwrap_or(i128::MAX),
        Err(error) => -i128::try_from(elapsed_nanos(error.duration())).unwrap_or(i128::MAX),
    };
    i64::try_from(nanos).map_err(|_| FsError::Io {
        path: path.display().to_string(),
        source: io::Error::new(io::ErrorKind::InvalidData, "mtime 超出 i64 纳秒范围"),
    })
}

fn elapsed_nanos(elapsed: std::time::Duration) -> u128 {
    u128::from(elapsed.as_secs())
        .saturating_mul(1_000_000_000)
        .saturating_add(u128::from(elapsed.subsec_nanos()))
}

fn io_error(path: &Path, source: io::Error) -> FsError {
    FsError::Io {
        path: path.display().to_string(),
        source,
    }
}
