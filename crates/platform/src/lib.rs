//! 平台适配：数据目录、身份私钥的安全存储。
//!
//! 规格：`doc/Design.md`「设备身份与配对」、`AGENTS.md` 第 3 节
//! （平台差异集中在本 crate，业务层不得出现 `cfg(target_os)`）。
//!
//! 私钥保护：
//! - Windows：DPAPI（当前用户范围），文件内容是 DPAPI 密文；
//! - Linux 桌面：Secret Service（登录钥匙环，静态加密）；没有可用的钥匙环时
//!   回退 `0700` 目录 + `0600` 文件，并由调用方告警（保护级别见
//!   [`KeyProtection`]）；
//! - Android：Android Keystore（不可导出 AES-GCM 密钥包裹私钥种子）；
//! - 其它平台：显式拒绝，不静默降级。
//!
//! Android 系统组件的胶水（全文件权限等）见 [`storage_access_granted`] 与
//! [`request_storage_access`]：非 Android 返回“不适用”，业务层不得把 `None` 当未授权；
//! 同步期前台服务与通知见 [`foreground`]，发现期的 Wi-Fi 绑定与多播锁见
//! [`network`]，同步后的媒体库刷新见 [`media`]，桌面均为空操作。
//!
//! 私钥明文只在内存中短暂存在，**不**写日志、不进数据库。

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod export;
pub mod foreground;
mod glue;
mod haptic;
#[cfg(target_os = "android")]
mod jni;
#[cfg(all(unix, not(target_os = "android")))]
mod keyring;
pub mod media;
pub mod network;
mod path;
mod roots;
mod secure;
mod storage;
mod transfer;
mod watch;
mod window;

pub use glue::{
    notification_access_granted, request_notification_access, request_storage_access,
    storage_access_granted,
};
pub use haptic::tap as haptic_tap;
pub use path::{decode_path, decode_relative_path, encode_path, encode_relative_path};
pub use roots::{
    DEFAULT_MTIME_TOLERANCE_NS, FAT_MTIME_TOLERANCE_NS, RootKey, mtime_tolerance_ns, path_style,
    root_bytes, root_from_bytes, root_key, roots_overlap,
};
pub use storage::{IdentityStore, KEY_FILE_NAME};
pub use transfer::{
    atomic_replace, available_space, requires_windows_compat, set_mtime, volume_id, volumes_differ,
};
pub use watch::{WATCH_FALLBACK_INTERVAL, Watcher, watch};
pub use window::set_dark_title_bar;

use std::path::PathBuf;

/// 当前实际使用的私钥保护方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyProtection {
    /// Windows DPAPI（绑定当前用户）。
    Dpapi,
    /// Linux Secret Service（登录钥匙环，静态加密）。
    SecretService,
    /// Android Keystore（不可导出 AES 密钥包裹私钥种子）。
    Keystore,
    /// 仅文件权限：`0700` 目录 + `0600` 文件。
    FilePermissions,
}

impl KeyProtection {
    /// 是否由操作系统的密钥存储保护（DPAPI / Secret Service）。
    #[must_use]
    pub const fn is_system_key_store(self) -> bool {
        matches!(self, Self::Dpapi | Self::SecretService | Self::Keystore)
    }
}

/// 平台层错误。
#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),

    #[error("身份错误：{0}")]
    Identity(#[from] localsync_identity::IdentityError),

    #[error("找不到数据目录：{reason}")]
    MissingDataDir { reason: &'static str },

    #[error("当前操作系统没有实现私钥保护")]
    UnsupportedOs,

    #[error("路径编码非法：{detail}")]
    InvalidPathEncoding { detail: &'static str },

    #[error("私钥保护失败：{detail}")]
    Protect { detail: String },

    #[error("私钥解保护失败：{detail}")]
    Unprotect { detail: String },

    #[error("私钥文件损坏，拒绝覆盖现有密钥：{detail}")]
    CorruptKeyFile { detail: String },

    #[error("系统钥匙环不可用：{detail}")]
    SecretService { detail: String },

    #[error("根路径非法：{detail}")]
    InvalidRootPath { detail: String },

    #[error("文件监听不可用：{detail}")]
    WatchUnavailable { detail: String },

    #[error("时间戳超出可表示范围：{value}")]
    InvalidTimestamp { value: i64 },

    #[error("系统胶水调用失败：{detail}")]
    Glue { detail: String },

    #[error("协议路径：{0}")]
    Proto(#[from] localsync_proto::ProtoError),
}

pub type Result<T, E = PlatformError> = std::result::Result<T, E>;

/// 数据目录：身份密钥、SQLite 数据库、日志都放在这里。
///
/// 覆盖顺序：`LOCALSYNC_DATA_DIR` → 平台默认目录。
pub fn default_data_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("LOCALSYNC_DATA_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }

    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA").ok_or(PlatformError::MissingDataDir {
            reason: "环境变量 LOCALAPPDATA 未设置",
        })?;
        Ok(PathBuf::from(base).join("LocalSync"))
    }

    #[cfg(unix)]
    {
        if let Some(base) = std::env::var_os("XDG_DATA_HOME")
            && !base.is_empty()
        {
            return Ok(PathBuf::from(base).join("localsync"));
        }
        let home = std::env::var_os("HOME").ok_or(PlatformError::MissingDataDir {
            reason: "环境变量 HOME 与 XDG_DATA_HOME 都未设置",
        })?;
        Ok(PathBuf::from(home).join(".local/share/localsync"))
    }

    #[cfg(not(any(windows, unix)))]
    {
        Err(PlatformError::UnsupportedOs)
    }
}

/// 当前系统首选语言标签（BCP 47，例如 `zh-CN`、`en-US`）。
///
/// 平台差异集中在这里：业务层只拿标签做语言协商，不直接调用系统 API。
#[must_use]
pub fn system_locale() -> Option<String> {
    sys_locale::get_locale()
}
