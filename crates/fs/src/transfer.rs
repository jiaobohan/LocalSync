//! 拉取落盘：路径校验、临时文件、续传、落盘前哈希校验、原子替换。
//!
//! 规格：`doc/Design.md`「传输与执行」「协议与对端输入校验」、
//! `doc/Protocol.md` 第六节、`doc/Database.md` 第三节。
//!
//! 本模块只负责单个文件的**本机一侧**：不联网、不判定差异、不写数据库。
//! 所有对端输入都按不可信处理：
//!
//! - 路径结构由 `proto::PathBytes` 在解码时校验；Windows 卷额外检查保留名 / ADS；
//! - 父目录链逐段创建并拒绝符号链接，目标 canonicalize 后必须仍在映射根内；
//! - 数据先写 `.localsync/tmp/<mapping>/<path hash>.part`，完整哈希校验通过后才
//!   原子替换目标；失败保留临时文件供续传（哈希不符则删除）。
//!
//! **持久化时机**：`FileSink::finish` 只做 `flush` + 哈希校验 + 原子替换，不做
//! `fsync`——逐文件 `sync_all` 在小文件场景占整轮耗时 20% 以上，且能把整轮卡在磁盘上。
//! 数据由调用方用 [`sync_replaced`] 批量补刷（`engine` 在传输后续文件时并行完成），
//! 哈希缓存也推迟到刷盘成功之后写，因此断电丢掉内容时下一轮会重算并自行纠正。

use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use blake3::Hasher;
use localsync_platform as platform;
use localsync_proto::{Digest, MAX_MANIFEST_BYTES, MappingId, PathBytes};

use crate::{
    FsError,
    scan::{EXCLUDED_DIR, HASH_CHUNK_BYTES, mtime_ns},
};

/// 拉取临时文件后缀。
pub const TEMP_SUFFIX: &str = ".part";
/// 排除区下存放拉取临时文件的目录名。
pub const TEMP_DIR: &str = "tmp";
/// 残留临时文件的清理年龄。
pub const STALE_TEMP_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// 单文件大小上限（与清单总字节上限一致，超出即拒绝）。
pub const MAX_FILE_BYTES: u64 = MAX_MANIFEST_BYTES;

/// 一个拉取目标：已通过路径校验的目标路径与可复用的临时文件。
#[derive(Debug, Clone)]
pub struct PullTarget {
    root: PathBuf,
    target: PathBuf,
    temp: PathBuf,
    resume_len: u64,
}

impl PullTarget {
    /// 校验并准备目标路径。
    ///
    /// 会创建缺失的父目录与 `.localsync/tmp/<mapping>/`，但**不会**创建目标文件。
    /// 已存在的临时文件长度作为续传起点；临时文件本身不信任，调用方必须
    /// 从起点重读并重新哈希。
    pub fn prepare(root: &Path, mapping_id: MappingId, path: &PathBytes) -> Result<Self, FsError> {
        validate_path(path)?;

        let root = fs::canonicalize(root).map_err(|source| io_error(root, source))?;
        let relative = platform::decode_relative_path(path)?;
        let target = root.join(&relative);

        let parent = target.parent().ok_or_else(|| FsError::PathRejected {
            path: path.display_lossy(),
            detail: "目标没有父目录".to_owned(),
        })?;
        let relative_parent = relative.parent().unwrap_or_else(|| Path::new(""));
        ensure_directories(&root, relative_parent)?;

        let canonical_parent =
            fs::canonicalize(parent).map_err(|source| io_error(parent, source))?;
        if !canonical_parent.starts_with(&root) {
            return Err(FsError::PathRejected {
                path: path.display_lossy(),
                detail: "父目录 canonicalize 后不在映射根内".to_owned(),
            });
        }

        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(FsError::PathRejected {
                    path: path.display_lossy(),
                    detail: "目标是符号链接".to_owned(),
                });
            }
            Ok(metadata) if metadata.is_dir() => {
                return Err(FsError::PathRejected {
                    path: path.display_lossy(),
                    detail: "目标是目录，不能按文件拉取".to_owned(),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_error(&target, source)),
        }

        let temp_dir = temp_dir(&root, mapping_id)?;
        // 落盘靠同卷 `rename`：目标在根外的卷上时，等整文件传完才在替换处失败就是白传。
        if let Some(error) = (VolumeCheck {
            root: localsync_platform::volume_id(
                &fs::symlink_metadata(&root).map_err(|source| io_error(&root, source))?,
            ),
            source: (
                &canonical_parent,
                localsync_platform::volume_id(
                    &fs::symlink_metadata(&canonical_parent)
                        .map_err(|source| io_error(&canonical_parent, source))?,
                ),
                "目标目录",
            ),
            base: (
                &temp_dir,
                localsync_platform::volume_id(
                    &fs::symlink_metadata(&temp_dir)
                        .map_err(|source| io_error(&temp_dir, source))?,
                ),
                "临时目录",
            ),
            action: "无法把文件写入目标路径",
        })
        .error()
        {
            return Err(error);
        }
        let name = format!("{}{}", path_hash(path), TEMP_SUFFIX);
        let temp = temp_dir.join(name);
        let resume_len = match fs::symlink_metadata(&temp) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(FsError::PathRejected {
                    path: path.display_lossy(),
                    detail: "临时文件是符号链接".to_owned(),
                });
            }
            Ok(metadata) if metadata.is_file() => metadata.len(),
            Ok(_) => {
                return Err(FsError::PathRejected {
                    path: path.display_lossy(),
                    detail: "临时路径不是普通文件".to_owned(),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(source) => return Err(io_error(&temp, source)),
        };

        Ok(Self {
            root,
            target,
            temp,
            resume_len,
        })
    }

    /// 准备临时直传的落盘目标：文件名必须是单段、不与目录内现有文件冲突。
    ///
    /// 临时文件放在目标目录同卷的隐藏文件 `.localsync-transfer-<id>-<index>.part`，
    /// 校验通过后原子替换到目标文件名；不创建 `.localsync/` 排除区，也不与
    /// 同步映射的临时文件、清单或回收站交互。已存在的目标文件一律拒绝覆盖。
    pub fn prepare_direct(
        dir: &Path,
        name: &PathBytes,
        transfer_id: &str,
        index: u32,
    ) -> Result<Self, FsError> {
        if name.segments().count() != 1 {
            return Err(FsError::PathRejected {
                path: name.display_lossy(),
                detail: "直传文件名必须是单段路径".to_owned(),
            });
        }
        let first = name.segments().next().unwrap_or(&[]);
        let is_reserved = match platform::path_style() {
            localsync_proto::PathStyle::Sensitive => first.eq_ignore_ascii_case(b".localsync"),
            localsync_proto::PathStyle::Insensitive => first.eq_ignore_ascii_case(b".localsync"),
        };
        if is_reserved {
            return Err(FsError::PathRejected {
                path: name.display_lossy(),
                detail: "直传文件名不能是保留的 .localsync".to_owned(),
            });
        }
        if platform::requires_windows_compat() {
            name.check_windows_compat()
                .map_err(|error| FsError::PathRejected {
                    path: name.display_lossy(),
                    detail: error.to_string(),
                })?;
        }
        let root = fs::canonicalize(dir).map_err(|source| io_error(dir, source))?;
        let metadata = fs::metadata(&root).map_err(|source| io_error(&root, source))?;
        if !metadata.is_dir() {
            return Err(FsError::PathRejected {
                path: root.display().to_string(),
                detail: "下载位置不是目录".to_owned(),
            });
        }
        let relative = platform::decode_relative_path(name)?;
        let target = root.join(&relative);
        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(FsError::PathRejected {
                    path: name.display_lossy(),
                    detail: "目标是符号链接".to_owned(),
                });
            }
            Ok(_) => {
                return Err(FsError::PathRejected {
                    path: name.display_lossy(),
                    detail: "目标文件已存在，直传不覆盖现有文件".to_owned(),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_error(&target, source)),
        }
        let temp = root.join(format!(
            ".localsync-transfer-{transfer_id}-{index}{TEMP_SUFFIX}"
        ));
        match fs::symlink_metadata(&temp) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(FsError::PathRejected {
                    path: temp.display().to_string(),
                    detail: "直传临时路径不是普通文件".to_owned(),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_error(&temp, source)),
        }
        Ok(Self {
            root,
            target,
            temp,
            resume_len: 0,
        })
    }

    /// 映射根（canonicalize 后）。
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 最终目标路径。
    #[must_use]
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// 临时文件路径。
    #[must_use]
    pub fn temp(&self) -> &Path {
        &self.temp
    }

    /// 已有临时文件长度（续传起点）。
    #[must_use]
    pub fn resume_len(&self) -> u64 {
        self.resume_len
    }
}

/// 一次成功落盘的收据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullReceipt {
    /// 文件总字节数。
    pub bytes: u64,
    /// 本次从第几字节续传（0 表示从头）。
    pub resumed_from: u64,
    /// 实际内容哈希（已与声明值核对）。
    pub digest: Digest,
    /// 落盘后的**实际** mtime（已按文件系统精度截断）。
    ///
    /// 源端纳秒在目标文件系统上可能无法原样表示（如 NTFS 只到 100ns），
    /// 哈希缓存必须写这个值，否则下一轮扫描无法命中并会重新读取全部文件。
    pub mtime_ns: i64,
}

/// 流式写入临时文件，结束时校验并原子替换。
#[derive(Debug)]
pub struct FileSink {
    target: PullTarget,
    file: BufWriter<File>,
    hasher: Hasher,
    received: u64,
    total_size: u64,
    expected: Digest,
    mtime_ns: i64,
    resumed_from: u64,
}

impl FileSink {
    /// 打开临时文件。
    ///
    /// `offset > 0` 时要求临时文件的现有长度恰好等于 `offset`，并先重读这段前缀
    /// 更新哈希；`offset == 0` 时截断临时文件，从头开始。
    pub fn begin(
        target: PullTarget,
        total_size: u64,
        offset: u64,
        expected: Digest,
        mtime_ns: i64,
    ) -> Result<Self, FsError> {
        if total_size > MAX_FILE_BYTES {
            return Err(FsError::PathRejected {
                path: target.target().display().to_string(),
                detail: format!("文件 {total_size} 字节超过上限 {MAX_FILE_BYTES}"),
            });
        }
        if offset > total_size {
            return Err(FsError::SizeMismatch {
                path: target.target().display().to_string(),
                expected: total_size,
                actual: offset,
            });
        }

        let mut hasher = Hasher::new();
        let file = if offset == 0 {
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(target.temp())
                .map_err(|source| io_error(target.temp(), source))?;
            BufWriter::with_capacity(HASH_CHUNK_BYTES, file)
        } else {
            hash_prefix(target.temp(), offset, &mut hasher)?;
            let file = OpenOptions::new()
                .append(true)
                .open(target.temp())
                .map_err(|source| io_error(target.temp(), source))?;
            BufWriter::with_capacity(HASH_CHUNK_BYTES, file)
        };

        Ok(Self {
            target,
            file,
            hasher,
            received: offset,
            total_size,
            expected,
            mtime_ns,
            resumed_from: offset,
        })
    }

    /// 写入一段文件字节。超过声明总长立即失败（不写半段）。
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), FsError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let next = self
            .received
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| FsError::SizeMismatch {
                path: self.target.target().display().to_string(),
                expected: self.total_size,
                actual: u64::MAX,
            })?;
        if next > self.total_size {
            return Err(FsError::SizeMismatch {
                path: self.target.target().display().to_string(),
                expected: self.total_size,
                actual: next,
            });
        }

        self.file
            .write_all(bytes)
            .map_err(|source| io_error(self.target.temp(), source))?;
        self.hasher.update(bytes);
        self.received = next;
        Ok(())
    }

    /// 已写入字节数。
    #[must_use]
    pub fn received(&self) -> u64 {
        self.received
    }

    /// 总字节数。
    #[must_use]
    pub fn total_size(&self) -> u64 {
        self.total_size
    }

    /// 完成落盘：校验长度与哈希 → 保留 mtime → 原子替换。
    ///
    /// 哈希不符时删除临时文件；IO / 替换失败时保留临时文件供续传。
    pub fn finish(mut self) -> Result<PullReceipt, FsError> {
        if self.received != self.total_size {
            return Err(FsError::SizeMismatch {
                path: self.target.target().display().to_string(),
                expected: self.total_size,
                actual: self.received,
            });
        }

        self.file
            .flush()
            .map_err(|source| io_error(self.target.temp(), source))?;
        // 这里**不** fsync：逐文件 `sync_all` 是 2000 × 32 KiB 场景下 22% 的耗时。
        // 数据在 OS 缓存里即可原子替换，调用方必须在报告成功前用 [`sync_replaced`]
        // 补刷（见模块文档「持久化时机」）。
        // Windows 的 ReplaceFileW / 删除都要求没有打开的文件句柄。
        drop(self.file);

        let digest = Digest::from_bytes(*self.hasher.finalize().as_bytes());
        if digest != self.expected {
            let _ = fs::remove_file(self.target.temp());
            return Err(FsError::DigestMismatch {
                path: self.target.target().display().to_string(),
            });
        }

        platform::set_mtime(self.target.temp(), self.mtime_ns)?;
        platform::atomic_replace(self.target.temp(), self.target.target())?;
        // 部分平台在替换时会带回目标旧时间戳；替换后统一再设一次。
        platform::set_mtime(self.target.target(), self.mtime_ns)?;

        let metadata = fs::metadata(self.target.target())
            .map_err(|source| io_error(self.target.target(), source))?;
        if metadata.len() != self.total_size {
            return Err(FsError::SizeMismatch {
                path: self.target.target().display().to_string(),
                expected: self.total_size,
                actual: metadata.len(),
            });
        }
        let mtime_ns = mtime_ns(self.target.target(), &metadata)?;

        Ok(PullReceipt {
            bytes: self.total_size,
            resumed_from: self.resumed_from,
            digest,
            mtime_ns,
        })
    }

    /// 放弃本次写入并删除临时文件（哈希失败 / 用户取消从头开始）。
    pub fn discard(self) -> Result<(), FsError> {
        let Self { target, file, .. } = self;
        drop(file);
        match fs::remove_file(target.temp()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(io_error(target.temp(), source)),
        }
    }

    /// 放弃本次写入但保留临时文件，供下次续传。
    ///
    /// 返回前把缓冲区刷入磁盘并关闭文件句柄（Windows 上删除 / 替换都要求无句柄）。
    pub fn keep(mut self) -> Result<PullTarget, FsError> {
        self.file
            .flush()
            .map_err(|source| io_error(self.target.temp(), source))?;
        drop(self.file);
        Ok(self.target)
    }

    /// 临时文件路径。
    #[must_use]
    pub fn temp(&self) -> &Path {
        self.target.temp()
    }

    /// 最终目标路径（原子替换的落地位置）。
    #[must_use]
    pub fn target(&self) -> &Path {
        self.target.target()
    }
}

/// 创建（或确认）映射根内的一级目录，用于 `Pull` 目录条目。
pub fn ensure_directory(root: &Path, path: &PathBytes) -> Result<PathBuf, FsError> {
    validate_path(path)?;
    let root = fs::canonicalize(root).map_err(|source| io_error(root, source))?;
    let relative = platform::decode_relative_path(path)?;
    ensure_directories(&root, &relative)?;

    let directory = root.join(&relative);
    let metadata =
        fs::symlink_metadata(&directory).map_err(|source| io_error(&directory, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(FsError::PathRejected {
            path: path.display_lossy(),
            detail: "目标不是普通目录".to_owned(),
        });
    }
    Ok(directory)
}

/// 重新打开已替换的目标文件并落盘（`fsync`）。
///
/// 拉取先原子替换、后批量持久化：`FileSink::finish` 不再逐文件 `sync_all`，由调用方
/// 在报告成功前对本文件调用一次。必须在**哈希缓存写入之前**完成——断电丢掉内容时
/// 缓存行不存在，下一轮扫描必然重算哈希并自行纠正，不会把坏内容当成已同步。
pub fn sync_replaced(path: &Path) -> Result<(), FsError> {
    // Windows 的 FlushFileBuffers 需要写权限，不能用只读句柄。
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|source| io_error(path, source))?;
    file.sync_all().map_err(|source| io_error(path, source))?;
    Ok(())
}

/// 清理超过 [`STALE_TEMP_AGE`] 的拉取临时文件，返回删除数。
///
/// 只在映射目录存在时执行；活动中的临时文件会因为 mtime 较新而保留。
pub fn cleanup_stale_temps(root: &Path) -> Result<usize, FsError> {
    let temp_root = root.join(EXCLUDED_DIR).join(TEMP_DIR);
    let cutoff = SystemTime::now()
        .checked_sub(STALE_TEMP_AGE)
        .unwrap_or(UNIX_EPOCH);
    let mut removed = 0;
    let mut stack = vec![temp_root];
    while let Some(directory) = stack.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_error(&directory, source)),
        };
        for entry in entries {
            let entry = entry.map_err(|source| io_error(&directory, source))?;
            let file_type = entry
                .file_type()
                .map_err(|source| io_error(&entry.path(), source))?;
            if file_type.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(UNIX_EPOCH);
            if modified < cutoff {
                match fs::remove_file(entry.path()) {
                    Ok(()) => removed += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => return Err(io_error(&entry.path(), source)),
                }
            }
        }
    }
    Ok(removed)
}

fn validate_path(path: &PathBytes) -> Result<(), FsError> {
    // `.localsync/` 是排除区（回收站 / 冲突 / 拉取临时文件），对端清单不得写入。
    let first = path.segments().next().unwrap_or(&[]);
    let reserved = match platform::path_style() {
        localsync_proto::PathStyle::Sensitive => first == EXCLUDED_DIR.as_bytes(),
        localsync_proto::PathStyle::Insensitive => {
            first.eq_ignore_ascii_case(EXCLUDED_DIR.as_bytes())
        }
    };
    if reserved {
        return Err(FsError::PathRejected {
            path: path.display_lossy(),
            detail: format!("{EXCLUDED_DIR}/ 是保留排除区，不能作为拉取目标"),
        });
    }

    if platform::requires_windows_compat() {
        path.check_windows_compat()
            .map_err(|error| FsError::PathRejected {
                path: path.display_lossy(),
                detail: error.to_string(),
            })?;
    }
    Ok(())
}

/// 排除区（`.localsync`）的三种占位状态：文案要说明“为什么不行 / 怎么办”。
pub(crate) const EXCLUDED_LINK_DETAIL: &str = "映射根下的 `.localsync` 是符号链接：同步工具要用这个目录保存回收站、冲突副本与拉取临时文件，\
     不能重定向到别处。请先把它换回普通目录，再重试";
/// 排除区被同名普通文件占位。
pub(crate) const EXCLUDED_FILE_DETAIL: &str = "映射根下已有一个名为 `.localsync` 的文件：同步工具需要用它保存回收站、冲突副本与拉取临时文件。\
     请把它改名或移走后重试";
/// 排除区在另一个卷上（Unix 嵌套挂载点）。
pub(crate) const EXCLUDED_VOLUME_DETAIL: &str = "映射根下的 `.localsync` 位于另一个卷（嵌套挂载点）：回收站与临时文件必须与映射根同卷，\
     跨卷时不会退化或复制。请把这个挂载点移出共享目录";

/// 检查 `.localsync` 可用：必须是普通目录（或尚不存在），且与映射根同卷。
///
/// `root_volume` 为 `None` 时跳过卷判定（Windows 没有卷标识；此时目录联接已在
/// 符号链接分支被拒绝）。
pub(crate) fn check_excluded_area(root: &Path, root_volume: Option<u64>) -> Result<(), FsError> {
    let excluded = root.join(EXCLUDED_DIR);
    let reject = |detail: &str| FsError::PathRejected {
        path: excluded.display().to_string(),
        detail: detail.to_owned(),
    };
    match fs::symlink_metadata(&excluded) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(reject(EXCLUDED_LINK_DETAIL)),
        Ok(metadata) if !metadata.is_dir() => Err(reject(EXCLUDED_FILE_DETAIL)),
        Ok(metadata) => {
            let volume = localsync_platform::volume_id(&metadata);
            if localsync_platform::volumes_differ(root_volume, volume) {
                return Err(reject(EXCLUDED_VOLUME_DETAIL));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_error(&excluded, source)),
    }
}

/// 选择本机目录时的预检：该目录里的 `.localsync` 能不能用。
///
/// 不存在的路径直接放过（创建共享 / 接受映射由后续流程校验存在性）；这里只负责
/// 在用户**选定目录的那一刻**把布局问题说清楚，而不是等到第一次同步才失败。
pub fn check_reserved_area(root: &Path) -> Result<(), FsError> {
    let metadata = match fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(io_error(root, source)),
    };
    if !metadata.is_dir() {
        return Ok(());
    }
    check_excluded_area(root, localsync_platform::volume_id(&metadata))
}

/// 逐段创建目录链；已存在的段必须是普通目录，绝不跟随符号链接。
pub(crate) fn ensure_directories(root: &Path, relative: &Path) -> Result<(), FsError> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(FsError::PathRejected {
                path: relative.display().to_string(),
                detail: "相对路径含非普通段".to_owned(),
            });
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(FsError::PathRejected {
                    path: current.display().to_string(),
                    detail: "父目录链含符号链接".to_owned(),
                });
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(FsError::PathRejected {
                    path: current.display().to_string(),
                    detail: "父路径不是目录".to_owned(),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| io_error(&current, source))?;
                let metadata =
                    fs::symlink_metadata(&current).map_err(|source| io_error(&current, source))?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(FsError::PathRejected {
                        path: current.display().to_string(),
                        detail: "新建的父路径不是普通目录".to_owned(),
                    });
                }
            }
            Err(source) => return Err(io_error(&current, source)),
        }
    }
    Ok(())
}

/// `.localsync/tmp/<mapping_id>/`，排除区不会进入清单。
fn temp_dir(root: &Path, mapping_id: MappingId) -> Result<PathBuf, FsError> {
    let excluded = root.join(EXCLUDED_DIR);
    // 这里不传卷标识：拉取目标的跨卷判定由 `PullTarget::prepare` 统一做，
    // 这里只负责把“排除区被文件 / 链接占位”说清楚。
    check_excluded_area(root, None)?;
    match fs::symlink_metadata(&excluded) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&excluded).map_err(|source| io_error(&excluded, source))?;
        }
        Err(source) => return Err(io_error(&excluded, source)),
    }

    let temp_root = excluded.join(TEMP_DIR);
    match fs::symlink_metadata(&temp_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(FsError::PathRejected {
                path: temp_root.display().to_string(),
                detail: "临时目录是符号链接".to_owned(),
            });
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(FsError::PathRejected {
                path: temp_root.display().to_string(),
                detail: "临时目录不是目录".to_owned(),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&temp_root).map_err(|source| io_error(&temp_root, source))?;
        }
        Err(source) => return Err(io_error(&temp_root, source)),
    }

    let mapping_dir = temp_root.join(mapping_id.to_hex());
    match fs::symlink_metadata(&mapping_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(FsError::PathRejected {
            path: mapping_dir.display().to_string(),
            detail: "映射临时目录是符号链接".to_owned(),
        }),
        Ok(metadata) if metadata.is_dir() => Ok(mapping_dir),
        Ok(_) => Err(FsError::PathRejected {
            path: mapping_dir.display().to_string(),
            detail: "映射临时路径不是目录".to_owned(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&mapping_dir).map_err(|source| io_error(&mapping_dir, source))?;
            Ok(mapping_dir)
        }
        Err(source) => Err(io_error(&mapping_dir, source)),
    }
}

fn path_hash(path: &PathBytes) -> String {
    blake3::hash(path.as_bytes()).to_hex().to_string()
}

/// 重读临时文件前 `offset` 字节并更新哈希。
fn hash_prefix(path: &Path, offset: u64, hasher: &mut Hasher) -> Result<(), FsError> {
    let mut file = File::open(path).map_err(|source| io_error(path, source))?;
    let mut remaining = offset;
    let mut buffer = vec![0_u8; HASH_CHUNK_BYTES];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(HASH_CHUNK_BYTES as u64)).unwrap_or(0);
        let read = file
            .read(&mut buffer[..want])
            .map_err(|source| io_error(path, source))?;
        if read == 0 {
            return Err(FsError::SizeMismatch {
                path: path.display().to_string(),
                expected: offset,
                actual: offset - remaining,
            });
        }
        hasher.update(&buffer[..read]);
        remaining = remaining.saturating_sub(read as u64);
    }
    let metadata = fs::metadata(path).map_err(|source| io_error(path, source))?;
    if metadata.len() != offset {
        return Err(FsError::SizeMismatch {
            path: path.display().to_string(),
            expected: offset,
            actual: metadata.len(),
        });
    }
    Ok(())
}

fn io_error(path: &Path, source: std::io::Error) -> FsError {
    FsError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// 一次跨卷判定的输入。
///
/// 卷标识可以注入是刻意的：无特权测试造不出第二个卷，只能把判定逻辑单独抽出来测。
/// 文案要说清"哪一侧在根外的卷上"，而不是笼统地说两句不同卷。
pub(crate) struct VolumeCheck<'a> {
    /// 映射根所在卷。
    pub root: Option<u64>,
    /// 被搬运的一侧：(路径, 卷标识, 文案里的叫法)。
    pub source: (&'a Path, Option<u64>, &'a str),
    /// 落点一侧：(路径, 卷标识, 文案里的叫法)。
    pub base: (&'a Path, Option<u64>, &'a str),
    /// 动作描述，例如「无法把条目移入回收站」。
    pub action: &'a str,
}

impl VolumeCheck<'_> {
    /// 同卷返回 `None`；否则返回指出具体哪一侧在根外卷上的错误。
    pub(crate) fn error(self) -> Option<FsError> {
        if !localsync_platform::volumes_differ(self.source.1, self.base.1) {
            return None;
        }
        let source_outside = localsync_platform::volumes_differ(self.root, self.source.1);
        let base_outside = localsync_platform::volumes_differ(self.root, self.base.1);
        let (path, detail) = match (source_outside, base_outside) {
            (true, true) => (
                self.source.0,
                format!(
                    "{}：{}与{}分别位于映射根之外的不同卷：{} / {}。请先把这些挂载点移出共享目录；跨卷不做复制兜底",
                    self.action,
                    self.source.2,
                    self.base.2,
                    self.source.0.display(),
                    self.base.0.display()
                ),
            ),
            (false, true) => (
                self.base.0,
                format!(
                    "{}：{}位于映射根之外的卷（嵌套挂载点）：{}。请把这个挂载点移出共享目录，或改回普通目录；跨卷不做复制兜底",
                    self.action,
                    self.base.2,
                    self.base.0.display()
                ),
            ),
            _ => (
                self.source.0,
                format!(
                    "{}：{}位于映射根之外的卷（嵌套挂载点）：{}。请把它移出共享目录，或在本机加一条忽略规则；跨卷不做复制兜底",
                    self.action,
                    self.source.2,
                    self.source.0.display()
                ),
            ),
        };
        Some(FsError::CrossDevice {
            path: path.display().to_string(),
            detail,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, UNIX_EPOCH},
    };

    use localsync_proto::{Digest, MappingId, PathBytes};

    use super::*;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "localsync-fs-transfer-{label}-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn digest(bytes: &[u8]) -> Digest {
        Digest::from_bytes(*blake3::hash(bytes).as_bytes())
    }

    fn path(text: &str) -> PathBytes {
        PathBytes::from_utf8(text).unwrap()
    }

    fn mapping() -> MappingId {
        MappingId::from_bytes([7; 16])
    }

    #[test]
    fn prepare_creates_parents_and_reports_resume_length() {
        let root = temp_dir("prepare");
        let target = PullTarget::prepare(&root, mapping(), &path("a/b/c.txt")).unwrap();
        assert!(target.target().ends_with(Path::new("a/b/c.txt")));
        assert_eq!(target.resume_len(), 0);
        assert!(target.target().parent().unwrap().is_dir());
        assert!(target.temp().parent().unwrap().is_dir());

        fs::write(target.temp(), b"abc").unwrap();
        let again = PullTarget::prepare(&root, mapping(), &path("a/b/c.txt")).unwrap();
        assert_eq!(again.resume_len(), 3);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prepare_rejects_a_symlinked_parent() {
        #[cfg(unix)]
        {
            let root = temp_dir("symlink");
            let outside = temp_dir("outside");
            std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();

            let error = PullTarget::prepare(&root, mapping(), &path("link/file.txt")).unwrap_err();
            assert!(matches!(error, FsError::PathRejected { .. }));

            fs::remove_dir_all(root).unwrap();
            fs::remove_dir_all(outside).unwrap();
        }
    }

    #[test]
    fn prepare_rejects_the_excluded_directory() {
        let root = temp_dir("excluded");
        for name in [".localsync/evil", ".localsync/tmp/payload"] {
            let error = PullTarget::prepare(&root, mapping(), &path(name)).unwrap_err();
            assert!(
                matches!(error, FsError::PathRejected { .. }),
                "{name} 必须被拒绝：{error}"
            );
        }
        #[cfg(windows)]
        {
            let error =
                PullTarget::prepare(&root, mapping(), &path(".LOCALSYNC/evil")).unwrap_err();
            assert!(matches!(error, FsError::PathRejected { .. }));
        }
        // 嵌套同名目录是普通用户目录，允许。
        assert!(PullTarget::prepare(&root, mapping(), &path("a/.localsync/file")).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn prepare_rejects_windows_reserved_names() {
        let root = temp_dir("windows-names");
        for name in [
            "CON",
            "con.txt",
            "dir/PRN.log",
            "NUL",
            "COM1",
            "LPT9",
            "a:b",
            "q?.txt",
            "trailing.",
        ] {
            let error = PullTarget::prepare(&root, mapping(), &path(name)).unwrap_err();
            assert!(
                matches!(error, FsError::PathRejected { .. }),
                "{name} 必须被拒绝：{error}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sink_writes_verifies_and_atomically_replaces() {
        let root = temp_dir("sink");
        fs::write(root.join("file.txt"), b"old").unwrap();
        let target = PullTarget::prepare(&root, mapping(), &path("file.txt")).unwrap();
        let content = b"new contents";
        let mut sink =
            FileSink::begin(target, content.len() as u64, 0, digest(content), 1234).unwrap();
        sink.write(&content[..4]).unwrap();
        sink.write(&content[4..]).unwrap();
        let receipt = sink.finish().unwrap();

        assert_eq!(receipt.bytes, content.len() as u64);
        assert_eq!(receipt.resumed_from, 0);
        let disk = fs::metadata(root.join("file.txt")).unwrap();
        assert_eq!(
            receipt.mtime_ns,
            mtime_ns(Path::new("file.txt"), &disk).unwrap(),
            "收据必须报告落盘后的真实 mtime（哈希缓存依赖它命中）"
        );
        assert_eq!(fs::read(root.join("file.txt")).unwrap(), content);
        assert!(
            !root
                .join(".localsync/tmp")
                .join(mapping().to_hex())
                .join(format!("{}{}", path_hash(&path("file.txt")), TEMP_SUFFIX))
                .exists()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resume_rehashes_prefix_and_keeps_content() {
        let root = temp_dir("resume");
        let content = b"0123456789abcdef";
        let target = PullTarget::prepare(&root, mapping(), &path("file.bin")).unwrap();
        let mut first =
            FileSink::begin(target, content.len() as u64, 0, digest(content), 0).unwrap();
        first.write(&content[..5]).unwrap();
        first.keep().unwrap();

        let target = PullTarget::prepare(&root, mapping(), &path("file.bin")).unwrap();
        assert_eq!(target.resume_len(), 5);
        let mut second =
            FileSink::begin(target, content.len() as u64, 5, digest(content), 0).unwrap();
        second.write(&content[5..]).unwrap();
        let receipt = second.finish().unwrap();

        assert_eq!(receipt.resumed_from, 5);
        assert_eq!(fs::read(root.join("file.bin")).unwrap(), content);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hash_mismatch_deletes_temp_and_keeps_target() {
        let root = temp_dir("mismatch");
        fs::write(root.join("file.txt"), b"old").unwrap();
        let target = PullTarget::prepare(&root, mapping(), &path("file.txt")).unwrap();
        let mut sink = FileSink::begin(target, 3, 0, digest(b"different"), 0).unwrap();
        sink.write(b"new").unwrap();
        let error = sink.finish().unwrap_err();
        assert!(matches!(error, FsError::DigestMismatch { .. }));
        assert_eq!(fs::read(root.join("file.txt")).unwrap(), b"old");
        assert!(
            !root
                .join(".localsync/tmp")
                .join(mapping().to_hex())
                .join(format!("{}{}", path_hash(&path("file.txt")), TEMP_SUFFIX))
                .exists()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn zero_length_file_has_empty_content_hash() {
        let root = temp_dir("empty");
        let target = PullTarget::prepare(&root, mapping(), &path("empty.bin")).unwrap();
        let sink = FileSink::begin(target, 0, 0, digest(b""), 0).unwrap();
        sink.finish().unwrap();
        assert_eq!(fs::read(root.join("empty.bin")).unwrap(), b"");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn write_past_declared_size_is_rejected() {
        let root = temp_dir("past-size");
        let target = PullTarget::prepare(&root, mapping(), &path("file.bin")).unwrap();
        let mut sink = FileSink::begin(target, 4, 0, digest(b"four"), 0).unwrap();
        assert!(matches!(
            sink.write(b"12345"),
            Err(FsError::SizeMismatch { .. })
        ));
        assert_eq!(sink.received(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_temp_cleanup_only_removes_old_files() {
        let root = temp_dir("cleanup");
        let target = PullTarget::prepare(&root, mapping(), &path("file.bin")).unwrap();
        fs::write(target.temp(), b"partial").unwrap();
        assert_eq!(cleanup_stale_temps(&root).unwrap(), 0);

        let old = SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60);
        OpenOptions::new()
            .write(true)
            .open(target.temp())
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(cleanup_stale_temps(&root).unwrap(), 1);
        assert!(!target.temp().exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn volume_check_names_the_side_outside_the_root_volume() {
        let entry = Path::new("/maps/docs/mnt/a.bin");
        let base = Path::new("/maps/docs/.localsync/trash");

        let check = |root: Option<u64>, source: Option<u64>, base_volume: Option<u64>| {
            VolumeCheck {
                root,
                source: (entry, source, "条目"),
                base: (base, base_volume, "回收站"),
                action: "无法把条目移入回收站",
            }
            .error()
        };

        assert!(check(Some(1), Some(1), Some(1)).is_none(), "同卷不报错");
        assert!(
            check(None, None, None).is_none(),
            "Windows 无卷标识时一律不报错"
        );

        // 条目在根外的卷上：点名「条目」，并给出忽略规则这条处置方式。
        match check(Some(1), Some(2), Some(1)) {
            Some(FsError::CrossDevice { path, detail }) => {
                assert_eq!(path, "/maps/docs/mnt/a.bin");
                assert!(detail.contains("条目位于映射根之外的卷"), "{detail}");
                assert!(detail.contains("忽略规则"), "{detail}");
            }
            other => panic!("期望 CrossDevice，得到 {other:?}"),
        }

        // `.localsync` 本身是挂载点：不能只怪条目，要点名保留区。
        match check(Some(1), Some(1), Some(2)) {
            Some(FsError::CrossDevice { path, detail }) => {
                assert_eq!(path, "/maps/docs/.localsync/trash");
                assert!(detail.contains("回收站位于映射根之外的卷"), "{detail}");
                assert!(detail.contains("移出共享目录"), "{detail}");
            }
            other => panic!("期望 CrossDevice，得到 {other:?}"),
        }

        // 两侧都在根外的不同卷：两个路径都要点名，不能只说“不在同一卷”。
        match check(Some(1), Some(2), Some(3)) {
            Some(FsError::CrossDevice { detail, .. }) => {
                assert!(detail.contains("分别位于映射根之外的不同卷"), "{detail}");
                assert!(detail.contains("/maps/docs/mnt/a.bin"), "{detail}");
                assert!(detail.contains("/maps/docs/.localsync/trash"), "{detail}");
            }
            other => panic!("期望 CrossDevice，得到 {other:?}"),
        }
    }

    #[test]
    fn reserved_area_must_be_a_plain_directory() {
        let root = temp_dir("reserved");

        // 尚不存在：可以使用，用到时才创建。
        assert!(check_reserved_area(&root).is_ok());

        // 同名普通文件占位：说清它挡了什么、要怎么做。
        fs::write(root.join(".localsync"), b"occupied").unwrap();
        let text = check_reserved_area(&root).unwrap_err().to_string();
        assert!(text.contains(".localsync"), "{text}");
        assert!(text.contains("改名或移走"), "{text}");
        fs::remove_file(root.join(".localsync")).unwrap();

        // 普通目录：通过，子区照建。
        fs::create_dir(root.join(".localsync")).unwrap();
        assert!(check_reserved_area(&root).is_ok());
        fs::create_dir_all(root.join(".localsync/trash/1")).unwrap();
        assert!(check_reserved_area(&root).is_ok());

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reserved_area_rejects_a_symlinked_excluded_directory() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("reserved-link");
        let elsewhere = temp_dir("reserved-target");
        symlink(&elsewhere, root.join(".localsync")).unwrap();

        let text = check_reserved_area(&root).unwrap_err().to_string();
        assert!(text.contains("符号链接"), "{text}");
        assert!(text.contains("换回普通目录"), "{text}");

        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(elsewhere).unwrap();
    }

    #[test]
    fn pull_target_explains_a_blocked_localsync_area() {
        let root = temp_dir("pull-blocked");
        fs::write(root.join(".localsync"), b"occupied").unwrap();

        let error = PullTarget::prepare(&root, mapping(), &path("a.bin")).unwrap_err();
        let text = error.to_string();
        assert!(text.contains(".localsync"), "{text}");
        assert!(text.contains("改名或移走"), "{text}");

        fs::remove_dir_all(root).unwrap();
    }
}
