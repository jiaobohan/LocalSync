//! 回收站与冲突归档：把本机条目移出清单、保留可撤销副本。
//!
//! 规格：`doc/Design.md`「严格模式的删除规则」「冲突三选一」、
//! `doc/StateMachine.md` 第三、四节、`doc/Database.md` 第 7 表。
//!
//! 布局（都在映射根的排除区内，不进入清单）：
//!
//! ```text
//! <root>/.localsync/trash/<时间戳>[-序号]/<相对路径>
//! <root>/.localsync/conflicts/<时间戳>[-序号]/<相对路径>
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

use crate::{FsError, scan::EXCLUDED_DIR, transfer::ensure_directories};

/// 回收站目录名（`.localsync/` 下一层）。
pub const TRASH_DIR: &str = "trash";
/// 冲突归档目录名（`.localsync/` 下一层）。
pub const CONFLICT_DIR: &str = "conflicts";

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
    let root = canonical_root(root)?;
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
    let base = ensure_directory_area(&root, TRASH_DIR)?;
    let directory = create_unique_dir(&base, now_ms)?;
    let destination = directory.join(&relative);
    ensure_parent(&root, &destination)?;
    fs::rename(&source, &destination).map_err(|source_error| FsError::Io {
        path: format!("{} → {}", source.display(), destination.display()),
        source: source_error,
    })?;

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
    let root = canonical_root(root)?;
    let relative = platform::decode_relative_path(path)?;
    reject_excluded(&relative)?;
    let source = root.join(&relative);
    let metadata = symlink_metadata(&source)?;
    if metadata.file_type().is_symlink() {
        return Err(rejected(&source, "条目是符号链接，拒绝归档"));
    }

    let base = ensure_directory_area(&root, CONFLICT_DIR)?;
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
    let root = canonical_root(root)?;
    ensure_normal(original_relative)?;
    reject_excluded(original_relative)?;
    ensure_trash_path(trash_relative)?;

    ensure_directory_area(&root, TRASH_DIR)?;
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
    fs::rename(&source, &target).map_err(|source_error| FsError::Io {
        path: format!("{} → {}", source.display(), target.display()),
        source: source_error,
    })
}

/// 删除回收站中的条目。返回是否真的删除了内容（`false` = 本来就不存在）。
///
/// 调用方成功后再删除 `trash_index` 行；删除失败不得删行。
pub fn remove_trash(root: &Path, trash_relative: &Path) -> Result<bool, FsError> {
    let root = canonical_root(root)?;
    ensure_trash_path(trash_relative)?;
    ensure_directory_area(&root, TRASH_DIR)?;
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

fn canonical_root(root: &Path) -> Result<PathBuf, FsError> {
    let root = fs::canonicalize(root).map_err(|source| io_error(root, source))?;
    let metadata = fs::symlink_metadata(&root).map_err(|source| io_error(&root, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(FsError::NotADirectory {
            path: root.display().to_string(),
        });
    }
    Ok(root)
}

/// 确认 `.localsync/<area>/` 存在且父目录链没有符号链接。
fn ensure_directory_area(root: &Path, area: &str) -> Result<PathBuf, FsError> {
    let relative = Path::new(EXCLUDED_DIR).join(area);
    ensure_directories(root, &relative)?;
    Ok(root.join(relative))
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
}
