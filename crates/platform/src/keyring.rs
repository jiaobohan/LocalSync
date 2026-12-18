//! Linux Secret Service 适配（`org.freedesktop.Secrets`）。
//!
//! 只在 Linux 桌面（unix 且非 Android）编译。使用阻塞 API：私钥读写发生在启动
//! 路径，钥匙环锁定时后端可能弹出解锁对话框；调用方不得在异步线程上调用。
//!
//! 条目按数据目录区分（属性 `dir` 是路径原始字节的十六进制），因此同一用户的
//! 两个 `--data-dir` 实例各自拥有身份，而不是共用一个密钥。

use std::{
    collections::HashMap,
    fmt::Write as _,
    path::{Path, PathBuf},
};

use secret_service::{
    EncryptionType, Error as SecretError,
    blocking::{Collection, Item, SecretService},
};

use crate::{PlatformError, Result};

use crate::storage::KeyringAccess;

/// 钥匙环条目展示名。
pub(crate) const ITEM_LABEL: &str = "LocalSync identity";
/// 条目内容类型。
const CONTENT_TYPE: &str = "application/octet-stream";

/// 固定属性：`service` / `type` 标识用途，`dir` 标识数据目录。
fn attributes(dir: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("service", "localsync".to_owned()),
        ("type", "identity".to_owned()),
        ("dir", dir_key(dir)),
    ]
}

fn attribute_map<'a>(owned: &'a [(&'static str, String)]) -> HashMap<&'static str, &'a str> {
    owned
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect()
}

/// 数据目录的稳定标识：路径平台字节的十六进制，避免 lossy 折叠。
///
/// `OsStr::as_encoded_bytes` 在同一平台上对同一路径稳定；键环只在本机使用，
/// 不需要跨平台一致。
fn dir_key(dir: &Path) -> String {
    let bytes = dir.as_os_str().as_encoded_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // `write!` 到 String 不会失败；忽略结果以满足 `unused_must_use`。
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Secret Service 钥匙环句柄。
///
/// 不保存 `SecretService` / `Collection`（它们有自引用生命周期），每次读写重新
/// 连接并协商会话。启动路径只有一次读、至多一次写，开销可以接受。
#[derive(Debug)]
pub(crate) struct SecretServiceKeyring {
    dir: PathBuf,
}

/// 探测 Secret Service。
///
/// 返回 `Ok(None)` 表示"本机没有可用的钥匙环"，调用方回退到 `0600` 文件；
/// 连接成功但条目读取 / 解锁失败会作为错误上抛，**不会**静默降级。
pub(crate) fn open(dir: &Path) -> Result<Option<Box<SecretServiceKeyring>>> {
    match SecretService::connect(EncryptionType::Dh) {
        Ok(service) => match service.get_any_collection() {
            Ok(_) => Ok(Some(Box::new(SecretServiceKeyring {
                dir: dir.to_path_buf(),
            }))),
            Err(error) if is_unavailable(&error) => Ok(None),
            Err(error) => Err(map(error)),
        },
        Err(error) if is_unavailable(&error) => Ok(None),
        Err(error) => Err(map(error)),
    }
}

impl KeyringAccess for SecretServiceKeyring {
    fn read(&self) -> Result<Option<Vec<u8>>> {
        let service = Service::connect()?;
        let collection = service.collection()?;
        ensure_collection_unlocked(&collection)?;
        let owned = attributes(&self.dir);
        let items = collection
            .search_items(attribute_map(&owned))
            .map_err(map)?;
        let Some(item) = items.into_iter().next() else {
            return Ok(None);
        };
        ensure_item_unlocked(&item)?;
        Ok(Some(item.get_secret().map_err(map)?))
    }

    fn write(&self, secret: &[u8]) -> Result<()> {
        let service = Service::connect()?;
        let collection = service.collection()?;
        ensure_collection_unlocked(&collection)?;
        let owned = attributes(&self.dir);
        collection
            .create_item(
                ITEM_LABEL,
                attribute_map(&owned),
                secret,
                true,
                CONTENT_TYPE,
            )
            .map_err(map)?;
        Ok(())
    }
}

struct Service {
    service: SecretService<'static>,
}

impl Service {
    fn connect() -> Result<Self> {
        let service: SecretService<'static> =
            SecretService::connect(EncryptionType::Dh).map_err(map)?;
        Ok(Self { service })
    }

    fn collection(&self) -> Result<Collection<'_>> {
        self.service.get_any_collection().map_err(map)
    }
}

fn ensure_collection_unlocked(collection: &Collection<'_>) -> Result<()> {
    if collection.is_locked().map_err(map)? {
        collection.unlock().map_err(map)?;
    }
    Ok(())
}

fn ensure_item_unlocked(item: &Item<'_>) -> Result<()> {
    if item.is_locked().map_err(map)? {
        item.unlock().map_err(map)?;
    }
    Ok(())
}

/// D-Bus 会话存在但没有钥匙环守护进程时，`connect` 会成功而后续方法返回
/// `ServiceUnknown` / `NameHasNoOwner`。这类错误等同于"钥匙环不可用"，
/// 应回退文件而不是让启动失败。
///
/// `zbus` 的错误类型没有在 `secret-service` 公开 API 中重新导出，这里用
/// Display + Debug 文本判定；只匹配 D-Bus 的标准错误名，不吞掉锁定 / 取消。
fn is_unavailable(error: &SecretError) -> bool {
    if matches!(error, SecretError::Unavailable | SecretError::NoResult) {
        return true;
    }
    let text = format!("{error} {error:?}");
    is_unavailable_text(&text)
}

fn is_unavailable_text(text: &str) -> bool {
    [
        "ServiceUnknown",
        "NameHasNoOwner",
        "org.freedesktop.secrets was not provided",
        // secret-service 5.1 只映射了 `Error::Address` / `InputOutput(NotFound)`，
        // 没有映射 zbus 的初始连接失败（`Error::Connection`）：无会话总线（SSH /
        // 无头环境）时会显示该文案。只有 `open` 用它探测钥匙环，因此仍按缺失回退。
        "Failed to connect to address",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn map(error: SecretError) -> PlatformError {
    PlatformError::SecretService {
        detail: error.to_string(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn initial_bus_connection_failure_is_unavailable() {
        assert!(is_unavailable_text(
            "zbus error: Failed to connect to address `unix:path=/run/user/1000/bus`: No such file or directory (os error 2)"
        ));
        assert!(is_unavailable_text(
            "MethodError: org.freedesktop.DBus.Error.ServiceUnknown: org.freedesktop.secrets was not provided"
        ));
        assert!(!is_unavailable_text(
            "SS Error: prompt dismissed or locked: org.freedesktop.Secret.Error.IsLocked"
        ));
    }
}
