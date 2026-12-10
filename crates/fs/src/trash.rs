//! 回收站与冲突归档：把本机条目移出清单、保留可撤销副本。
//!
//! 规格：`doc/Design.md`「严格模式的删除规则」「冲突三选一」、
//! `doc/StateMachine.md` 第三、四节、`doc/Database.md` 第 7 表。
//!
//! 布局（都在映射根的排除区内，不进入清单）：
//!
//! ```text
//! <root>/.localsync/trash/<时间戳>[-序号>/<相对路径>
//! <root>/.localsync/trash/<时间戳>[-序号>/.localsync   ← 移动元数据（崩溃恢复用）
//! <root>/.localsync/conflicts/<时间戳>[-序号>/<相对路径>
//! ```
//!
//! 纪律：
//!
//! - 只移动，不复制、不直接删除；移动失败即中止该条目；
//! - 目标路径必须仍在映射根内，父目录链不跟随符号链接；
//! - 回收站与冲突目录由同一次操作独占创建，同一毫秒内多次删除用序号区分；
//! - 恢复要求目标路径不存在，绝不覆盖现有文件。

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use localsync_platform as platform;
use localsync_proto::{EntryKind, PathBytes, PathStyle};

use crate::{
    FsError,
    scan::EXCLUDED_DIR,
    transfer::{VolumeCheck, check_excluded_area, ensure_directories},
};

/// 回收站目录名（`.localsync/` 下一层）。
pub const TRASH_DIR: &str = "trash";
/// 冲突归档目录名（`.localsync/` 下一层）。
pub const CONFLICT_DIR: &str = "conflicts";
/// 回收站移动元数据文件名。
///
/// 放在时间戳目录内而不是数据库：文件移动与索引写入之间崩溃时，元数据仍在
/// 磁盘上，启动 / 下一轮同步据此补 `trash_index`。第一段 `.localsync` 是保留
/// 排除区，不可能与用户被移动的相对路径冲突。
pub const TRASH_META_FILE: &str = ".localsync";
const TRASH_META_MAGIC: &[u8; 4] = b"LST1";

/// 回收站中一条可恢复的条目（来自磁盘元数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    /// 原位置（相对映射根）。
    pub original_relative: PathBuf,
    /// 实际落点（相对映射根，位于 `.localsync/trash/` 下）。
    pub trash_relative: PathBuf,
    /// 文件 / 目录。
    pub kind: EntryKind,
    /// 文件字节数；目录为 0。
    pub size: u64,
    /// 删除时间（Unix 毫秒）。
    pub deleted_at: i64,
}

/// 一次移动的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedEntry {
    /// 原位置（相对映射根的本机路径）。
    pub original_relative: PathBuf,
    /// 实际落点（相对映射根的本机路径）。
    pub trash_relative: PathBuf,
    /// 文件 / 目录。
    pub kind: EntryKind,
    /// 文件字节数；目录为 0。
    pub size: u64,
}

/// 把映射根内的条目移入 `.localsync/trash/<时间戳>/`。
///
/// 调用方必须先确认该条目属于"本机独有"或"覆盖前旧版"，并在成功后写
/// `trash_index`。本函数不碰数据库。
pub fn move_to_trash(root: &Path, path: &PathBytes, now_ms: i64) -> Result<MovedEntry, FsError> {
    let (root, root_metadata) = canonical_root(root)?;
    let relative = platform::decode_relative_path(path)?;
    reject_excluded(&relative)?;
    let source = root.join(&relative);
    let metadata = symlink_metadata(&source)?;
    if metadata.file_type().is_symlink() {
        return Err(rejected(&source, "条目是符号链接，拒绝移动"));
    }

    let kind = if metadata.is_dir() {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    let size = if metadata.is_file() {
        metadata.len()
    } else {
        0
    };
    let base = ensure_directory_area(&root, &root_metadata, TRASH_DIR)?;
    // 回收站靠同卷 `rename` 保存内容：跨卷时不能"复制一份"退化，只能拒绝。
    ensure_same_volume(
        &root_metadata,
        (&source, &metadata, "条目"),
        (&base, "回收站"),
        "无法把条目移入回收站",
    )?;
    let directory = create_unique_dir(&base, now_ms)?;
    let destination = directory.join(&relative);
    ensure_parent(&root, &destination)?;
    // 先写元数据、再移动：移动成功后即使索引没写，下一轮也能补记。
    if let Err(error) = write_trash_meta(&directory, &relative, kind, size, now_ms) {
        let _ = fs::remove_dir_all(&directory);
        return Err(error);
    }
    if let Err(source_error) = fs::rename(&source, &destination) {
        let _ = fs::remove_dir_all(&directory);
        return Err(FsError::Io {
            path: format!("{} → {}", source.display(), destination.display()),
            source: source_error,
        });
    }

    let trash_relative = destination
        .strip_prefix(&root)
        .map_err(|_| rejected(&destination, "落点不在映射根内"))?
        .to_path_buf();
    Ok(MovedEntry {
        original_relative: relative,
        trash_relative,
        kind,
        size,
    })
}

/// 把映射根内的条目移入 `.localsync/conflicts/<时间戳>/`，返回相对映射根的落点。
///
/// 冲突归档不写 `trash_index`（规格只要求删除 / 覆盖进回收站）；文件名仍保留
/// 原相对路径，便于人工找回。
pub fn archive_conflict(root: &Path, path: &PathBytes, now_ms: i64) -> Result<PathBuf, FsError> {
    let (root, root_metadata) = canonical_root(root)?;
    let relative = platform::decode_relative_path(path)?;
    reject_excluded(&relative)?;
    let source = root.join(&relative);
    let metadata = symlink_metadata(&source)?;
    if metadata.file_type().is_symlink() {
        return Err(rejected(&source, "条目是符号链接，拒绝归档"));
    }

    let base = ensure_directory_area(&root, &root_metadata, CONFLICT_DIR)?;
    ensure_same_volume(
        &root_metadata,
        (&source, &metadata, "条目"),
        (&base, "冲突归档目录"),
        "无法把本机版本归档到冲突目录",
    )?;
    let directory = create_unique_dir(&base, now_ms)?;
    let destination = directory.join(&relative);
    ensure_parent(&root, &destination)?;
    fs::rename(&source, &destination).map_err(|source_error| FsError::Io {
        path: format!("{} → {}", source.display(), destination.display()),
        source: source_error,
    })?;

    destination
        .strip_prefix(&root)
        .map(Path::to_path_buf)
        .map_err(|_| rejected(&destination, "落点不在映射根内"))
}

/// 把回收站中的条目恢复到原位置。
///
/// 目标已存在时拒绝（绝不覆盖）；父目录链逐段创建且不跟随符号链接。
pub fn restore_from_trash(
    root: &Path,
    original_relative: &Path,
    trash_relative: &Path,
) -> Result<(), FsError> {
    let (root, root_metadata) = canonical_root(root)?;
    ensure_normal(original_relative)?;
    reject_excluded(original_relative)?;
    ensure_trash_path(trash_relative)?;

    ensure_directory_area(&root, &root_metadata, TRASH_DIR)?;
    let source = root.join(trash_relative);
    let target = root.join(original_relative);

    let metadata = symlink_metadata(&source)?;
    if metadata.file_type().is_symlink() {
        return Err(rejected(&source, "回收站条目是符号链接，拒绝恢复"));
    }
    match fs::symlink_metadata(&target) {
        Ok(_) => {
            return Err(rejected(
                &target,
                "恢复目标已存在；请先移走现有文件，回收站不会覆盖它",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source_error) => {
            return Err(io_error(&target, source_error));
        }
    }

    let parent = original_relative.parent().unwrap_or_else(|| Path::new(""));
    ensure_directories(&root, parent)?;
    // 恢复同样是一条 `rename`：目标所在卷必须与回收站副本一致。
    let parent_path = if parent.as_os_str().is_empty() {
        root.clone()
    } else {
        root.join(parent)
    };
    ensure_same_volume(
        &root_metadata,
        (&source, &metadata, "回收站副本"),
        (&parent_path, "恢复目标所在目录"),
        "无法把条目恢复回原路径",
    )?;
    fs::rename(&source, &target).map_err(|source_error| FsError::Io {
        path: format!("{} → {}", source.display(), target.display()),
        source: source_error,
    })
}

/// 删除回收站中的条目。返回是否真的删除了内容（`false` = 本来就不存在）。
///
/// 调用方成功后再删除 `trash_index` 行；删除失败不得删行。
pub fn remove_trash(root: &Path, trash_relative: &Path) -> Result<bool, FsError> {
    let (root, root_metadata) = canonical_root(root)?;
    ensure_trash_path(trash_relative)?;
    ensure_directory_area(&root, &root_metadata, TRASH_DIR)?;
    let source = root.join(trash_relative);
    let metadata = match fs::symlink_metadata(&source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source_error) => return Err(io_error(&source, source_error)),
    };
    if metadata.file_type().is_symlink() {
        return Err(rejected(&source, "回收站条目是符号链接，拒绝清理"));
    }
    if metadata.is_dir() {
        fs::remove_dir_all(&source).map_err(|source_error| io_error(&source, source_error))?;
    } else {
        fs::remove_file(&source).map_err(|source_error| io_error(&source, source_error))?;
    }
    Ok(true)
}

/// 回收站落点是否仍然存在（`trash list` 的 `缺失` 判定用）。
#[must_use]
pub fn trash_exists(root: &Path, trash_relative: &Path) -> bool {
    root.join(trash_relative).symlink_metadata().is_ok()
}

/// 回收站条目当前是否可以恢复：副本存在且原路径空闲。
///
/// 与 [`restore_from_trash`] 的拒绝条件共用同一条规则；界面据此禁用恢复按钮，
/// 并在已恢复的位置显示「目标已存在」。目标不可访问（非 NotFound）同样视为不可恢复。
#[must_use]
pub fn restore_available(root: &Path, original_relative: &Path, trash_relative: &Path) -> bool {
    trash_exists(root, trash_relative) && root.join(original_relative).symlink_metadata().is_err()
}

/// 列出回收站中由 [`move_to_trash`] 写入且副本仍在的条目。
///
/// 只读取带元数据的目录；损坏 / 旧版目录跳过，不影响其它条目。
#[must_use = "回收站条目需要被索引或展示"]
pub fn list_trash(root: &Path) -> Result<Vec<TrashItem>, FsError> {
    let (root, _root_metadata) = canonical_root(root)?;
    let base = root.join(EXCLUDED_DIR).join(TRASH_DIR);
    let entries = match fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(io_error(&base, source)),
    };

    let mut items = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| io_error(&base, source))?;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_error(&path, source)),
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        let meta_path = path.join(TRASH_META_FILE);
        let bytes = match fs::read(&meta_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_error(&meta_path, source)),
        };
        let Some(meta) = decode_trash_meta(&bytes) else {
            continue;
        };
        let trash_relative = path.join(&meta.original_relative);
        if fs::symlink_metadata(&trash_relative).is_err() {
            continue;
        }
        let relative = trash_relative
            .strip_prefix(&root)
            .map_err(|_| rejected(&trash_relative, "回收站落点不在映射根内"))?
            .to_path_buf();
        items.push(TrashItem {
            original_relative: meta.original_relative,
            trash_relative: relative,
            kind: meta.kind,
            size: meta.size,
            deleted_at: meta.deleted_at,
        });
    }
    items.sort_by(|a, b| a.trash_relative.cmp(&b.trash_relative));
    Ok(items)
}

struct TrashMeta {
    original_relative: PathBuf,
    kind: EntryKind,
    size: u64,
    deleted_at: i64,
}

fn write_trash_meta(
    directory: &Path,
    relative: &Path,
    kind: EntryKind,
    size: u64,
    deleted_at: i64,
) -> Result<(), FsError> {
    let encoded = platform::encode_path(relative)?;
    let length =
        u32::try_from(encoded.len()).map_err(|_| rejected(relative, "回收站元数据路径过长"))?;
    let mut bytes = Vec::with_capacity(4 + 1 + 8 + 8 + 4 + encoded.len());
    bytes.extend_from_slice(TRASH_META_MAGIC);
    bytes.push(kind as u8);
    bytes.extend_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(&deleted_at.to_le_bytes());
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&encoded);
    let path = directory.join(TRASH_META_FILE);
    fs::write(&path, bytes).map_err(|source| io_error(&path, source))
}

fn decode_trash_meta(bytes: &[u8]) -> Option<TrashMeta> {
    if bytes.len() < 4 + 1 + 8 + 8 + 4 || &bytes[..4] != TRASH_META_MAGIC {
        return None;
    }
    let kind = match bytes[4] {
        0 => EntryKind::File,
        1 => EntryKind::Dir,
        _ => return None,
    };
    let size = u64::from_le_bytes(bytes[5..13].try_into().ok()?);
    let deleted_at = i64::from_le_bytes(bytes[13..21].try_into().ok()?);
    let length = u32::from_le_bytes(bytes[21..25].try_into().ok()?);
    let length = usize::try_from(length).ok()?;
    let encoded = bytes.get(25..)?.get(..length)?;
    let relative = platform::decode_path(encoded).ok()?;
    if ensure_normal(&relative).is_err() || reject_excluded(&relative).is_err() {
        return None;
    }
    Some(TrashMeta {
        original_relative: relative,
        kind,
        size,
        deleted_at,
    })
}

fn canonical_root(root: &Path) -> Result<(PathBuf, fs::Metadata), FsError> {
    let root = fs::canonicalize(root).map_err(|source| io_error(root, source))?;
    let metadata = fs::symlink_metadata(&root).map_err(|source| io_error(&root, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(FsError::NotADirectory {
            path: root.display().to_string(),
        });
    }
    Ok((root, metadata))
}

/// 确认 `.localsync/<area>/` 存在且可以写入。
///
/// 先单独看排除区，是为了把"用户目录里已有一个叫 `.localsync` 的文件 / 链接"
/// 变成一句能照着做的说明，而不是 `父路径不是目录` 这种内部术语。
fn ensure_directory_area(
    root: &Path,
    root_metadata: &fs::Metadata,
    area: &str,
) -> Result<PathBuf, FsError> {
    check_excluded_area(root, platform::volume_id(root_metadata))?;
    let relative = Path::new(EXCLUDED_DIR).join(area);
    ensure_directories(root, &relative)?;
    Ok(root.join(relative))
}

/// 源与落点必须同卷：回收站 / 冲突归档 / 恢复都只靠 `rename`，不存在复制兜底。
fn ensure_same_volume(
    root_metadata: &fs::Metadata,
    source: (&Path, &fs::Metadata, &str),
    base: (&Path, &str),
    action: &str,
) -> Result<(), FsError> {
    let base_metadata =
        fs::symlink_metadata(base.0).map_err(|source_error| io_error(base.0, source_error))?;
    VolumeCheck {
        root: platform::volume_id(root_metadata),
        source: (source.0, platform::volume_id(source.1), source.2),
        base: (base.0, platform::volume_id(&base_metadata), base.1),
        action,
    }
    .error()
    .map_or(Ok(()), Err)
}

/// 独占创建一个时间戳目录；同一毫秒内重复删除用 `-1`、`-2` 区分。
fn create_unique_dir(base: &Path, now_ms: i64) -> Result<PathBuf, FsError> {
    for suffix in 0_u32..=u32::MAX {
        let name = if suffix == 0 {
            now_ms.to_string()
        } else {
            format!("{now_ms}-{suffix}")
        };
        let candidate = base.join(name);
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(io_error(&candidate, source)),
        }
    }
    Err(rejected(base, "无法分配唯一的回收站目录名"))
}

fn ensure_parent(root: &Path, destination: &Path) -> Result<(), FsError> {
    let parent = destination
        .parent()
        .ok_or_else(|| rejected(destination, "落点没有父目录"))?;
    let relative = parent
        .strip_prefix(root)
        .map_err(|_| rejected(parent, "落点父目录不在映射根内"))?;
    ensure_directories(root, relative)
}

fn reject_excluded(relative: &Path) -> Result<(), FsError> {
    ensure_normal(relative)?;
    let first = relative
        .components()
        .find_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .unwrap_or_default();
    let excluded = match platform::path_style() {
        PathStyle::Sensitive => first == std::ffi::OsStr::new(EXCLUDED_DIR),
        PathStyle::Insensitive => first.to_string_lossy().eq_ignore_ascii_case(EXCLUDED_DIR),
    };
    if excluded {
        return Err(rejected(
            relative,
            &format!("{EXCLUDED_DIR}/ 是保留排除区，不能移动 / 恢复"),
        ));
    }
    Ok(())
}

fn ensure_trash_path(trash_relative: &Path) -> Result<(), FsError> {
    ensure_normal(trash_relative)?;
    let mut components = trash_relative.components();
    let excluded = components.next();
    let trash = components.next();
    let valid = match excluded {
        Some(Component::Normal(name)) => match platform::path_style() {
            PathStyle::Sensitive => name == std::ffi::OsStr::new(EXCLUDED_DIR),
            PathStyle::Insensitive => name.to_string_lossy().eq_ignore_ascii_case(EXCLUDED_DIR),
        },
        _ => false,
    };
    let valid_trash = match trash {
        Some(Component::Normal(name)) => match platform::path_style() {
            PathStyle::Sensitive => name == std::ffi::OsStr::new(TRASH_DIR),
            PathStyle::Insensitive => name.to_string_lossy().eq_ignore_ascii_case(TRASH_DIR),
        },
        _ => false,
    };
    if !valid || !valid_trash {
        return Err(rejected(
            trash_relative,
            &format!("不是 {EXCLUDED_DIR}/{TRASH_DIR}/ 下的路径"),
        ));
    }
    Ok(())
}

fn ensure_normal(relative: &Path) -> Result<(), FsError> {
    if relative.as_os_str().is_empty() || relative.is_absolute() {
        return Err(rejected(relative, "必须是映射根内的相对路径"));
    }
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(rejected(relative, "路径含非普通段"));
        }
    }
    Ok(())
}

fn symlink_metadata(path: &Path) -> Result<fs::Metadata, FsError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(rejected(path, "条目不存在"))
        }
        Err(source) => Err(io_error(path, source)),
    }
}

fn rejected(path: &Path, detail: &str) -> FsError {
    FsError::PathRejected {
        path: path.display().to_string(),
        detail: detail.to_owned(),
    }
}

fn io_error(path: &Path, source: std::io::Error) -> FsError {
    FsError::Io {
        path: path.display().to_string(),
        source,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Self {
            let unique = format!(
                "localsync-fs-trash-{label}-{}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, relative: &str, contents: &[u8]) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, contents).unwrap();
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn path(text: &str) -> PathBytes {
        PathBytes::from_utf8(text).unwrap()
    }

    #[test]
    fn moves_files_and_directories_into_unique_trash_dirs() {
        let root = TempRoot::new("move");
        root.write("dir/a.txt", b"hello");
        root.write("b.txt", b"world");

        let first = move_to_trash(&root.0, &path("b.txt"), 1_000).unwrap();
        assert_eq!(first.kind, EntryKind::File);
        assert_eq!(first.size, 5);
        assert!(!root.0.join("b.txt").exists());
        assert!(root.0.join(&first.trash_relative).exists());

        let second = move_to_trash(&root.0, &path("dir"), 1_000).unwrap();
        assert_eq!(second.kind, EntryKind::Dir);
        assert_ne!(first.trash_relative, second.trash_relative);
        assert!(root.0.join(&second.trash_relative).join("a.txt").exists());
    }

    #[test]
    fn lists_moved_entries_from_disk_metadata() {
        let root = TempRoot::new("list");
        root.write("dir/a.txt", b"hello");
        root.write("b.txt", b"world");

        let file = move_to_trash(&root.0, &path("b.txt"), 1_000).unwrap();
        let directory = move_to_trash(&root.0, &path("dir"), 2_000).unwrap();
        let items = list_trash(&root.0).unwrap();
        assert_eq!(items.len(), 2, "每个时间戳目录只恢复一个被移动条目");

        let listed_file = items
            .iter()
            .find(|item| item.trash_relative == file.trash_relative)
            .unwrap();
        assert_eq!(listed_file.original_relative, Path::new("b.txt"));
        assert_eq!(listed_file.kind, EntryKind::File);
        assert_eq!(listed_file.size, 5);
        assert_eq!(listed_file.deleted_at, 1_000);

        let listed_dir = items
            .iter()
            .find(|item| item.trash_relative == directory.trash_relative)
            .unwrap();
        assert_eq!(listed_dir.original_relative, Path::new("dir"));
        assert_eq!(listed_dir.kind, EntryKind::Dir);
        assert_eq!(listed_dir.size, 0);
        assert_eq!(listed_dir.deleted_at, 2_000);
    }

    #[test]
    fn list_trash_skips_legacy_directories_without_metadata() {
        let root = TempRoot::new("legacy");
        root.write(".localsync/trash/123/legacy.txt", b"no meta");
        assert!(list_trash(&root.0).unwrap().is_empty());
    }

    #[test]
    fn archives_conflicts_outside_the_manifest() {
        let root = TempRoot::new("archive");
        root.write("a.txt", b"local");
        let archived = archive_conflict(&root.0, &path("a.txt"), 2_000).unwrap();
        assert!(archived.starts_with(Path::new(EXCLUDED_DIR).join(CONFLICT_DIR)));
        assert!(root.0.join(&archived).exists());
        assert!(!root.0.join("a.txt").exists());
    }

    #[test]
    fn restorable_tracks_the_restore_target() {
        let root = TempRoot::new("restorable");
        root.write("nested/a.txt", b"hello");
        let moved = move_to_trash(&root.0, &path("nested/a.txt"), 6_000).unwrap();
        assert!(restore_available(
            &root.0,
            &moved.original_relative,
            &moved.trash_relative
        ));

        root.write("nested/a.txt", b"occupied");
        assert!(
            !restore_available(&root.0, &moved.original_relative, &moved.trash_relative),
            "目标已存在时不得标记为可恢复"
        );

        fs::remove_file(root.0.join("nested/a.txt")).unwrap();
        assert!(restore_available(
            &root.0,
            &moved.original_relative,
            &moved.trash_relative
        ));

        // 副本丢失时也不可恢复。
        remove_trash(&root.0, &moved.trash_relative).unwrap();
        assert!(!restore_available(
            &root.0,
            &moved.original_relative,
            &moved.trash_relative
        ));
    }

    #[test]
    fn restore_refuses_to_overwrite_and_roundtrips() {
        let root = TempRoot::new("restore");
        root.write("nested/a.txt", b"hello");
        let moved = move_to_trash(&root.0, &path("nested/a.txt"), 3_000).unwrap();
        assert!(!root.0.join("nested/a.txt").exists());

        restore_from_trash(&root.0, &moved.original_relative, &moved.trash_relative).unwrap();
        assert_eq!(fs::read(root.0.join("nested/a.txt")).unwrap(), b"hello");

        root.write("nested/a.txt", b"occupied");
        let moved = move_to_trash(&root.0, &path("nested/a.txt"), 4_000).unwrap();
        root.write("nested/a.txt", b"new");
        assert!(
            restore_from_trash(&root.0, &moved.original_relative, &moved.trash_relative).is_err(),
            "目标存在时必须拒绝恢复"
        );
        assert_eq!(fs::read(root.0.join("nested/a.txt")).unwrap(), b"new");
    }

    #[test]
    fn restore_rejects_paths_outside_the_trash_area() {
        let root = TempRoot::new("restore-escape");
        root.write("a.txt", b"hello");
        assert!(
            restore_from_trash(&root.0, Path::new("a.txt"), Path::new("a.txt")).is_err(),
            "源路径必须位于 .localsync/trash 下"
        );
        assert!(
            restore_from_trash(
                &root.0,
                Path::new("../escape"),
                Path::new(".localsync/trash/1/a.txt")
            )
            .is_err()
        );
    }

    #[test]
    fn remove_trash_is_idempotent_and_scoped() {
        let root = TempRoot::new("remove");
        root.write("a.txt", b"hello");
        let moved = move_to_trash(&root.0, &path("a.txt"), 5_000).unwrap();
        assert!(remove_trash(&root.0, &moved.trash_relative).unwrap());
        assert!(!remove_trash(&root.0, &moved.trash_relative).unwrap());
        assert!(remove_trash(&root.0, Path::new("a.txt")).is_err());
    }

    #[test]
    fn the_excluded_directory_can_never_be_trashed() {
        let root = TempRoot::new("excluded");
        root.write(".localsync/secret", b"x");
        assert!(move_to_trash(&root.0, &path(".localsync"), 1).is_err());
        assert!(archive_conflict(&root.0, &path(".localsync/secret"), 1).is_err());
    }

    #[test]
    fn a_file_named_localsync_is_explained_at_move_time() {
        let root = TempRoot::new("blocked-area");
        root.write("a.txt", b"hello");
        root.write(".localsync", b"occupied");

        let text = move_to_trash(&root.0, &path("a.txt"), 1)
            .unwrap_err()
            .to_string();
        assert!(text.contains(".localsync"), "{text}");
        assert!(
            text.contains("改名或移走"),
            "必须是能照做的说明，而不是父路径不是目录：{text}"
        );
    }

    #[test]
    fn same_volume_entries_keep_using_rename_only() {
        // 同卷是唯一支持的情形：移动 → 恢复全程不碰字节，也不产生临时副本。
        let root = TempRoot::new("same-volume");
        root.write("nested/big.bin", b"0123456789");
        let moved = move_to_trash(&root.0, &path("nested/big.bin"), 9_000).unwrap();
        let trash_dir = root.0.join(&moved.trash_relative);
        assert_eq!(fs::read(&trash_dir).unwrap(), b"0123456789");
        // 时间戳目录里只有元数据与原路径结构：没有 `.part` 之类的复制暂存。
        let trash_base = root.0.join(EXCLUDED_DIR).join(TRASH_DIR);
        let timestamp_dirs: Vec<_> = fs::read_dir(&trash_base).unwrap().collect();
        assert_eq!(timestamp_dirs.len(), 1, "一次移动只建一个时间戳目录");
        let mut names: Vec<String> = fs::read_dir(timestamp_dirs[0].as_ref().unwrap().path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [TRASH_META_FILE.to_owned(), "nested".to_owned()],
            "{names:?}"
        );

        restore_from_trash(&root.0, &moved.original_relative, &moved.trash_relative).unwrap();
        assert_eq!(
            fs::read(root.0.join("nested/big.bin")).unwrap(),
            b"0123456789"
        );
    }
}
