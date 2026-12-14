//! 媒体库刷新（Android）：让相册 / 文件管理器看到新写入或已删除的文件。
//!
//! 只把路径交给 `MediaScannerConnection`，不读文件内容、不改系统设置。
//! 非 UTF-8 路径会被跳过（MediaScanner 只接受 `String`），属已知边界。
//! 桌面没有对应概念，函数是空操作。

use std::path::PathBuf;

/// 单次刷新最多提交的路径数：超过后本轮不再追加。
///
/// 扫描只是让 MediaStore 尽快看到变化，目录里剩下的文件由系统扫描兜底；
/// 无上限会让十万条级的同步在收尾时堆一大坨 JNI 字符串。
pub const MAX_SCAN_PATHS: usize = 256;

/// 删除后清理 MediaStore 里对应的行。
///
/// 扫描父目录不会递归删掉子项的行，所以删除走按路径直接删行；失败只记日志，
/// 文件本身已经移入回收站，不影响同步结果。
pub fn removed(paths: &[PathBuf]) {
    #[cfg(target_os = "android")]
    android::send(android::Method::Remove, paths);
    #[cfg(not(target_os = "android"))]
    {
        let _ = paths;
    }
}

/// 通知系统重新扫描这些路径（目录路径会扫描整个子树）。
pub fn scan(paths: &[PathBuf]) {
    #[cfg(target_os = "android")]
    android::send(android::Method::Scan, paths);
    #[cfg(not(target_os = "android"))]
    {
        let _ = paths;
    }
}

#[cfg(target_os = "android")]
mod android {
    use super::MAX_SCAN_PATHS;
    use crate::jni::{load_class, with_context};
    use jni::{
        jni_sig, jni_str,
        objects::{JObject, JValue},
    };
    use std::path::PathBuf;

    /// 调用哪个 Java 方法：写入后扫描 / 删除后删行。
    #[derive(Clone, Copy)]
    pub(super) enum Method {
        Scan,
        Remove,
    }

    pub(super) fn send(method: Method, paths: &[PathBuf]) {
        let mut utf8: Vec<String> = Vec::new();
        for path in paths.iter().take(MAX_SCAN_PATHS) {
            match path.to_str() {
                Some(text) => utf8.push(text.to_owned()),
                // 共享存储上的非 UTF-8 路径进不了 MediaScanner；交给系统扫描兜底。
                None => eprintln!("[localsync-platform] 媒体库刷新跳过非 UTF-8 路径"),
            }
        }
        if utf8.is_empty() {
            return;
        }
        let result = with_context(|env, app| {
            let class = load_class(env, app, jni_str!("dev.localsync.Glue"))?;
            let array = env.new_object_array(
                utf8.len() as jni::sys::jsize,
                jni_str!("java/lang/String"),
                JObject::null(),
            )?;
            for (index, text) in utf8.iter().enumerate() {
                let item = env.new_string(text)?;
                array.set_element(env, index, &item)?;
            }
            let name = match method {
                Method::Scan => jni_str!("scanMedia"),
                Method::Remove => jni_str!("removeMedia"),
            };
            env.call_static_method(
                &class,
                name,
                jni_sig!("(Landroid/content/Context;[Ljava/lang/String;)V"),
                &[JValue::Object(app), JValue::Object(&array)],
            )?
            .v()
        });
        if let Err(error) = result {
            eprintln!(
                "[localsync-platform] {} 失败：{error}",
                match method {
                    Method::Scan => "媒体库刷新",
                    Method::Remove => "媒体库删行",
                }
            );
        }
    }
}

#[cfg(test)]
mod tests {
    /// 桌面 / 测试环境是空操作，空列表也不能 panic。
    #[test]
    fn scan_and_remove_are_noop_off_android() {
        super::scan(&[]);
        super::scan(&[std::path::PathBuf::from("/tmp/a")]);
        super::removed(&[]);
        super::removed(&[std::path::PathBuf::from("/tmp/a")]);
    }
}
