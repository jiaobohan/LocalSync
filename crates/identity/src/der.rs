//! 极简 DER 读取器：只覆盖提取证书 `SubjectPublicKeyInfo` 所需的 TLV 子集。
//!
//! 不校验签名、不校验 ASN.1 语义，只做"标签 + 长度 + 边界"的确定性切片。
//! 对端证书是不可信输入，所有越界、长度编码异常一律返回错误，不做补全。

use std::fmt;

/// DER 读取错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DerError {
    #[error("DER 数据意外结束")]
    UnexpectedEnd,

    #[error("不支持的 DER 长度编码（不定长或超过 4 字节）")]
    UnsupportedLength,

    #[error("DER 长度超出剩余字节：声明 {declared}，剩余 {remaining}")]
    LengthOverflow { declared: usize, remaining: usize },

    #[error("DER 标签不符：期望 0x{expected:02x}，实际 0x{actual:02x}")]
    UnexpectedTag { expected: u8, actual: u8 },

    #[error("DER 数据尾部有多余字节")]
    TrailingData,
}

/// 单遍、不可回退的 TLV 读取器。
#[derive(Clone)]
pub struct DerReader<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl fmt::Debug for DerReader<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DerReader")
            .field("cursor", &self.cursor)
            .field("len", &self.bytes.len())
            .finish()
    }
}

impl<'a> DerReader<'a> {
    /// 在给定字节上建立读取器。
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    /// 剩余未读字节数。
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.cursor)
    }

    /// 下一个元素的标签，不移动游标。
    #[must_use]
    pub fn peek_tag(&self) -> Option<u8> {
        self.bytes.get(self.cursor).copied()
    }

    /// 读取指定标签的元素，返回其**内容**字节。
    pub fn take(&mut self, expected_tag: u8) -> Result<&'a [u8], DerError> {
        let (tag, content_len, header_len) = self.read_header()?;
        if tag != expected_tag {
            return Err(DerError::UnexpectedTag {
                expected: expected_tag,
                actual: tag,
            });
        }
        let start = self.cursor + header_len;
        let end = start + content_len;
        self.cursor = end;
        Ok(&self.bytes[start..end])
    }

    /// 读取指定标签的元素，返回**完整 TLV**（含标签与长度）。
    pub fn take_raw(&mut self, expected_tag: u8) -> Result<&'a [u8], DerError> {
        let start = self.cursor;
        let _ = self.take(expected_tag)?;
        Ok(&self.bytes[start..self.cursor])
    }

    /// 断言已无剩余字节。
    pub fn finish(&self) -> Result<(), DerError> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(DerError::TrailingData)
        }
    }

    fn read_header(&mut self) -> Result<(u8, usize, usize), DerError> {
        let tag = *self.bytes.get(self.cursor).ok_or(DerError::UnexpectedEnd)?;
        let first_len = *self
            .bytes
            .get(self.cursor + 1)
            .ok_or(DerError::UnexpectedEnd)?;

        let (content_len, len_bytes) = if first_len < 0x80 {
            (usize::from(first_len), 1)
        } else {
            let count = usize::from(first_len & 0x7f);
            if count == 0 || count > 4 {
                return Err(DerError::UnsupportedLength);
            }
            let start = self.cursor + 2;
            let end = start + count;
            let slice = self.bytes.get(start..end).ok_or(DerError::UnexpectedEnd)?;
            let mut value = 0_usize;
            for byte in slice {
                value = (value << 8) | usize::from(*byte);
            }
            (value, 1 + count)
        };

        let header_len = 1 + len_bytes;
        let available = self.remaining() - header_len;
        if content_len > available {
            return Err(DerError::LengthOverflow {
                declared: content_len,
                remaining: available,
            });
        }

        Ok((tag, content_len, header_len))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn reads_single_element() {
        let mut reader = DerReader::new(&[0x30, 0x03, 0x02, 0x01, 0x05]);
        assert_eq!(reader.take(0x30).unwrap(), &[0x02, 0x01, 0x05]);
        reader.finish().unwrap();
    }

    #[test]
    fn take_raw_includes_header() {
        let mut reader = DerReader::new(&[0x30, 0x03, 0x02, 0x01, 0x05]);
        assert_eq!(
            reader.take_raw(0x30).unwrap(),
            &[0x30, 0x03, 0x02, 0x01, 0x05]
        );
        reader.finish().unwrap();
    }

    #[test]
    fn reads_long_form_length() {
        let mut bytes = vec![0x04, 0x81, 0x85];
        bytes.extend(std::iter::repeat_n(0xaa, 133));
        let mut reader = DerReader::new(&bytes);
        assert_eq!(reader.take(0x04).unwrap().len(), 133);
        reader.finish().unwrap();
    }

    #[test]
    fn rejects_indefinite_length() {
        let mut reader = DerReader::new(&[0x30, 0x80, 0x00, 0x00]);
        assert_eq!(reader.take(0x30), Err(DerError::UnsupportedLength));
    }

    #[test]
    fn rejects_length_overflow() {
        let mut reader = DerReader::new(&[0x30, 0x05, 0x00]);
        assert_eq!(
            reader.take(0x30),
            Err(DerError::LengthOverflow {
                declared: 5,
                remaining: 1
            })
        );
    }

    #[test]
    fn rejects_wrong_tag_and_truncation() {
        let mut reader = DerReader::new(&[0x31, 0x01, 0x00]);
        assert_eq!(
            reader.take(0x30),
            Err(DerError::UnexpectedTag {
                expected: 0x30,
                actual: 0x31
            })
        );

        let mut reader = DerReader::new(&[0x30]);
        assert_eq!(reader.take(0x30), Err(DerError::UnexpectedEnd));
    }

    #[test]
    fn detects_trailing_data() {
        let mut reader = DerReader::new(&[0x30, 0x00, 0xff]);
        let _ = reader.take(0x30).unwrap();
        assert_eq!(reader.finish(), Err(DerError::TrailingData));
    }
}
