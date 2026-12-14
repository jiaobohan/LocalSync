//! 发现期的网络准备（Android）：Wi-Fi 绑定与 mDNS 多播锁。
//!
//! 只影响本进程的套接字与 Wi-Fi 多播接收，不改变系统网络状态；桌面没有对应概念，
//! 所有函数都是空操作。多播锁必须一直持有到发现结束，否则 GC 之后锁会失效。

/// 发现开始：绑定进程到当前 Wi-Fi 网络并拿住多播锁。
///
/// 失败只记日志：绑定是优化项，锁拿不到最多是 mDNS 收不到对端广播，
/// 不阻塞本机主动连接。
pub fn begin_discovery() {
    #[cfg(target_os = "android")]
    android::call(true);
}

/// 发现结束：释放多播锁并取消 Wi-Fi 绑定。可重复调用。
pub fn end_discovery() {
    #[cfg(target_os = "android")]
    android::call(false);
}

#[cfg(target_os = "android")]
mod android {
    use crate::jni::{load_class, with_context};
    use jni::{jni_sig, jni_str, objects::JValue};

    pub(super) fn call(begin: bool) {
        let result = with_context(|env, app| {
            let class = load_class(env, app, jni_str!("dev.localsync.Glue"))?;
            let method = if begin {
                jni_str!("startDiscovery")
            } else {
                jni_str!("stopDiscovery")
            };
            env.call_static_method(
                &class,
                method,
                jni_sig!("(Landroid/content/Context;)Z"),
                &[JValue::Object(app)],
            )?
            .z()
        });
        match result {
            Ok(_) => {}
            Err(error) => eprintln!(
                "[localsync-platform] {} 发现期网络准备失败：{error}",
                if begin { "开始" } else { "结束" }
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    /// 桌面 / 测试环境为空操作，不能 panic。
    #[test]
    fn discovery_guard_is_noop_off_android() {
        super::begin_discovery();
        super::end_discovery();
        super::end_discovery();
    }
}
