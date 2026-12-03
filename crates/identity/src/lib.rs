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

/// 身份层错误。
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("证书 DER 解析失败：{0}")]
    Der(#[from] der::DerError),

    #[error("证书结构不符合预期：{0}")]
    CertificateStructure(&'static str),

    #[error("生成密钥或证书失败：{0}")]
    Rcgen(#[from] rcgen::Error),

    #[error("公钥长度不符：期望 {expected} 字节，实际 {actual} 字节")]
    PublicKeyLength { expected: usize, actual: usize },
}

pub type Result<T, E = IdentityError> = std::result::Result<T, E>;

/// 本机身份：密钥对、自签证书、SPKI 与设备 ID。
#[derive(Debug)]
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
    /// M1 每次启动生成一个临时身份；M2 改为从系统安全存储读取持久私钥。
    pub fn generate() -> Result<Self> {
        let key_pair = KeyPair::generate_for(&PKCS_ED25519)?;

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
