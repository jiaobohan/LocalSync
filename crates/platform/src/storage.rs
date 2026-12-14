//! 私钥文件的封装与原子写入。

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use localsync_identity::Identity;

use crate::{KeyProtection, PlatformError, Result, secure};

/// 私钥文件名（内容在 Windows 上是 DPAPI 密文）。
pub const KEY_FILE_NAME: &str = "identity.key";

/// 数据目录下的身份私钥存储。
#[derive(Debug)]
pub struct IdentityStore {
    dir: PathBuf,
    protection: KeyProtection,
    file_only: bool,
}

/// 钥匙环读写抽象。
///
/// 生产实现是 Linux Secret Service（`keyring` 模块）；测试用内存假实现验证
/// 迁移与降级策略。外层用 `Option<&dyn KeyringAccess>` 表示"本机没有可用的
/// 钥匙环"。
#[cfg_attr(
    not(all(unix, not(target_os = "android"))),
    allow(
        dead_code,
        reason = "非 Linux 只走 DPAPI / 文件路径；测试仍覆盖迁移逻辑"
    )
)]
pub(crate) trait KeyringAccess {
    /// 读取私钥条目；`None` 表示还没有条目。
    fn read(&self) -> Result<Option<Vec<u8>>>;
    /// 写入（或替换）私钥条目。
    fn write(&self, secret: &[u8]) -> Result<()>;
}

impl IdentityStore {
    /// 绑定数据目录；Linux 桌面优先使用 Secret Service，其余平台用文件。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            protection: file_protection(),
            file_only: false,
        }
    }

    /// 只使用文件权限保护，不尝试 Secret Service。
    ///
    /// 供测试与显式降级使用：Windows 仍是 DPAPI 密文，Unix 是 `0700` 目录 +
    /// `0600` 文件。
    pub fn file_only(dir: impl Into<PathBuf>) -> Self {
        Self {
            file_only: true,
            ..Self::new(dir)
        }
    }

    /// 数据目录。
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 私钥文件路径（使用 Secret Service 时不产生该文件）。
    #[must_use]
    pub fn key_path(&self) -> PathBuf {
        self.dir.join(KEY_FILE_NAME)
    }

    /// 本次加载实际使用的保护方式。
    ///
    /// 加载前是保守默认值；[`Self::load_or_create`] 之后才是真实选择。
    #[must_use]
    pub fn protection(&self) -> KeyProtection {
        self.protection
    }

    /// 读取已有身份；不存在时生成新身份。
    ///
    /// Linux 桌面优先写入登录钥匙环；没有可用的钥匙环时回退到文件并保留
    /// [`KeyProtection::FilePermissions`]，由调用方告警。钥匙环存在但读取 /
    /// 解锁 / 写入失败时直接报错，**不**静默降级——否则会悄悄生成第二份身份
    /// 或把私钥落成明文文件。
    ///
    /// 已有条目 / 文件无法解开时返回错误而 **不** 重新生成：静默换身份会让
    /// 对端信任记录全部失效。
    pub fn load_or_create(&mut self) -> Result<Identity> {
        ensure_dir(&self.dir)?;

        if !self.file_only {
            #[cfg(all(unix, not(target_os = "android")))]
            {
                if let Some(keyring) = crate::keyring::open(&self.dir)? {
                    return self.load_with_keyring(Some(keyring.as_ref()));
                }
            }
        }

        self.load_from_file()
    }

    /// 钥匙环优先的加载 / 迁移。
    ///
    /// - 钥匙环已有条目：以它为准，删除遗留明文文件；
    /// - 没有条目但有旧文件：迁移到钥匙环后删除旧文件；
    /// - 都没有：生成新身份并写入钥匙环。
    ///
    /// `None` 表示没有可用的钥匙环，直接走文件路径（测试覆盖该分支）。
    #[cfg_attr(
        not(all(unix, not(target_os = "android"))),
        allow(
            dead_code,
            reason = "非 Linux 只走 DPAPI / 文件路径；测试仍覆盖迁移逻辑"
        )
    )]
    fn load_with_keyring(&mut self, keyring: Option<&dyn KeyringAccess>) -> Result<Identity> {
        let Some(keyring) = keyring else {
            return self.load_from_file();
        };

        let identity = if let Some(secret) = keyring.read()? {
            identity_from_der(&secret)?
        } else {
            let (identity, der) = match self.read_legacy_identity()? {
                Some(found) => found,
                None => {
                    let identity = Identity::generate()?;
                    let der = identity.key_der().to_vec();
                    (identity, der)
                }
            };
            keyring.write(&der)?;
            identity
        };

        // 迁移完成（或钥匙环已有条目）后删除旧文件；删不掉就报错，不留下
        // 第二份私钥。
        self.remove_legacy_file()?;
        self.protection = KeyProtection::SecretService;
        Ok(identity)
    }

    fn load_from_file(&mut self) -> Result<Identity> {
        let path = self.key_path();
        let identity = match fs::read(&path) {
            Ok(blob) => match secure::unprotect(&blob) {
                Ok(plaintext) => identity_from_der(&plaintext)?,
                Err(error) => {
                    #[cfg(target_os = "android")]
                    {
                        // M8 之前的 Android 版本写的是 0600 明文：能解析成身份就
                        // 就地升级为 Keystore 密文，不丢设备 ID、也不留下明文副本。
                        if let Ok(identity) = identity_from_der(&blob) {
                            let wrapped = secure::protect(identity.key_der())?;
                            write_atomic(&path, &wrapped)?;
                            self.protection = file_protection();
                            return Ok(identity);
                        }
                    }
                    return Err(error);
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let identity = Identity::generate()?;
                let blob = secure::protect(identity.key_der())?;
                write_atomic(&path, &blob)?;
                identity
            }
            Err(error) => return Err(PlatformError::Io(error)),
        };
        self.protection = file_protection();
        Ok(identity)
    }

    fn read_legacy_identity(&self) -> Result<Option<(Identity, Vec<u8>)>> {
        match fs::read(self.key_path()) {
            Ok(blob) => {
                let plaintext = secure::unprotect(&blob)?;
                let identity = identity_from_der(&plaintext)?;
                Ok(Some((identity, plaintext)))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(PlatformError::Io(error)),
        }
    }

    fn remove_legacy_file(&self) -> Result<()> {
        match fs::remove_file(self.key_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(PlatformError::Io(error)),
        }
    }
}

fn identity_from_der(der: &[u8]) -> Result<Identity> {
    Identity::from_key_der(der).map_err(|error| PlatformError::CorruptKeyFile {
        detail: error.to_string(),
    })
}

const fn file_protection() -> KeyProtection {
    #[cfg(windows)]
    {
        KeyProtection::Dpapi
    }
    #[cfg(target_os = "android")]
    {
        KeyProtection::Keystore
    }
    #[cfg(not(any(windows, target_os = "android")))]
    {
        KeyProtection::FilePermissions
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
        let mut store = IdentityStore::file_only(&dir);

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
        let mut store = IdentityStore::file_only(&dir);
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

    #[derive(Default)]
    struct FakeKeyring {
        secret: std::cell::RefCell<Option<Vec<u8>>>,
        fail_read: bool,
        fail_write: bool,
    }

    impl KeyringAccess for FakeKeyring {
        fn read(&self) -> Result<Option<Vec<u8>>> {
            if self.fail_read {
                return Err(PlatformError::SecretService {
                    detail: "read failed".to_owned(),
                });
            }
            Ok(self.secret.borrow().clone())
        }

        fn write(&self, secret: &[u8]) -> Result<()> {
            if self.fail_write {
                return Err(PlatformError::SecretService {
                    detail: "write failed".to_owned(),
                });
            }
            *self.secret.borrow_mut() = Some(secret.to_vec());
            Ok(())
        }
    }

    #[test]
    fn keyring_stores_new_identity_and_leaves_no_key_file() {
        let dir = temp_dir("keyring-new");
        let fake = FakeKeyring::default();
        let mut store = IdentityStore::new(&dir);
        let identity = store.load_with_keyring(Some(&fake)).unwrap();

        assert_eq!(fake.secret.borrow().as_deref(), Some(identity.key_der()));
        assert!(!store.key_path().exists(), "使用钥匙环时不得落盘私钥文件");
        assert_eq!(store.protection(), KeyProtection::SecretService);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_file_is_migrated_to_keyring_and_removed() {
        let dir = temp_dir("keyring-migrate");
        let mut legacy_store = IdentityStore::file_only(&dir);
        let legacy = legacy_store.load_or_create().unwrap();
        assert!(legacy_store.key_path().exists());

        let fake = FakeKeyring::default();
        let mut store = IdentityStore::new(&dir);
        let identity = store.load_with_keyring(Some(&fake)).unwrap();

        assert_eq!(identity.device_id(), legacy.device_id());
        assert_eq!(fake.secret.borrow().as_deref(), Some(identity.key_der()));
        assert!(!store.key_path().exists(), "迁移后必须删除旧私钥文件");
        assert_eq!(store.protection(), KeyProtection::SecretService);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keyring_secret_wins_over_stale_file() {
        let dir = temp_dir("keyring-wins");
        let mut legacy_store = IdentityStore::file_only(&dir);
        let _ = legacy_store.load_or_create().unwrap();

        let keyring_identity = Identity::generate().unwrap();
        let fake = FakeKeyring {
            secret: std::cell::RefCell::new(Some(keyring_identity.key_der().to_vec())),
            ..FakeKeyring::default()
        };
        let mut store = IdentityStore::new(&dir);
        let identity = store.load_with_keyring(Some(&fake)).unwrap();

        assert_eq!(identity.device_id(), keyring_identity.device_id());
        assert!(!store.key_path().exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unavailable_keyring_falls_back_to_file() {
        let dir = temp_dir("keyring-absent");
        let mut store = IdentityStore::new(&dir);
        let identity = store.load_with_keyring(None).unwrap();

        assert!(store.key_path().exists(), "没有钥匙环时必须回退到文件");
        assert_eq!(store.protection(), file_protection());
        assert_eq!(
            secure::unprotect(&fs::read(store.key_path()).unwrap()).unwrap(),
            identity.key_der(),
            "回退文件必须是可解保护的私钥密文"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keyring_read_failure_does_not_downgrade_to_file() {
        let dir = temp_dir("keyring-read-fail");
        let fake = FakeKeyring {
            fail_read: true,
            ..FakeKeyring::default()
        };
        let mut store = IdentityStore::new(&dir);
        let error = store.load_with_keyring(Some(&fake)).unwrap_err();

        assert!(matches!(error, PlatformError::SecretService { .. }));
        assert!(
            !store.key_path().exists(),
            "钥匙环失败时不得静默生成明文私钥文件"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keyring_write_failure_leaves_no_file() {
        let dir = temp_dir("keyring-write-fail");
        let fake = FakeKeyring {
            fail_write: true,
            ..FakeKeyring::default()
        };
        let mut store = IdentityStore::new(&dir);
        let error = store.load_with_keyring(Some(&fake)).unwrap_err();

        assert!(matches!(error, PlatformError::SecretService { .. }));
        assert!(!store.key_path().exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_keyring_secret_is_not_replaced() {
        let dir = temp_dir("keyring-corrupt");
        let fake = FakeKeyring {
            secret: std::cell::RefCell::new(Some(b"not a key".to_vec())),
            ..FakeKeyring::default()
        };
        let mut store = IdentityStore::new(&dir);
        let error = store.load_with_keyring(Some(&fake)).unwrap_err();

        assert!(matches!(error, PlatformError::CorruptKeyFile { .. }));
        assert_eq!(
            fake.secret.borrow().as_deref(),
            Some(b"not a key".as_slice())
        );
        assert!(!store.key_path().exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_stores_on_the_same_dir_agree() {
        let dir = temp_dir("shared");
        let mut first_store = IdentityStore::file_only(&dir);
        let first = first_store.load_or_create().unwrap();
        let mut second_store = IdentityStore::file_only(&dir);
        let second = second_store.load_or_create().unwrap();
        assert_eq!(first.device_id(), second.device_id());
        fs::remove_dir_all(&dir).unwrap();
    }
}
