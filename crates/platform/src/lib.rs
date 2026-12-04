//! 平台适配：数据目录、身份私钥的安全存储。
//!
//! 规格：`doc/Design.md`「设备身份与配对」、`AGENTS.md` 第 3 节
//! （平台差异集中在本 crate，业务层不得出现 `cfg(target_os)`）。
//!
//! 私钥保护：
//! - Windows：DPAPI（当前用户范围），文件内容是 DPAPI 密文；
//! - Debian：`0700` 目录 + `0600` 文件，属于已知的 **临时** 方案，
//!   Secret Service 接入在 `doc/Roadmap.md` 记录为待完成项；
//! - 其它平台：显式拒绝，不静默降级。
//!
//! 私钥明文只在内存中短暂存在，**不**写日志、不进数据库。

#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod path;
mod roots;
mod secure;
mod storage;
mod transfer;
mod watch;

pub use path::{decode_path, decode_relative_path, encode_path, encode_relative_path};
pub use roots::{
    DEFAULT_MTIME_TOLERANCE_NS, FAT_MTIME_TOLERANCE_NS, RootKey, mtime_tolerance_ns, path_style,
    root_bytes, root_from_bytes, root_key, roots_overlap,
};
pub use storage::{IdentityStore, KEY_FILE_NAME};
pub use transfer::{atomic_replace, available_space, requires_windows_compat, set_mtime};
pub use watch::{WATCH_FALLBACK_INTERVAL, Watcher, watch};

use std::path::PathBuf;

/// 当前平台实际使用的私钥保护方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyProtection {
    /// Windows DPAPI（绑定当前用户）。
    Dpapi,
    /// 仅文件权限：`0700` 目录 + `0600` 文件。
    FilePermissions,
}

/// 私钥保护方式（用于启动时告警，不暴露平台细节）。
#[must_use]
pub const fn key_protection() -> KeyProtection {
    #[cfg(windows)]
    {
        KeyProtection::Dpapi
    }
    #[cfg(not(windows))]
    {
        KeyProtection::FilePermissions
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

    #[error("根路径非法：{detail}")]
    InvalidRootPath { detail: String },

    #[error("文件监听不可用：{detail}")]
    WatchUnavailable { detail: String },

    #[error("时间戳超出可表示范围：{value}")]
    InvalidTimestamp { value: i64 },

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
