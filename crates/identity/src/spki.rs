//! SPKI 提取与设备 ID 派生。
//!
//! Ed25519 的 `SubjectPublicKeyInfo` 是固定 12 字节头部 + 32 字节公钥，
//! 所以本端可以零解析地构造；对端只能从证书里切出来（[`spki_from_certificate`]）。
//! 两侧都必须得到**逐字节相同**的 SPKI，否则设备 ID 对不上。

use localsync_proto::DeviceId;

use crate::der::DerReader;
use crate::{IdentityError, Result};

/// Ed25519 `SubjectPublicKeyInfo` 的固定 DER 头部。
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, // SEQUENCE, 42 字节
    0x30, 0x05, // AlgorithmIdentifier
    0x06, 0x03, 0x2b, 0x65, 0x70, // OID 1.3.101.112 (Ed25519)
    0x03, 0x21, 0x00, // BIT STRING, 33 字节, 0 个未用位
];

/// Ed25519 公钥字节数。
const ED25519_PUBLIC_KEY_LEN: usize = 32;

/// 由原始 Ed25519 公钥构造 SPKI DER。
pub fn ed25519_spki(public_key_raw: &[u8]) -> Result<Vec<u8>> {
    if public_key_raw.len() != ED25519_PUBLIC_KEY_LEN {
        return Err(IdentityError::PublicKeyLength {
            expected: ED25519_PUBLIC_KEY_LEN,
            actual: public_key_raw.len(),
        });
    }

    let mut spki = Vec::with_capacity(ED25519_SPKI_PREFIX.len() + ED25519_PUBLIC_KEY_LEN);
    spki.extend_from_slice(&ED25519_SPKI_PREFIX);
    spki.extend_from_slice(public_key_raw);
    Ok(spki)
}

/// 从证书 DER 中切出 `SubjectPublicKeyInfo`（完整 TLV，逐字节原样）。
///
/// 结构：`Certificate ::= SEQUENCE { tbsCertificate, sigAlg, sigValue }`，
/// `tbsCertificate ::= SEQUENCE { [0] version?, serial, sigAlg, issuer, validity, subject, spki, ... }`。
/// 只按顺序跳读，不做语义校验；对端证书不可信，越界即错。
pub fn spki_from_certificate(cert_der: &[u8]) -> Result<Vec<u8>> {
    let mut certificate = DerReader::new(cert_der);
    let certificate_body = certificate.take(0x30)?;
    certificate.finish()?;

    let mut tbs = DerReader::new(certificate_body);
    let tbs_body = tbs.take(0x30)?;

    let mut fields = DerReader::new(tbs_body);
    if fields.peek_tag() == Some(0xa0) {
        // [0] EXPLICIT version，可省略（v1 证书没有该字段）
        let _version = fields.take(0xa0)?;
    }
    let _serial_number = fields.take(0x02)?;
    let _signature_algorithm = fields.take(0x30)?;
    let _issuer = fields.take(0x30)?;
    let _validity = fields.take(0x30)?;
    let _subject = fields.take(0x30)?;
    let spki = fields.take_raw(0x30)?;

    Ok(spki.to_vec())
}

/// 设备 ID：SPKI 的 BLAKE3 摘要。
#[must_use]
pub fn device_id_from_spki(spki: &[u8]) -> DeviceId {
    DeviceId::from_bytes(*blake3::hash(spki).as_bytes())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn builds_ed25519_spki_layout() {
        let raw = [0x11_u8; 32];
        let spki = ed25519_spki(&raw).unwrap();
        assert_eq!(spki.len(), 44);
        assert_eq!(&spki[..12], &ED25519_SPKI_PREFIX);
        assert_eq!(&spki[12..], &raw);
    }

    #[test]
    fn rejects_wrong_public_key_length() {
        assert!(matches!(
            ed25519_spki(&[0_u8; 31]),
            Err(IdentityError::PublicKeyLength {
                expected: 32,
                actual: 31
            })
        ));
    }

    #[test]
    fn rejects_truncated_certificate() {
        // 只给一个 SEQUENCE 头，内部什么都没有。
        assert!(spki_from_certificate(&[0x30, 0x00]).is_err());
        assert!(spki_from_certificate(&[]).is_err());
        // 外层 SEQUENCE 声明了多余字节。
        assert!(spki_from_certificate(&[0x30, 0x02, 0x30, 0x00, 0x00]).is_err());
    }

    #[test]
    fn rejects_non_certificate_input() {
        // 合法 DER，但不是 Certificate（第一层是 SET 而不是 SEQUENCE）。
        assert!(spki_from_certificate(&[0x31, 0x00]).is_err());
    }

    #[test]
    fn device_id_is_deterministic() {
        let spki = ed25519_spki(&[0x22_u8; 32]).unwrap();
        let first = device_id_from_spki(&spki);
        let second = device_id_from_spki(&spki);
        assert_eq!(first, second);

        let other = device_id_from_spki(&ed25519_spki(&[0x23_u8; 32]).unwrap());
        assert_ne!(first, other);
    }
}
