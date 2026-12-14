//! 同步会话的前台服务与进度通知（Android）。
//!
//! 只在同步期间存在：开始同步拉起前台服务，结束即停，不做常驻进程。
//! 通知只含控制信息（标题 + 进度文字），不出现文件名或路径。
//! 桌面没有对应概念，所有函数都是空操作——调用方不需要区分平台。

#[cfg(target_os = "android")]
use crate::PlatformError;

/// 同步开始：拉起前台服务并显示第一条通知。
///
/// 失败只记日志：通知是辅助信息，不能因为系统拒绝前台服务就让同步失败。
pub fn start(title: &str, text: &str) {
    #[cfg(target_os = "android")]
    android::call_start(title, text);
    #[cfg(not(target_os = "android"))]
    {
        let _ = (title, text);
    }
}

/// 更新进度文字（同一通知 id，静默替换）。
pub fn update(title: &str, text: &str) {
    #[cfg(target_os = "android")]
    android::call_update(title, text);
    #[cfg(not(target_os = "android"))]
    {
        let _ = (title, text);
    }
}

/// 结束同步：停掉前台服务，通知随服务一起消失。
pub fn stop() {
    #[cfg(target_os = "android")]
    android::call_stop();
}

#[cfg(target_os = "android")]
mod android {
    use super::PlatformError;
    use crate::jni::{load_class, with_context};
    use jni::{jni_sig, jni_str, objects::JValue};

    /// 启动前台服务：Java 侧返回是否成功拉起。
    pub(super) fn call_start(title: &str, text: &str) {
        let result = with_context(|env, app| {
            let class = load_class(env, app, jni_str!("dev.localsync.Glue"))?;
            let title = env.new_string(title)?;
            let text = env.new_string(text)?;
            env.call_static_method(
                &class,
                jni_str!("startForeground"),
                jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)Z"),
                &[
                    JValue::Object(app),
                    JValue::Object(&title),
                    JValue::Object(&text),
                ],
            )?
            .z()
        });
        report("startForeground", result);
    }

    /// 刷新进度通知：Java 侧只负责 notify，没有返回值。
    pub(super) fn call_update(title: &str, text: &str) {
        let result = with_context(|env, app| {
            let class = load_class(env, app, jni_str!("dev.localsync.Glue"))?;
            let title = env.new_string(title)?;
            let text = env.new_string(text)?;
            env.call_static_method(
                &class,
                jni_str!("updateForeground"),
                jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V"),
                &[
                    JValue::Object(app),
                    JValue::Object(&title),
                    JValue::Object(&text),
                ],
            )?
            .v()
        });
        report("updateForeground", result.map(|()| true));
    }

    pub(super) fn call_stop() {
        let result = with_context(|env, app| {
            let class = load_class(env, app, jni_str!("dev.localsync.Glue"))?;
            env.call_static_method(
                &class,
                jni_str!("stopForeground"),
                jni_sig!("(Landroid/content/Context;)V"),
                &[JValue::Object(app)],
            )?
            .v()
        });
        report("stopForeground", result.map(|()| true));
    }

    fn report(method: &str, result: Result<bool, PlatformError>) {
        match result {
            Ok(true) => {}
            Ok(false) => eprintln!("[localsync-platform] {method} 被系统拒绝"),
            Err(error) => eprintln!("[localsync-platform] {method} 失败：{error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    /// 桌面 / 测试环境里前台服务是空操作，不能 panic。
    #[test]
    fn foreground_is_noop_off_android() {
        super::start("LocalSync", "正在同步");
        super::update("LocalSync", "已接收 1/2 个文件");
        super::stop();
    }
}
