//! 固定长度标识：设备、映射、会话、摘要。
//!
//! 全部是 32 / 16 字节的不透明值，只提供十六进制展示与字节访问；
//! 生成规则见 `doc/Protocol.md`（设备 ID）与 `doc/Database.md`（映射 / 会话 ID）。

use std::fmt;

use crate::error::{ProtoError, Result};

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

macro_rules! fixed_id {
    ($(#[$meta:meta])* $name:ident, $len:literal, $label:literal) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
        pub struct $name([u8; $len]);

        impl $name {
            /// 字节长度。
            pub const LEN: usize = $len;

            /// 从固定长度字节构造。
            #[must_use]
            pub const fn from_bytes(bytes: [u8; $len]) -> Self {
                Self(bytes)
            }

            /// 借用底层字节。
            #[must_use]
            pub const fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }

            /// 完整十六进制表示。
            #[must_use]
            pub fn to_hex(&self) -> String {
                to_hex(&self.0)
            }

            /// 展示用短名：前 4 字节的十六进制。
            #[must_use]
            pub fn short(&self) -> String {
                to_hex(&self.0[..4])
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple($label).field(&self.to_hex()).finish()
            }
        }

        impl From<[u8; $len]> for $name {
            fn from(bytes: [u8; $len]) -> Self {
                Self(bytes)
            }
        }

        impl TryFrom<&[u8]> for $name {
            type Error = ProtoError;

            fn try_from(bytes: &[u8]) -> Result<Self> {
                let arr: [u8; $len] = bytes.try_into().map_err(|_| ProtoError::InvalidIdLength {
                    expected: $len,
                    actual: bytes.len(),
                })?;
                Ok(Self(arr))
            }
        }
    };
}

fixed_id!(
    /// 设备 ID：Ed25519 公钥指纹（BLAKE3 前 32 字节）。
    DeviceId,
    32,
    "DeviceId"
);

fixed_id!(
    /// 映射 ID：创建端随机生成的 16 字节值，双端镜像。
    MappingId,
    16,
    "MappingId"
);

fixed_id!(
    /// 会话 ID：每次同步会话随机生成的 16 字节值。
    SessionId,
    16,
    "SessionId"
);

fixed_id!(
    /// 直传 ID：每次临时直传随机生成的 16 字节值，仅在当前会话内有效。
    TransferId,
    16,
    "TransferId"
);

fixed_id!(
    /// 内容摘要：BLAKE3 结果，本 crate 只承载不计算。
    Digest,
    32,
    "Digest"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let id = DeviceId::from_bytes([0xab; 32]);
        assert_eq!(id.to_hex(), "ab".repeat(32));
        assert_eq!(id.short(), "abababab");
        assert_eq!(id.as_bytes()[0], 0xab);
    }

    #[test]
    fn try_from_checks_length() {
        let ok = MappingId::try_from([1_u8; 16].as_slice());
        assert!(ok.is_ok());

        let err = MappingId::try_from([1_u8; 15].as_slice());
        assert!(matches!(
            err,
            Err(ProtoError::InvalidIdLength {
                expected: 16,
                actual: 15
            })
        ));
    }

    #[test]
    fn debug_and_display_are_hex() {
        let digest = Digest::from_bytes([0x0f; 32]);
        assert!(format!("{digest}").starts_with("0f0f"));
        assert!(format!("{digest:?}").starts_with("Digest("));
    }
}
