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

use crate::{PlatformError, Result};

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
        if bytes.len() % 2 != 0 {
            return Err(PlatformError::InvalidPathEncoding {
                detail: "Windows 路径字节数必须为偶数（UTF-16 code unit）",
            });
        }
        let wide: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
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
