//! 私钥文件的封装与原子写入。

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use localsync_identity::Identity;

use crate::{PlatformError, Result, secure};

/// 私钥文件名（内容在 Windows 上是 DPAPI 密文）。
pub const KEY_FILE_NAME: &str = "identity.key";

/// 数据目录下的身份私钥存储。
#[derive(Debug)]
pub struct IdentityStore {
    dir: PathBuf,
}

impl IdentityStore {
    /// 绑定数据目录；目录在 [`Self::load_or_create`] 时才创建。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// 数据目录。
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 私钥文件路径。
    #[must_use]
    pub fn key_path(&self) -> PathBuf {
        self.dir.join(KEY_FILE_NAME)
    }

    /// 读取已有身份；文件不存在时生成新身份并原子写入。
    ///
    /// 已有文件无法解开时返回错误而 **不** 重新生成：静默换身份会让对端信任记录全部失效。
    pub fn load_or_create(&self) -> Result<Identity> {
        ensure_dir(&self.dir)?;
        let path = self.key_path();

        match fs::read(&path) {
            Ok(blob) => {
                let plaintext = secure::unprotect(&blob)?;
                Identity::from_key_der(&plaintext).map_err(|error| PlatformError::CorruptKeyFile {
                    detail: error.to_string(),
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let identity = Identity::generate()?;
                let blob = secure::protect(identity.key_der())?;
                write_atomic(&path, &blob)?;
                Ok(identity)
            }
            Err(error) => Err(PlatformError::Io(error)),
        }
    }
}

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // 目录权限不收紧会让同机其他用户读到密钥文件（即使文件是 0600）。
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }

    Ok(())
}

/// 同目录临时文件 → 写入 → 重命名，失败清理临时文件。
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_extension("tmp");
    let result = write_temp(&temp, bytes).and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(PlatformError::Io)
}

fn write_temp(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }

    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::{process, time::SystemTime};

    fn temp_dir(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "localsync-platform-{label}-{}-{unique}",
            process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_then_reloads_the_same_identity() {
        let dir = temp_dir("reload");
        let store = IdentityStore::new(&dir);

        let first = store.load_or_create().unwrap();
        assert!(store.key_path().exists());
        let on_disk = fs::read(store.key_path()).unwrap();
        assert_eq!(
            secure::unprotect(&on_disk).unwrap(),
            first.key_der(),
            "落盘的是保护后的密文，解保护后必须还原私钥"
        );
        #[cfg(windows)]
        assert_ne!(on_disk, first.key_der(), "Windows 上落盘必须是 DPAPI 密文");

        let second = store.load_or_create().unwrap();
        assert_eq!(first.device_id(), second.device_id());
        assert_eq!(first.spki(), second.spki());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(store.key_path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "私钥文件必须是 0600");
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700, "数据目录必须是 0700");
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_key_file_is_not_silently_replaced() {
        let dir = temp_dir("corrupt");
        let store = IdentityStore::new(&dir);
        fs::write(store.key_path(), b"not a key").unwrap();

        let error = store.load_or_create().unwrap_err();
        assert!(
            matches!(
                error,
                PlatformError::CorruptKeyFile { .. } | PlatformError::Unprotect { .. }
            ),
            "损坏的密钥文件必须报错，而不是静默重新生成：{error:?}"
        );
        assert_eq!(
            fs::read(store.key_path()).unwrap(),
            b"not a key",
            "损坏时必须保留原文件，便于人工恢复"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_stores_on_the_same_dir_agree() {
        let dir = temp_dir("shared");
        let first = IdentityStore::new(&dir).load_or_create().unwrap();
        let second = IdentityStore::new(&dir).load_or_create().unwrap();
        assert_eq!(first.device_id(), second.device_id());
        fs::remove_dir_all(&dir).unwrap();
    }
}
