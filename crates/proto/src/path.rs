//! 协议路径：字节串 + 编码标记，以及平台归一化键。
//!
//! 规格：`doc/Protocol.md` 第五节。要点：
//!
//! - 路径是**字节串**，不做 lossy 转换；`Raw` 编码不假设字符集；
//! - 结构约束在**解码阶段**校验，非法路径不进入引擎；
//! - 平台差异以 [`PathStyle`] 参数传入，本模块没有 `cfg(target_os)`；
//! - `PathBuf` / `OsStr` 的换算归 `platform` 层，不在这里。

use std::fmt;

use crate::error::{PathError, Result};

/// 单段字节上限。
pub const MAX_SEGMENT_BYTES: usize = 255;
/// 整路径字节上限。
pub const MAX_PATH_BYTES: usize = 4096;
/// 路径段数上限。
pub const MAX_PATH_SEGMENTS: usize = 128;

/// 路径字节的编码标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PathEncoding {
    /// 合法 UTF-8。
    Utf8 = 0,
    /// 原始字节，不假设字符集（Debian 非 UTF-8 文件名）。
    Raw = 1,
}

/// 归一化键的比较风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathStyle {
    /// Debian：大小写敏感，原始字节。
    Sensitive,
    /// Windows / Android：ASCII 大小写折叠 + 去段尾 `.` 与空格。
    Insensitive,
}

/// 平台归一化键。比较、去重、折叠碰撞检测只认这个，不认原始路径。
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PathKey(Vec<u8>);

impl PathKey {
    /// 从持久化字节恢复键。
    ///
    /// 只用于把 `store` 里存下的 `path_key` 还原成比较用的键；不校验内容
    /// （键本身是不透明的字节序列）。
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// 原始字节。
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// 字节长度。
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 是否为空键（只有非法路径才可能为空）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for PathKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PathKey({})", escape_bytes(&self.0))
    }
}

/// 协议路径：相对映射根，`/` 分隔，构造即校验。
#[derive(Clone, PartialEq, Eq)]
pub struct PathBytes {
    encoding: PathEncoding,
    bytes: Vec<u8>,
}

impl PathBytes {
    /// 从合法 UTF-8 构造。
    pub fn from_utf8(path: &str) -> Result<Self> {
        Self::new(PathEncoding::Utf8, path.as_bytes().to_vec())
    }

    /// 从原始字节构造（Debian 非 UTF-8 文件名）。
    pub fn from_raw(bytes: impl Into<Vec<u8>>) -> Result<Self> {
        Self::new(PathEncoding::Raw, bytes.into())
    }

    /// 从编码标记与字节构造，执行全部结构校验。
    pub fn new(encoding: PathEncoding, bytes: Vec<u8>) -> Result<Self> {
        validate(encoding, &bytes)?;
        Ok(Self { encoding, bytes })
    }

    /// 编码标记。
    #[must_use]
    pub fn encoding(&self) -> PathEncoding {
        self.encoding
    }

    /// 原始字节。
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// 字节长度。
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// 是否为空（构造后恒为 `false`，存在只为对称与安全调用）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// 段迭代器（不含空段）。
    pub fn segments(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.bytes.split(|byte| *byte == b'/')
    }

    /// 平台归一化键。
    ///
    /// `Insensitive` 是**保守**实现：只折叠 ASCII 大小写并去掉段尾 `.` / 空格，
    /// 非 ASCII 的等价对不会被折叠（宁可漏合并，也不把不同路径判成同一个）。
    #[must_use]
    pub fn key(&self, style: PathStyle) -> PathKey {
        match style {
            PathStyle::Sensitive => PathKey(self.bytes.clone()),
            PathStyle::Insensitive => {
                let mut key = Vec::with_capacity(self.bytes.len());
                for (index, segment) in self.segments().enumerate() {
                    if index > 0 {
                        key.push(b'/');
                    }
                    let mut end = segment.len();
                    while end > 0 && matches!(segment[end - 1], b'.' | b' ') {
                        end -= 1;
                    }
                    key.extend(segment[..end].iter().map(u8::to_ascii_lowercase));
                }
                PathKey(key)
            }
        }
    }

    /// Windows 兼容性检查（保留名、非法字符、段尾点 / 空格、ADS）。
    ///
    /// 由拉取侧在目标为 Windows 卷时调用；`proto` 不判断平台，只提供检查。
    pub fn check_windows_compat(&self) -> Result<()> {
        for segment in self.segments() {
            if let Some(name) = windows_reserved_name(segment) {
                return Err(PathError::WindowsReservedName {
                    name: name.to_owned(),
                }
                .into());
            }

            if let Some(byte) = segment
                .iter()
                .copied()
                .find(|byte| matches!(byte, b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*'))
            {
                return Err(PathError::WindowsIllegalCharacter { byte }.into());
            }

            if matches!(segment.last(), Some(b'.' | b' ')) {
                return Err(PathError::WindowsTrailingDotOrSpace.into());
            }
        }
        Ok(())
    }

    /// 展示用文本：UTF-8 路径原样，原始字节按转义显示。
    ///
    /// 只用于日志与错误信息，不得用于文件系统操作。
    #[must_use]
    pub fn display_lossy(&self) -> String {
        match self.encoding {
            PathEncoding::Utf8 => String::from_utf8_lossy(&self.bytes).into_owned(),
            PathEncoding::Raw => escape_bytes(&self.bytes),
        }
    }
}

impl fmt::Debug for PathBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PathBytes")
            .field("encoding", &self.encoding)
            .field("bytes", &format_args!("{}", escape_bytes(&self.bytes)))
            .finish()
    }
}

impl fmt::Display for PathBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_lossy())
    }
}

impl serde::Serialize for PathBytes {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        let mut state = serializer.serialize_struct("PathBytes", 2)?;
        state.serialize_field("encoding", &self.encoding)?;
        state.serialize_field("bytes", &self.bytes)?;
        state.end()
    }
}

impl<'de> serde::Deserialize<'de> for PathBytes {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        struct Raw {
            encoding: PathEncoding,
            bytes: Vec<u8>,
        }

        let raw = Raw::deserialize(deserializer)?;
        Self::new(raw.encoding, raw.bytes).map_err(serde::de::Error::custom)
    }
}

fn escape_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        for escaped in std::ascii::escape_default(byte) {
            out.push(char::from(escaped));
        }
    }
    out
}

fn validate(encoding: PathEncoding, bytes: &[u8]) -> Result<(), PathError> {
    if bytes.is_empty() {
        return Err(PathError::Empty);
    }
    if bytes.len() > MAX_PATH_BYTES {
        return Err(PathError::PathTooLong {
            len: bytes.len(),
            max: MAX_PATH_BYTES,
        });
    }
    if encoding == PathEncoding::Utf8 && std::str::from_utf8(bytes).is_err() {
        return Err(PathError::InvalidUtf8);
    }
    if bytes[0] == b'/' {
        return Err(PathError::Absolute);
    }
    if bytes.contains(&b'\\') {
        return Err(PathError::Backslash);
    }
    if bytes.last() == Some(&b'/') {
        return Err(PathError::TrailingSeparator);
    }

    let mut count = 0_usize;
    for segment in bytes.split(|byte| *byte == b'/') {
        count += 1;
        if segment.is_empty() {
            return Err(PathError::EmptySegment);
        }
        if segment.len() > MAX_SEGMENT_BYTES {
            return Err(PathError::SegmentTooLong {
                len: segment.len(),
                max: MAX_SEGMENT_BYTES,
            });
        }
        if segment == b"." {
            return Err(PathError::DotSegment);
        }
        if segment == b".." {
            return Err(PathError::ParentSegment);
        }
        for &byte in segment {
            if byte == 0 {
                return Err(PathError::Nul);
            }
            if byte < 0x20 || byte == 0x7f {
                return Err(PathError::ControlCharacter { byte });
            }
        }
    }
    if count > MAX_PATH_SEGMENTS {
        return Err(PathError::TooManySegments {
            count,
            max: MAX_PATH_SEGMENTS,
        });
    }
    Ok(())
}

/// Windows 保留名判定：取第一个 `.` 之前的主名，ASCII 大小写不敏感。
fn windows_reserved_name(segment: &[u8]) -> Option<&'static str> {
    const FIXED: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];

    let stem = match segment.iter().position(|byte| *byte == b'.') {
        Some(index) => &segment[..index],
        None => segment,
    };

    if stem.len() == 4 {
        let mut head = [0_u8; 3];
        for (index, byte) in stem[..3].iter().enumerate() {
            head[index] = byte.to_ascii_uppercase();
        }
        let is_port = matches!(&head, b"COM" | b"LPT");
        if is_port && stem[3].is_ascii_digit() {
            return Some(match &head {
                b"COM" => "COMx",
                _ => "LPTx",
            });
        }
    }

    if stem.len() == 3 {
        let mut upper = [0_u8; 3];
        for (index, byte) in stem.iter().enumerate() {
            upper[index] = byte.to_ascii_uppercase();
        }
        for name in FIXED {
            if upper == *name.as_bytes() {
                return Some(name);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ProtoError;

    fn err(path: &str) -> PathError {
        PathBytes::from_utf8(path)
            .err()
            .and_then(|error| match error {
                ProtoError::Path(path) => Some(path),
                _ => None,
            })
            .unwrap_or_else(|| panic!("期望路径错误：{path}"))
    }

    #[test]
    fn accepts_normal_paths() {
        for path in ["a", "a/b", "目录/文件.txt", "a/.hidden", "a/b c/d.tar.gz"] {
            assert!(PathBytes::from_utf8(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn rejects_structural_violations() {
        assert!(matches!(err(""), PathError::Empty));
        assert!(matches!(err("/a"), PathError::Absolute));
        assert!(matches!(err("a/"), PathError::TrailingSeparator));
        assert!(matches!(err("a//b"), PathError::EmptySegment));
        assert!(matches!(err("./a"), PathError::DotSegment));
        assert!(matches!(err("a/../b"), PathError::ParentSegment));
        assert!(matches!(err("a\\b"), PathError::Backslash));
        assert!(matches!(err("a\u{1}b"), PathError::ControlCharacter { .. }));
    }

    #[test]
    fn rejects_nul_and_long_segments() {
        assert!(matches!(
            PathBytes::from_raw(b"a\0b".to_vec()),
            Err(ProtoError::Path(PathError::Nul))
        ));

        let long = "x".repeat(MAX_SEGMENT_BYTES + 1);
        assert!(matches!(err(&long), PathError::SegmentTooLong { .. }));
    }

    #[test]
    fn rejects_too_many_segments() {
        let path = vec!["a"; MAX_PATH_SEGMENTS + 1].join("/");
        assert!(matches!(err(&path), PathError::TooManySegments { .. }));
    }

    #[test]
    fn raw_encoding_skips_utf8_check() {
        let bytes = vec![0xff, 0xfe, b'a'];
        let path = PathBytes::from_raw(bytes.clone()).unwrap();
        assert_eq!(path.encoding(), PathEncoding::Raw);
        assert_eq!(path.as_bytes(), bytes.as_slice());

        let invalid_utf8 = PathBytes::new(PathEncoding::Utf8, bytes);
        assert!(matches!(
            invalid_utf8,
            Err(ProtoError::Path(PathError::InvalidUtf8))
        ));
    }

    #[test]
    fn key_sensitive_is_raw_bytes() {
        let upper = PathBytes::from_utf8("A.txt").unwrap();
        let lower = PathBytes::from_utf8("a.txt").unwrap();
        assert_ne!(
            upper.key(PathStyle::Sensitive),
            lower.key(PathStyle::Sensitive)
        );
    }

    #[test]
    fn key_insensitive_folds_ascii_and_trims() {
        let a = PathBytes::from_utf8("Dir/File.TXT.").unwrap();
        let b = PathBytes::from_utf8("dir/file.txt").unwrap();
        assert_eq!(a.key(PathStyle::Insensitive), b.key(PathStyle::Insensitive));
        assert_ne!(a.key(PathStyle::Sensitive), b.key(PathStyle::Sensitive));
    }

    #[test]
    fn key_insensitive_keeps_non_ascii_case() {
        let upper = PathBytes::from_utf8("Файл.txt").unwrap();
        let lower = PathBytes::from_utf8("файл.txt").unwrap();
        // 保守实现：非 ASCII 大小写不折叠。
        assert_ne!(
            upper.key(PathStyle::Insensitive),
            lower.key(PathStyle::Insensitive)
        );
    }

    #[test]
    fn windows_compat_rejects_reserved_names() {
        for path in ["CON", "con.txt", "a/PRN.tar.gz", "COM1", "lpt9.log", "NUL"] {
            let path = PathBytes::from_utf8(path).unwrap();
            assert!(
                matches!(
                    path.check_windows_compat(),
                    Err(ProtoError::Path(PathError::WindowsReservedName { .. }))
                ),
                "{path}"
            );
        }
        assert!(
            PathBytes::from_utf8("console.txt")
                .unwrap()
                .check_windows_compat()
                .is_ok()
        );
        assert!(
            PathBytes::from_utf8("COM10")
                .unwrap()
                .check_windows_compat()
                .is_ok()
        );
    }

    #[test]
    fn windows_compat_rejects_illegal_chars_and_ads() {
        for path in ["a:b", "name:stream.txt", "a?b", "a*b", "a|b", "a<b", "a\"b"] {
            let path = PathBytes::from_utf8(path).unwrap();
            assert!(
                matches!(
                    path.check_windows_compat(),
                    Err(ProtoError::Path(PathError::WindowsIllegalCharacter { .. }))
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn windows_compat_rejects_trailing_dot_or_space() {
        for path in ["file.", "dir /a", "a/b."] {
            let path = PathBytes::from_utf8(path).unwrap();
            assert!(
                matches!(
                    path.check_windows_compat(),
                    Err(ProtoError::Path(PathError::WindowsTrailingDotOrSpace))
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn deserialize_rejects_illegal_path() {
        // 模拟对端发来的 `../escape`：bincode 解码阶段即失败。
        let payload = (PathEncoding::Utf8, b"../escape".to_vec());
        let bytes = bincode::serde::encode_to_vec(payload, bincode::config::standard()).unwrap();
        let decoded: std::result::Result<PathBytes, _> =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).map(|v| v.0);
        assert!(decoded.is_err());
    }

    #[test]
    fn serde_roundtrip_preserves_bytes() {
        let path = PathBytes::from_raw(vec![0xff, b'/', b'a']).unwrap();
        let bytes = bincode::serde::encode_to_vec(&path, bincode::config::standard()).unwrap();
        let (decoded, used): (PathBytes, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(decoded, path);
    }
}
