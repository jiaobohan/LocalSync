//! 短码派生：`HKDF-SHA256(TLS exporter ‖ 双方公钥)`。
//!
//! 输入顺序无关：两端各自把 SPKI 排序后拼接，因此得到的短码相同。
//! 中间人无法让两条独立 TLS 连接的 exporter 相同，短码必然不一致。

use std::fmt;

use localsync_proto::Digest;
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};

/// TLS exporter 的 label。两端必须一致。
pub const EXPORTER_LABEL: &[u8] = b"localsync pairing v1";

/// TLS exporter 的 context。两端必须一致。
pub const EXPORTER_CONTEXT: &[u8] = b"";

/// exporter 输出长度（字节）。
pub const EXPORTER_BYTES: usize = 32;

/// HKDF salt：把配对派生与其它用途隔开。
const HKDF_SALT: &[u8] = b"localsync pairing hkdf v1";
/// HKDF info 前缀：域分隔 + 版本。
const HKDF_INFO_PREFIX: &[u8] = b"localsync short-code v1";
/// 短码值域：6 位十进制（`0..=999_999`）。
const CODE_MODULUS: u64 = 1_000_000;
/// 取 8 字节作为均匀随机源，`2^64 mod 10^6` 的偏差可以忽略。
const CODE_BYTES: usize = 8;
/// 公钥（SPKI）长度上限，与 `store` 的 `devices.public_key` 约束一致。
const MAX_PUBLIC_KEY_BYTES: usize = 128;

/// 配对层错误。
#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    #[error("TLS exporter 长度不符：期望 {EXPORTER_BYTES} 字节，实际 {actual} 字节")]
    ExporterLength { actual: usize },

    #[error("公钥长度非法：{length} 字节不在 1..={MAX_PUBLIC_KEY_BYTES}")]
    PublicKeyLength { length: usize },

    #[error("HKDF 派生失败")]
    Derive,

    #[error("限速参数非法：{detail}")]
    GateConfig { detail: &'static str },
}

pub type Result<T, E = PairingError> = std::result::Result<T, E>;

/// 6 位配对短码。
///
/// 只用于人眼核对：`Display` 固定输出 6 位十进制，短码本身不落库、不上线。
/// 上线的是 [`ShortCode::to_digest`]（BLAKE3），两端比对派生值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ShortCode(u32);

impl ShortCode {
    /// 短码最大值。
    pub const MAX: u32 = (CODE_MODULUS - 1) as u32;

    /// 数值形式（`0..=999_999`）。
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// 固定 6 位十进制文本。
    #[must_use]
    pub fn as_text(self) -> String {
        format!("{:06}", self.0)
    }

    /// 上线用的派生值：`BLAKE3(域分隔 ‖ 6 位文本)`。
    #[must_use]
    pub fn to_digest(self) -> Digest {
        let text = self.as_text();
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"localsync/short-code/v1");
        hasher.update(text.as_bytes());
        Digest::from_bytes(*hasher.finalize().as_bytes())
    }

    fn from_bytes(bytes: [u8; CODE_BYTES]) -> Self {
        Self((u64::from_be_bytes(bytes) % CODE_MODULUS) as u32)
    }
}

impl fmt::Display for ShortCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_text())
    }
}

/// 派生出本次连接的短码。
///
/// `exporter` 必须来自双方在同一条连接上以同一 label / context 导出的密钥材料；
/// `local_spki` / `peer_spki` 是双方 Ed25519 公钥的 SubjectPublicKeyInfo 字节。
pub fn derive_short_code(
    exporter: &[u8],
    local_spki: &[u8],
    peer_spki: &[u8],
) -> Result<ShortCode> {
    if exporter.len() != EXPORTER_BYTES {
        return Err(PairingError::ExporterLength {
            actual: exporter.len(),
        });
    }
    check_public_key(local_spki)?;
    check_public_key(peer_spki)?;

    // 排序保证两端拼接顺序一致，与谁是发起方无关。
    let (first, second) = if local_spki <= peer_spki {
        (local_spki, peer_spki)
    } else {
        (peer_spki, local_spki)
    };

    let mut info = Vec::with_capacity(HKDF_INFO_PREFIX.len() + 4 + first.len() + second.len());
    info.extend_from_slice(HKDF_INFO_PREFIX);
    info.extend_from_slice(&(first.len() as u16).to_be_bytes());
    info.extend_from_slice(first);
    info.extend_from_slice(&(second.len() as u16).to_be_bytes());
    info.extend_from_slice(second);

    let salt = Salt::new(HKDF_SHA256, HKDF_SALT);
    let prk = salt.extract(exporter);
    let info_slices: [&[u8]; 1] = [&info];
    let okm = prk
        .expand(&info_slices, OkmLength(CODE_BYTES))
        .map_err(|_| PairingError::Derive)?;

    let mut bytes = [0_u8; CODE_BYTES];
    okm.fill(&mut bytes).map_err(|_| PairingError::Derive)?;
    Ok(ShortCode::from_bytes(bytes))
}

fn check_public_key(spki: &[u8]) -> Result<()> {
    if spki.is_empty() || spki.len() > MAX_PUBLIC_KEY_BYTES {
        return Err(PairingError::PublicKeyLength { length: spki.len() });
    }
    Ok(())
}

/// `ring` 的 `Prk::expand` 需要显式长度类型。
#[derive(Debug)]
struct OkmLength(usize);

impl KeyType for OkmLength {
    fn len(&self) -> usize {
        self.0
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const KEY_A: [u8; 44] = [0x11; 44];
    const KEY_B: [u8; 44] = [0x22; 44];

    #[test]
    fn derivation_is_symmetric_and_deterministic() {
        let exporter = [7_u8; EXPORTER_BYTES];
        let left = derive_short_code(&exporter, &KEY_A, &KEY_B).unwrap();
        let right = derive_short_code(&exporter, &KEY_B, &KEY_A).unwrap();

        assert_eq!(left, right, "短码不得依赖谁是发起方");
        assert_eq!(left, derive_short_code(&exporter, &KEY_A, &KEY_B).unwrap());
    }

    #[test]
    fn different_exporter_yields_different_code() {
        // 中间人场景：两条独立 TLS 连接的 exporter 不同。
        let code_a = derive_short_code(&[1_u8; EXPORTER_BYTES], &KEY_A, &KEY_B).unwrap();
        let code_b = derive_short_code(&[2_u8; EXPORTER_BYTES], &KEY_A, &KEY_B).unwrap();
        assert_ne!(code_a, code_b);
    }

    #[test]
    fn different_keys_yield_different_code() {
        let exporter = [3_u8; EXPORTER_BYTES];
        let code_a = derive_short_code(&exporter, &KEY_A, &KEY_B).unwrap();
        let code_b = derive_short_code(&exporter, &KEY_A, &[0x33; 44]).unwrap();
        assert_ne!(code_a, code_b);
    }

    #[test]
    fn code_is_six_digits_and_bounded() {
        for seed in 0_u8..32 {
            let exporter = [seed; EXPORTER_BYTES];
            let code = derive_short_code(&exporter, &KEY_A, &KEY_B).unwrap();
            let text = code.as_text();
            assert_eq!(text.len(), 6, "短码固定 6 位：{text}");
            assert!(text.bytes().all(|byte| byte.is_ascii_digit()));
            assert!(text.parse::<u32>().unwrap() <= ShortCode::MAX);
        }
    }

    #[test]
    fn code_hash_is_domain_separated() {
        let code = derive_short_code(&[4_u8; EXPORTER_BYTES], &KEY_A, &KEY_B).unwrap();
        assert_eq!(code.to_digest(), code.to_digest());
        assert_ne!(
            *code.to_digest().as_bytes(),
            *blake3::hash(b"000000").as_bytes()
        );

        let other = derive_short_code(&[5_u8; EXPORTER_BYTES], &KEY_A, &KEY_B).unwrap();
        assert_ne!(code.to_digest(), other.to_digest());
    }

    #[test]
    fn rejects_bad_inputs() {
        assert!(matches!(
            derive_short_code(&[0_u8; EXPORTER_BYTES - 1], &KEY_A, &KEY_B),
            Err(PairingError::ExporterLength { actual: 31 })
        ));
        assert!(matches!(
            derive_short_code(&[0_u8; EXPORTER_BYTES], &[], &KEY_B),
            Err(PairingError::PublicKeyLength { length: 0 })
        ));
        assert!(matches!(
            derive_short_code(&[0_u8; EXPORTER_BYTES], &KEY_A, &[0_u8; 129]),
            Err(PairingError::PublicKeyLength { length: 129 })
        ));
    }
}
