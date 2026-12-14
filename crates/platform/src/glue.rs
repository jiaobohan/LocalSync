//! Android 系统胶水：权限、前台服务、网络绑定、媒体库与密钥保护。
//!
//! 系统接口在 `crates/platform/android/java/dev/localsync/*.java` 里实现，这里只做
//! JNI 调用与错误收敛：不传文件数据，只传控制信息。其它平台返回「不适用」（`None`），
//! 调用方必须把它和「未授权」区分开，不能用 `None` 当作拒绝。

use crate::PlatformError;

/// 全文件权限（`MANAGE_EXTERNAL_STORAGE`）是否已授予。
///
/// 非 Android 返回 `None`（不适用）；Android 上查询失败也只记日志并返回 `None`，
/// 由界面按「不适用」隐藏入口，不虚构授权状态。
#[must_use]
pub fn storage_access_granted() -> Option<bool> {
    #[cfg(target_os = "android")]
    {
        match android::storage_access_granted() {
            Ok(granted) => Some(granted),
            Err(error) => {
                // 界面每秒重查一次：只在第一次失败时刷日志，避免淹没 logcat。
                static REPORTED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("[localsync-platform] 查询全文件权限失败：{error}");
                }
                None
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        None
    }
}

/// 通知是否可用（Android 13+ 取决于 `POST_NOTIFICATIONS`）。
///
/// 非 Android 返回 `None`；查询失败与 [`storage_access_granted`] 一样只记一次日志。
#[must_use]
pub fn notification_access_granted() -> Option<bool> {
    #[cfg(target_os = "android")]
    {
        match android::notification_access_granted() {
            Ok(enabled) => Some(enabled),
            Err(error) => {
                static REPORTED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("[localsync-platform] 查询通知权限失败：{error}");
                }
                None
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        None
    }
}

/// 申请通知权限：Android 13+ 弹运行时对话框，更早版本打开应用通知设置。
pub fn request_notification_access() -> Result<(), PlatformError> {
    #[cfg(target_os = "android")]
    {
        android::request_notification_access()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(PlatformError::Glue {
            detail: "仅 Android 需要申请通知权限".to_owned(),
        })
    }
}

/// 打开系统的「所有文件访问权限」页面。
///
/// 非 Android 返回 [`PlatformError::Glue`]：调用方本就不该在桌面显示这个入口。
pub fn request_storage_access() -> Result<(), PlatformError> {
    #[cfg(target_os = "android")]
    {
        android::request_storage_access()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(PlatformError::Glue {
            detail: "仅 Android 需要全文件权限".to_owned(),
        })
    }
}

#[cfg(target_os = "android")]
mod android {
    use crate::PlatformError;
    use crate::jni::{load_class, with_context};
    use jni::{jni_sig, jni_str, objects::JValue};

    /// 与 `crates/platform/android/java/dev/localsync/Glue.java` 一一对应的类名。
    fn glue_class<'local>(
        env: &mut jni::Env<'local>,
        app: &jni::objects::JObject,
    ) -> jni::errors::Result<jni::objects::JClass<'local>> {
        load_class(env, app, jni_str!("dev.localsync.Glue"))
    }

    pub(super) fn storage_access_granted() -> Result<bool, PlatformError> {
        with_context(|env, app| {
            let class = glue_class(env, app)?;
            env.call_static_method(&class, jni_str!("allFilesAccess"), jni_sig!("()Z"), &[])?
                .z()
        })
    }

    pub(super) fn notification_access_granted() -> Result<bool, PlatformError> {
        with_context(|env, app| {
            let class = glue_class(env, app)?;
            env.call_static_method(
                &class,
                jni_str!("notificationsEnabled"),
                jni_sig!("(Landroid/content/Context;)Z"),
                &[JValue::Object(app)],
            )?
            .z()
        })
    }

    pub(super) fn request_notification_access() -> Result<(), PlatformError> {
        let started = with_context(|env, app| {
            let class = glue_class(env, app)?;
            env.call_static_method(
                &class,
                jni_str!("requestNotifications"),
                jni_sig!("()Z"),
                &[],
            )?
            .z()
        })?;
        if started {
            Ok(())
        } else {
            Err(PlatformError::Glue {
                detail: "没有可用的 Activity，无法申请通知权限".to_owned(),
            })
        }
    }

    pub(super) fn request_storage_access() -> Result<(), PlatformError> {
        let started = with_context(|env, app| {
            let class = glue_class(env, app)?;
            env.call_static_method(
                &class,
                jni_str!("requestAllFilesAccess"),
                jni_sig!("(Landroid/content/Context;)Z"),
                &[JValue::Object(app)],
            )?
            .z()
        })?;
        if started {
            Ok(())
        } else {
            Err(PlatformError::Glue {
                detail: "系统没有可用的存储权限页面".to_owned(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    /// 非 Android 主机上胶水必须报「不适用」，而不是假装未授权。
    #[cfg(not(target_os = "android"))]
    #[test]
    fn glue_is_not_applicable_off_android() {
        assert_eq!(super::storage_access_granted(), None);
        assert!(super::request_storage_access().is_err());
        assert_eq!(super::notification_access_granted(), None);
        assert!(super::request_notification_access().is_err());
    }
}
