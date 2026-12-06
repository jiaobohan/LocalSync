//! 临时目录。

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use localsync_platform as platform;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 唯一命名的临时目录。`Drop` 时尽力删除整棵树。
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// 在系统临时目录下创建 `<label>-<pid>-<序号>`。
    pub fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "localsync-t2-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        if let Err(error) = fs::create_dir_all(&path) {
            panic!("创建临时目录 {} 失败：{error}", path.display());
        }
        Self { path }
    }

    /// 根路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 平台编码后的绝对路径字节（协议 / 数据库用）。
    pub fn encoded(&self) -> Vec<u8> {
        platform::encode_path(&self.path).expect("临时目录路径必然可编码")
    }

    /// 写一个相对路径文件，自动创建父目录。
    pub fn write(&self, relative: &str, contents: &[u8]) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建父目录失败");
        }
        fs::write(path, contents).expect("写临时文件失败");
    }

    /// 读一个相对路径文件。
    #[must_use]
    pub fn read(&self, relative: &str) -> Vec<u8> {
        fs::read(self.path.join(relative)).expect("读临时文件失败")
    }

    /// 相对路径是否存在（含目录）。
    #[must_use]
    pub fn exists(&self, relative: &str) -> bool {
        self.path.join(relative).symlink_metadata().is_ok()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
