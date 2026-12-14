//! 诊断导出目录（会话日志导出）。
//!
//! Android 写到系统「下载」下的 `LocalSync`，用户不用连接电脑也能取走；
//! 其它平台写到数据目录。目录创建失败时回落到数据目录并记日志。

use std::path::{Path, PathBuf};

/// 导出文件的落地目录；调用方负责建文件。
pub fn export_dir(data_dir: &Path) -> PathBuf {
    #[cfg(target_os = "android")]
    {
        if let Some(downloads) = android::downloads_dir() {
            let target = downloads.join("LocalSync");
            match std::fs::create_dir_all(&target) {
                Ok(()) => return target,
                Err(error) => {
                    eprintln!("[localsync-platform] 创建导出目录失败：{error}");
                }
            }
        }
    }
    data_dir.to_path_buf()
}

#[cfg(target_os = "android")]
mod android {
    use crate::jni::{load_class, with_context};
    use jni::{jni_sig, jni_str};
    use std::path::PathBuf;

    /// 系统下载目录；系统没给出时返回 `None`（调用方回落到数据目录）。
    pub(super) fn downloads_dir() -> Option<PathBuf> {
        let result = with_context(|env, app| {
            let class = load_class(env, app, jni_str!("dev.localsync.Glue"))?;
            let output = env.call_static_method(
                &class,
                jni_str!("downloadsDirectory"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?;
            let output = output.l()?;
            if output.is_null() {
                return Ok(None);
            }
            let text = jni::objects::JString::cast_local(env, output)?;
            // 下载目录是系统路径：按 Modified UTF-8 视图取用，异常字节替换而不是
            // panic（只用于日志导出的落地位置）。
            let text = format!("{}", text.mutf8_chars(env)?);
            Ok(Some(PathBuf::from(text)))
        });
        match result {
            Ok(path) => path,
            Err(error) => {
                eprintln!("[localsync-platform] 查询下载目录失败：{error}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// 桌面 / 测试环境直接用数据目录，不依赖外部存储。
    #[test]
    fn export_dir_falls_back_to_data_dir_off_android() {
        let dir = std::path::PathBuf::from("/tmp/localsync-data");
        assert_eq!(super::export_dir(&dir), dir);
    }
}
