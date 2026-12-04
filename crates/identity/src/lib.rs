//! 设备身份：Ed25519 密钥对 + 自签证书 + SPKI 指纹。
//!
//! 规格：`doc/Design.md`「设备身份与配对」、`doc/Protocol.md` 第二节。
//!
//! - 设备 ID = `BLAKE3(SubjectPublicKeyInfo)`，32 字节。这是**身份指纹**，
//!   不是文件内容哈希；文件哈希的唯一生产实现仍属 `fs`（M4）。
//! - 证书自签，传输层只比对 SPKI，不走 CA 链（`rustls` 自定义校验器，见 `transport`）。
//! - 私钥持久化属于 M2（系统安全存储）：本 crate 只提供"拿到密钥就能构造身份"的能力，
//!   不实现平台存储，也不落盘。

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod der;
mod spki;

pub use spki::{device_id_from_spki, ed25519_spki, spki_from_certificate};

use localsync_proto::DeviceId;
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use std::fmt;

/// 身份层错误。
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("证书 DER 解析失败：{0}")]
    Der(#[from] der::DerError),

    #[error("证书结构不符合预期：{0}")]
    CertificateStructure(&'static str),

    #[error("生成密钥或证书失败：{0}")]
    Rcgen(#[from] rcgen::Error),

    #[error("私钥不是 Ed25519（PKCS#8），拒绝使用")]
    UnsupportedKeyAlgorithm,

    #[error("公钥长度不符：期望 {expected} 字节，实际 {actual} 字节")]
    PublicKeyLength { expected: usize, actual: usize },
}

pub type Result<T, E = IdentityError> = std::result::Result<T, E>;

/// 本机身份：密钥对、自签证书、SPKI 与设备 ID。
///
/// `Debug` 刻意隐藏私钥：本类型会随 `PeerEndpoint` 一起出现在日志 / 错误信息里，
/// 私钥不得进入日志（`AGENTS.md` 第 6 节）。
pub struct Identity {
    key_pair: KeyPair,
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    spki: Vec<u8>,
    device_id: DeviceId,
}

impl Identity {
    /// 生成全新的 Ed25519 身份（自签证书，CN = `localsync`）。
    ///
    /// CLI 不再直接调用：持久身份的创建与加载归 `platform` 的 `IdentityStore`。
    pub fn generate() -> Result<Self> {
        Self::from_key_pair(KeyPair::generate_for(&PKCS_ED25519)?)
    }

    /// 从 PKCS#8 私钥 DER 重建身份（`platform` 从安全存储取出密钥后调用）。
    ///
    /// 同一私钥必须得到同一设备 ID；证书每次重新自签，SPKI 不变。
    pub fn from_key_der(key_der: &[u8]) -> Result<Self> {
        let key_pair = KeyPair::try_from(key_der)?;
        if key_pair.algorithm() != &PKCS_ED25519 {
            return Err(IdentityError::UnsupportedKeyAlgorithm);
        }
        Self::from_key_pair(key_pair)
    }

    fn from_key_pair(key_pair: KeyPair) -> Result<Self> {
        let mut params = CertificateParams::new(Vec::new())?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "localsync");
        let cert = params.self_signed(&key_pair)?;

        let public_key = key_pair.public_key_raw();
        let spki = ed25519_spki(public_key)?;
        let device_id = device_id_from_spki(&spki);

        Ok(Self {
            cert_der: cert.der().to_vec(),
            key_der: key_pair.serialize_der(),
            spki,
            device_id,
            key_pair,
        })
    }

    /// 设备 ID（对端用来标识与配对）。
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    /// SPKI DER，即设备 ID 的原像。
    #[must_use]
    pub fn spki(&self) -> &[u8] {
        &self.spki
    }

    /// 自签证书 DER。
    #[must_use]
    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    /// PKCS#8 私钥 DER。调用方负责安全存储，禁止写日志。
    #[must_use]
    pub fn key_der(&self) -> &[u8] {
        &self.key_der
    }

    /// 底层密钥对（`transport` 构造 rustls 服务端 / 客户端配置时使用）。
    #[must_use]
    pub fn key_pair(&self) -> &KeyPair {
        &self.key_pair
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("device_id", &self.device_id)
            .field("spki_len", &self.spki.len())
            .field("private_key", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_is_spki_fingerprint() {
        let identity = Identity::generate().unwrap();
        assert_eq!(identity.spki().len(), 44, "Ed25519 SPKI 固定 44 字节");
        assert_eq!(
            identity.device_id().as_bytes(),
            blake3::hash(identity.spki()).as_bytes(),
            "设备 ID 必须等于 SPKI 的 BLAKE3"
        );
    }

    #[test]
    fn device_id_is_stable_per_key_and_distinct_across_keys() {
        let first = Identity::generate().unwrap();
        let second = Identity::generate().unwrap();
        assert_ne!(first.device_id(), second.device_id());
        assert_ne!(first.cert_der(), second.cert_der());
    }

    #[test]
    fn private_key_der_rebuilds_the_same_identity() {
        let original = Identity::generate().unwrap();
        let restored = Identity::from_key_der(original.key_der()).unwrap();

        assert_eq!(restored.device_id(), original.device_id());
        assert_eq!(restored.spki(), original.spki());
        assert_eq!(restored.key_der(), original.key_der());
        assert_eq!(
            spki_from_certificate(restored.cert_der()).unwrap(),
            restored.spki()
        );
    }

    #[test]
    fn rejects_malformed_private_key() {
        assert!(Identity::from_key_der(&[0_u8; 8]).is_err());
        // 合法的 Ed25519 公钥 SPKI 不是私钥。
        let identity = Identity::generate().unwrap();
        assert!(Identity::from_key_der(identity.spki()).is_err());
    }

    #[test]
    fn debug_output_never_contains_private_key() {
        let identity = Identity::generate().unwrap();
        let debug = format!("{identity:?}");
        let key_debug = format!("{:?}", identity.key_der());

        assert!(debug.contains("redacted"));
        assert!(!debug.contains(&key_debug), "Debug 不得输出私钥字节");
        assert!(debug.len() < 200, "Debug 应当只包含元信息");
    }

    #[test]
    fn own_spki_matches_certificate() {
        for _ in 0..5 {
            let identity = Identity::generate().unwrap();
            let extracted = spki_from_certificate(identity.cert_der()).unwrap();
            assert_eq!(extracted, identity.spki());
            assert_eq!(
                device_id_from_spki(&extracted),
                identity.device_id(),
                "从证书提取的 SPKI 必须得到同一设备 ID"
            );
        }
    }
}
