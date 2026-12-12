//! 触摸反馈。
//!
//! 桌面无操作；Android 通过 JNI 调 `Vibrator`，只用于「彻底删除」这类不可逆确认。
//! 这是平台差异，业务层只调用 [`tap`]，不出现 `cfg(target_os)`。

/// 短促的确认反馈；失败时静默，不影响主流程。
pub fn tap() {
    #[cfg(target_os = "android")]
    android::tap();
}

#[cfg(target_os = "android")]
mod android {
    use jni::{
        JavaVM, jni_sig, jni_str,
        objects::{JObject, JValue},
    };

    #[allow(unsafe_code)]
    pub fn tap() {
        let context = ndk_context::android_context();
        // SAFETY: `ndk_context` 由 Android 运行时（android-activity）在进入
        // android_main 前初始化；这里的 VM / Activity 指针在进程存活期间有效。
        let vm = unsafe { JavaVM::from_raw(context.vm().cast()) };
        let result = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            // SAFETY: Activity 是全局引用，生命周期覆盖本次调用；包装成局部
            // `JObject` 只为传参，不删除该引用。
            let activity = unsafe { JObject::from_raw(env, context.context().cast()) };
            let service = env.new_string("vibrator")?;
            let vibrator = env
                .call_method(
                    &activity,
                    jni_str!("getSystemService"),
                    jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                    &[JValue::Object(&service)],
                )?
                .l()?;
            // API 26+：18ms、默认振幅；minSdk 30。
            let effect = env
                .call_static_method(
                    jni_str!("android/os/VibrationEffect"),
                    jni_str!("createOneShot"),
                    jni_sig!("(JI)Landroid/os/VibrationEffect;"),
                    &[JValue::Long(18), JValue::Int(-1)],
                )?
                .l()?;
            env.call_method(
                &vibrator,
                jni_str!("vibrate"),
                jni_sig!("(Landroid/os/VibrationEffect;)V"),
                &[JValue::Object(&effect)],
            )?
            .v()?;
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("[localsync-platform] 震动反馈失败：{error}");
        }
    }
}
