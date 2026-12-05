//! 本机路径与数据库字节的**无损**互转。
//!
//! `mappings.local_root` / `grants.root_path` 是 BLOB，`store` 不假设字符集，
//! 平台差异集中在这里：
//!
//! - Unix：`OsStr` 原始字节；
//! - Windows：UTF-16 code unit 按小端序存为字节。
//!
//! 两个方向都必须可逆，禁止 `to_string_lossy`。

use std::path::{Path, PathBuf};

use localsync_proto::{PathBytes, PathEncoding};

use crate::Result;

/// 把本机路径编码为可存入 SQLite BLOB 的字节。
pub fn encode_path(path: &Path) -> Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Ok(path.as_os_str().as_bytes().to_vec())
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let mut bytes = Vec::new();
        for unit in path.as_os_str().encode_wide() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        Ok(bytes)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(PlatformError::UnsupportedOs)
    }
}

/// 把映射根下的相对路径编码为协议路径（`/` 分隔、平台原生字节）。
///
/// - Unix：`OsStr` 原始字节；合法 UTF-8 标 `Utf8`，否则标 `Raw`；
/// - Windows：`OsStr` 是 UTF-16，编码为 UTF-8（`/` 分隔）；含孤立代理项等无法
///   表示为 UTF-8 的名字退回 UTF-16LE 字节并标 `Raw`（仅 Windows 端可还原）。
///
/// 结构校验（非空、无 `..`、无控制字符）由 [`PathBytes::new`] 完成；不合格的
/// 文件名由扫描层记为 issue，不进入清单。
pub fn encode_relative_path(path: &Path) -> Result<PathBytes> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let bytes = path.as_os_str().as_bytes().to_vec();
        let encoding = if std::str::from_utf8(&bytes).is_ok() {
            PathEncoding::Utf8
        } else {
            PathEncoding::Raw
        };
        Ok(PathBytes::new(encoding, bytes)?)
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .map(|unit| if unit == 0x5C { u16::from(b'/') } else { unit })
            .collect();
        match String::from_utf16(&wide) {
            Ok(text) => Ok(PathBytes::from_utf8(&text)?),
            Err(_) => {
                let mut bytes = Vec::with_capacity(wide.len() * 2);
                for unit in wide {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                Ok(PathBytes::new(PathEncoding::Raw, bytes)?)
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(PlatformError::UnsupportedOs)
    }
}

/// 把协议路径还原为映射根下的相对本机路径（拉取侧使用）。
pub fn decode_relative_path(path: &PathBytes) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;
        Ok(PathBuf::from(OsString::from_vec(path.as_bytes().to_vec())))
    }

    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt as _;

        use crate::PlatformError;

        match path.encoding() {
            PathEncoding::Utf8 => {
                let text = std::str::from_utf8(path.as_bytes()).map_err(|_| {
                    PlatformError::InvalidPathEncoding {
                        detail: "协议标记为 UTF-8 但字节非法",
                    }
                })?;
                Ok(PathBuf::from(text))
            }
            PathEncoding::Raw => {
                let bytes = path.as_bytes();
                if !bytes.len().is_multiple_of(2) {
                    return Err(PlatformError::InvalidPathEncoding {
                        detail: "Windows 原始路径必须是 UTF-16LE 字节",
                    });
                }
                let (pairs, _rest) = bytes.as_chunks::<2>();
                let wide: Vec<u16> = pairs
                    .iter()
                    .map(|pair| {
                        let unit = u16::from_le_bytes(*pair);
                        if unit == u16::from(b'/') { 0x5C } else { unit }
                    })
                    .collect();
                Ok(PathBuf::from(OsString::from_wide(&wide)))
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(PlatformError::UnsupportedOs)
    }
}

/// 把 SQLite BLOB 解码为本机路径。
pub fn decode_path(bytes: &[u8]) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;
        Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())))
    }

    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt as _;

        use crate::PlatformError;
        if !bytes.len().is_multiple_of(2) {
            return Err(PlatformError::InvalidPathEncoding {
                detail: "Windows 路径字节数必须为偶数（UTF-16 code unit）",
            });
        }
        let (pairs, _rest) = bytes.as_chunks::<2>();
        let wide: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        Ok(PathBuf::from(OsString::from_wide(&wide)))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = bytes;
        Err(PlatformError::UnsupportedOs)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use crate::PlatformError;

    #[test]
    fn path_roundtrip() {
        let path = PathBuf::from("数据/子目录/文件.txt");
        let bytes = encode_path(&path).unwrap();
        assert_eq!(decode_path(&bytes).unwrap(), path);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_roundtrip() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let raw = OsString::from_vec(vec![b'a', 0xff, b'b']);
        let path = PathBuf::from(raw);
        let bytes = encode_path(&path).unwrap();
        assert_eq!(bytes, vec![b'a', 0xff, b'b']);
        assert_eq!(decode_path(&bytes).unwrap(), path);
    }

    #[cfg(windows)]
    #[test]
    fn odd_length_bytes_are_rejected() {
        assert!(matches!(
            decode_path(&[0_u8; 3]),
            Err(PlatformError::InvalidPathEncoding { .. })
        ));
    }
}
