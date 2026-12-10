//! 拉取落盘的平台差异：原子替换、mtime 保留、剩余空间。
//!
//! 规格：`doc/Design.md`「传输与执行」「平台要点」、`doc/Database.md` 第三节
//! （拉取落盘事务）。业务层只调用安全封装，`cfg` 与 `unsafe` 集中在本模块：
//!
//! - Unix：`rename` 原子替换；
//! - Windows：`ReplaceFileW`，目标不存在或失败时退回
//!   `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`；
//! - mtime 用标准库 `File::set_modified`（底层 `utimensat` / `SetFileTime`）；
//! - 剩余空间：Unix `statvfs`，Windows `GetDiskFreeSpaceExW`；
//! - 卷归属：Unix 用 `st_dev`，Windows 不做判定（目录联接与卷挂载点与符号链接
//!   同属 reparse point，已在扫描与回收站入口按"链接不跟随"拒绝）。

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{PlatformError, Result};

/// 原子地把 `temp` 替换为 `target`。
///
/// 调用前必须保证 `temp` 已写完并刷盘；失败时 `temp` 仍然存在，由调用方清理。
pub fn atomic_replace(temp: &Path, target: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::rename(temp, target)?;
        Ok(())
    }

    #[cfg(windows)]
    {
        windows_impl::atomic_replace(temp, target)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (temp, target);
        Err(PlatformError::UnsupportedOs)
    }
}

/// 把文件的修改时间设为 Unix 纪元纳秒。
///
/// 必须在目标文件可写时调用；跨文件系统的精度截断由调用方按容差处理。
pub fn set_mtime(path: &Path, mtime_ns: i64) -> Result<()> {
    let time = system_time_from_ns(mtime_ns)?;
    let file = fs::OpenOptions::new().write(true).open(path)?;
    file.set_modified(time)?;
    Ok(())
}

/// 路径所在卷可供当前进程使用的剩余字节数。
///
/// 探测失败返回错误；调用方不得在拿不到剩余空间时继续落盘大文件。
pub fn available_space(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(path).map_err(std::io::Error::from)?;
        // `rustix::fs::StatVfs` 的字段在所有平台上已规整为 `u64`。
        Ok(stat.f_frsize.saturating_mul(stat.f_bavail))
    }

    #[cfg(windows)]
    {
        windows_impl::available_space(path)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(PlatformError::UnsupportedOs)
    }
}

/// 元数据所属卷的标识；同一卷上的所有对象返回同一个值。
///
/// `None` 表示本平台无法或不需要区分卷：
///
/// - Unix 返回 `st_dev`；不同文件系统（含 bind mount、单独分区）必然不同；
/// - Windows 返回 `None`。目录联接与卷挂载点带 `IO_REPARSE_TAG_MOUNT_POINT`，
///   Rust 的 `symlink_metadata().file_type().is_symlink()` 对其返回 `true`，
///   因此扫描（`fs::scan`）与回收站入口（`fs::trash`）已在更早的位置按
///   "链接不跟随" 拒绝，不需要再比卷号。
#[must_use]
pub fn volume_id(metadata: &fs::Metadata) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(metadata.dev())
    }

    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

/// 两个卷标识是否属于不同的卷。
///
/// 只有两侧都拿得到标识且不相等才算跨卷；任一侧是 `None`（Windows）一律视为同卷，
/// 不让平台能力差异把主路径变成失败。
#[must_use]
pub const fn volumes_differ(left: Option<u64>, right: Option<u64>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    }
}

/// 本机是否必须执行 Windows 路径兼容检查（保留名、ADS、非法字符）。
///
/// Android 虽然大小写不敏感，但不是 Windows；检查由 `proto` 提供，本函数只判定平台。
#[must_use]
pub const fn requires_windows_compat() -> bool {
    cfg!(windows)
}

fn system_time_from_ns(mtime_ns: i64) -> Result<SystemTime> {
    let magnitude = Duration::from_nanos(mtime_ns.unsigned_abs());
    let time = if mtime_ns >= 0 {
        UNIX_EPOCH.checked_add(magnitude)
    } else {
        UNIX_EPOCH.checked_sub(magnitude)
    };
    time.ok_or(PlatformError::InvalidTimestamp { value: mtime_ns })
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_impl {
    use std::{ffi::c_void, io, os::windows::ffi::OsStrExt as _, path::Path, ptr};

    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GetLastError},
        Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
        },
    };

    use crate::{PlatformError, Result};

    pub(super) fn atomic_replace(temp: &Path, target: &Path) -> Result<()> {
        let temp_wide = wide(temp);
        let target_wide = wide(target);

        // 目标存在：优先 ReplaceFileW（保留 ACL 与目标属性）。
        let replaced = unsafe {
            ReplaceFileW(
                target_wide.as_ptr(),
                temp_wide.as_ptr(),
                ptr::null(),
                REPLACEFILE_IGNORE_MERGE_ERRORS,
                ptr::null::<c_void>(),
                ptr::null::<c_void>(),
            )
        };
        if replaced != 0 {
            return Ok(());
        }
        let replace_error = unsafe { GetLastError() };

        // 目标不存在（或 ReplaceFileW 不适用）：MoveFileExW 原子替换。
        let moved = unsafe {
            MoveFileExW(
                temp_wide.as_ptr(),
                target_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved != 0 {
            return Ok(());
        }
        let move_error = unsafe { GetLastError() };

        // 目标不存在时 ReplaceFileW 必然失败，优先报告 MoveFileExW 的错误；
        // 否则报告 ReplaceFileW 的原因，便于定位 ACL / 只读属性问题。
        let error =
            if replace_error == ERROR_FILE_NOT_FOUND || replace_error == ERROR_PATH_NOT_FOUND {
                move_error
            } else {
                replace_error
            };
        Err(PlatformError::Io(io::Error::from_raw_os_error(
            i32::try_from(error).unwrap_or(i32::MAX),
        )))
    }

    pub(super) fn available_space(path: &Path) -> Result<u64> {
        let wide = wide(path);
        let mut available = 0_u64;
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(PlatformError::Io(io::Error::last_os_error()));
        }
        Ok(available)
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::UNIX_EPOCH,
    };

    use super::*;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "localsync-platform-transfer-{label}-{}-{}-{}",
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

    #[test]
    fn atomic_replace_creates_and_overwrites() {
        let dir = temp_dir("replace");
        let target = dir.join("target.bin");
        let temp = dir.join("target.tmp");

        fs::write(&temp, b"new").unwrap();
        atomic_replace(&temp, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!temp.exists());

        fs::write(&temp, b"newer").unwrap();
        atomic_replace(&temp, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"newer");
        assert!(!temp.exists());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn set_mtime_roundtrips_within_filesystem_precision() {
        let dir = temp_dir("mtime");
        let path = dir.join("file.bin");
        fs::write(&path, b"x").unwrap();

        let expected_ns = 1_700_000_000_123_456_789_i64;
        set_mtime(&path, expected_ns).unwrap();

        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let actual_ns: i128 = match modified.duration_since(UNIX_EPOCH) {
            Ok(elapsed) => {
                i128::from(elapsed.as_secs()) * 1_000_000_000 + i128::from(elapsed.subsec_nanos())
            }
            Err(error) => {
                -i128::from(error.duration().as_secs()) * 1_000_000_000
                    - i128::from(error.duration().subsec_nanos())
            }
        };
        let difference = (actual_ns - i128::from(expected_ns)).abs();
        assert!(
            difference <= 1_000_000,
            "mtime 偏差 {difference} ns 超过 1 ms"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn available_space_is_positive() {
        let dir = temp_dir("space");
        assert!(available_space(&dir).unwrap() > 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn windows_compat_flag_matches_target() {
        assert_eq!(requires_windows_compat(), cfg!(windows));
    }

    #[test]
    fn volumes_differ_only_reports_two_known_different_ids() {
        assert!(!volumes_differ(Some(7), Some(7)));
        assert!(!volumes_differ(None, Some(7)));
        assert!(!volumes_differ(Some(7), None));
        assert!(!volumes_differ(None, None));
        assert!(volumes_differ(Some(7), Some(8)));
    }

    #[test]
    fn volume_id_is_uniform_inside_one_directory() {
        let dir = temp_dir("volume-id");
        let file = dir.join("a.bin");
        fs::write(&file, b"x").unwrap();

        let directory_volume = volume_id(&fs::metadata(&dir).unwrap());
        let file_volume = volume_id(&fs::metadata(&file).unwrap());
        assert_eq!(directory_volume, file_volume);
        assert!(!volumes_differ(directory_volume, file_volume));

        #[cfg(unix)]
        assert!(directory_volume.is_some(), "Unix 用 st_dev 判定卷归属");
        #[cfg(windows)]
        assert!(
            directory_volume.is_none(),
            "Windows 不做卷判定：目录联接 / 卷挂载点由符号链接拒绝覆盖"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn timestamps_before_epoch_are_representable() {
        // i64 纳秒的范围约 1678–2262，两端都在 SystemTime 的可表示区间内。
        assert!(system_time_from_ns(i64::MIN).is_ok());
        assert!(system_time_from_ns(i64::MAX).is_ok());
    }
}
