//! 平台归一化：路径风格、根路径重叠、mtime 容差。
//!
//! 规格：`doc/Design.md`「差异判定与基线」「平台要点」、`doc/Protocol.md`「路径编码」。
//!
//! 这里是**唯一**出现 `cfg(target_os)` 的地方；业务层只拿 [`PathStyle`] 与
//! [`RootKey`] 这类纯数据。

use std::path::{Component, Path, PathBuf};

use localsync_proto::PathStyle;

use crate::{PlatformError, Result};

/// 本机文件系统的路径比较风格。
///
/// - Windows / Android：大小写不敏感（`Insensitive`），比对方仍是保守的 ASCII 折叠；
/// - Debian：大小写敏感，按原始字节。
#[must_use]
pub const fn path_style() -> PathStyle {
    #[cfg(any(windows, target_os = "android"))]
    {
        PathStyle::Insensitive
    }
    #[cfg(not(any(windows, target_os = "android")))]
    {
        PathStyle::Sensitive
    }
}

/// FAT 类文件系统的 mtime 容差（2 秒粒度）。
pub const FAT_MTIME_TOLERANCE_NS: i64 = 2_000_000_000;
/// 其余文件系统的 mtime 容差（1 秒）。
pub const DEFAULT_MTIME_TOLERANCE_NS: i64 = 1_000_000_000;

/// 目标路径所在卷的 mtime 容差（纳秒）。
///
/// 容差**只**用于"是否需要重算哈希"的快速判等，不参与一致性裁决
/// （`doc/StateMachine.md`）。探测失败时退回 [`DEFAULT_MTIME_TOLERANCE_NS`]：
/// 宁可多重算一次哈希，也不会误判内容。
#[must_use]
pub fn mtime_tolerance_ns(path: &Path) -> i64 {
    #[cfg(windows)]
    {
        match windows_volume::is_fat(path) {
            Some(true) => FAT_MTIME_TOLERANCE_NS,
            Some(false) | None => DEFAULT_MTIME_TOLERANCE_NS,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        // Unix：ext4 / xfs / btrfs / tmpfs 均为纳秒级。FAT 挂载点少见，
        // 真遇到时只是多算一次哈希，不影响正确性。
        DEFAULT_MTIME_TOLERANCE_NS
    }
}

/// 根路径的归一化键：组件序列，用于"同一目录只能有一条映射"的判定。
///
/// 与 `proto::path::PathKey` 的区别：这是**本机绝对路径**（含盘符 / 根），
/// 编码是平台原生的（Windows 为 UTF-16LE 折叠后字节），不进入协议。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RootKey(Vec<Vec<u8>>);

impl RootKey {
    /// 组件数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 是否为空（非法根）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// 计算本机绝对路径的归一化键。
///
/// 相对路径返回错误：映射根必须是绝对路径。
pub fn root_key(path: &Path) -> Result<RootKey> {
    if !path.is_absolute() {
        return Err(PlatformError::InvalidRootPath {
            detail: "映射根必须是绝对路径".to_owned(),
        });
    }

    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                let bytes = encode_component(prefix.as_os_str())?;
                let mut tagged = Vec::with_capacity(bytes.len() + 1);
                tagged.push(b'p');
                tagged.extend_from_slice(&bytes);
                components.push(tagged);
            }
            Component::RootDir => components.push(b"/".to_vec()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(PlatformError::InvalidRootPath {
                    detail: "映射根不得包含 `..`".to_owned(),
                });
            }
            Component::Normal(segment) => {
                let bytes = encode_component(segment)?;
                let mut tagged = Vec::with_capacity(bytes.len() + 1);
                tagged.push(b'n');
                tagged.extend_from_slice(&bytes);
                components.push(tagged);
            }
        }
    }

    if components.is_empty() {
        return Err(PlatformError::InvalidRootPath {
            detail: "映射根为空".to_owned(),
        });
    }
    Ok(RootKey(components))
}

/// 两条根路径是否相等或互为祖先 / 后代（同一个目录树的重叠）。
///
/// 重叠的映射会重复扫描同一批文件，且删除时互相误伤，必须拒绝。
#[must_use]
pub fn roots_overlap(a: &RootKey, b: &RootKey) -> bool {
    let (shorter, longer) = if a.0.len() <= b.0.len() {
        (&a.0, &b.0)
    } else {
        (&b.0, &a.0)
    };
    longer.starts_with(shorter)
}

/// 把根路径编码为可持久化的字节（平台原生，`store` 不解释）。
pub fn root_bytes(path: &Path) -> Result<Vec<u8>> {
    super::path::encode_path(path)
}

/// 把持久化的根路径字节解码为本机路径。
pub fn root_from_bytes(bytes: &[u8]) -> Result<PathBuf> {
    super::path::decode_path(bytes)
}

fn encode_component(segment: &std::ffi::OsStr) -> Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Ok(segment.as_bytes().to_vec())
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let mut bytes = Vec::new();
        for unit in segment.encode_wide() {
            // 比较键折叠 ASCII 大小写，去掉段尾 `.` 与空格：Windows 上
            // `Foo.` 与 `foo` 指向同一目录。
            if unit == u16::from(b'\\') {
                break;
            }
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        while bytes.len() >= 2 {
            let last = u16::from_le_bytes([bytes[bytes.len() - 2], bytes[bytes.len() - 1]]);
            if last == u16::from(b' ') || last == u16::from(b'.') {
                bytes.truncate(bytes.len() - 2);
            } else {
                break;
            }
        }
        let (pairs, _rest) = bytes.as_chunks_mut::<2>();
        for pair in pairs {
            let unit = u16::from_le_bytes(*pair);
            let folded = if unit <= 0x7f {
                (unit as u8).to_ascii_lowercase() as u16
            } else {
                unit
            };
            pair.copy_from_slice(&folded.to_le_bytes());
        }
        Ok(bytes)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = segment;
        Err(PlatformError::UnsupportedOs)
    }
}

#[cfg(windows)]
mod windows_volume {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt as _, path::Path};

    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};

    /// 判断路径所在卷是否为 FAT / exFAT（2 秒 mtime 粒度）。
    ///
    /// 任何一步失败返回 `None`：调用方退回默认容差。
    #[allow(unsafe_code)]
    pub(super) fn is_fat(path: &Path) -> Option<bool> {
        use std::os::windows::ffi::OsStrExt as _;

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();

        let mut volume = [0_u16; 261];
        // SAFETY: `wide` 是以 NUL 结尾的合法路径；`volume` 与长度均由本函数持有。
        let ok = unsafe {
            GetVolumePathNameW(
                wide.as_ptr(),
                volume.as_mut_ptr(),
                u32::try_from(volume.len()).ok()?,
            )
        };
        if ok == 0 {
            return None;
        }

        let mut filesystem = [0_u16; 32];
        // SAFETY: `volume` 已由上面的调用写入并以 NUL 结尾；其余输出缓冲同样由
        // 本函数持有，且长度已按元素数传入。
        let ok = unsafe {
            GetVolumeInformationW(
                volume.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                filesystem.as_mut_ptr(),
                u32::try_from(filesystem.len()).ok()?,
            )
        };
        if ok == 0 {
            return None;
        }

        let end = filesystem
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(filesystem.len());
        let name = OsString::from_wide(&filesystem[..end]);
        let name = name.to_string_lossy().to_ascii_uppercase();
        Some(name.starts_with("FAT"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// 平台无关的绝对路径：测试机临时目录 + 给定段。
    fn abs(parts: &[&str]) -> PathBuf {
        let mut path = std::env::temp_dir();
        for part in parts {
            path.push(part);
        }
        path
    }

    #[test]
    fn sibling_roots_do_not_overlap() {
        let a = root_key(&abs(&["localsync-test", "a"])).unwrap();
        let b = root_key(&abs(&["localsync-test", "b"])).unwrap();
        assert!(!roots_overlap(&a, &b));
    }

    #[test]
    fn nested_roots_overlap_in_both_directions() {
        let parent = root_key(&abs(&["localsync-test", "a"])).unwrap();
        let child = root_key(&abs(&["localsync-test", "a", "b"])).unwrap();
        assert!(roots_overlap(&parent, &child));
        assert!(roots_overlap(&child, &parent));
    }

    #[test]
    fn same_root_overlaps() {
        let a = root_key(&abs(&["localsync-test", "a"])).unwrap();
        let b = root_key(&abs(&["localsync-test", "a"])).unwrap();
        assert!(roots_overlap(&a, &b));
    }

    #[test]
    fn prefix_string_but_not_component_is_not_overlap() {
        let a = root_key(&abs(&["localsync-test", "ab"])).unwrap();
        let b = root_key(&abs(&["localsync-test", "a"])).unwrap();
        assert!(!roots_overlap(&a, &b), "按组件比较，不做字符串前缀");
    }

    #[cfg(windows)]
    #[test]
    fn windows_case_folding_merges_roots() {
        let a = root_key(Path::new(r"C:\Data\A")).unwrap();
        let b = root_key(Path::new(r"c:\data\a")).unwrap();
        assert_eq!(a, b);
    }

    #[cfg(windows)]
    #[test]
    fn windows_trailing_dot_and_space_are_folded() {
        let a = root_key(Path::new(r"C:\Data\A")).unwrap();
        let b = root_key(Path::new(r"C:\Data\A. ")).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn relative_root_is_rejected() {
        assert!(matches!(
            root_key(Path::new("relative/dir")),
            Err(PlatformError::InvalidRootPath { .. })
        ));
    }

    #[test]
    fn tolerance_is_positive() {
        assert!(mtime_tolerance_ns(Path::new(".")) > 0);
    }
}
