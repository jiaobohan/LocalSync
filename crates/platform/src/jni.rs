//! Android JNI 的公共部分：线程附着、Application 上下文与类加载。
//!
//! `ndk-context` 暴露的是 **Application**（`Context`）的全局引用，不是 Activity：
//! 需要界面时由 Java 侧用 `Context` + `FLAG_ACTIVITY_NEW_TASK` 处理，这里不做强转。
//! 应用类不在引导类加载器里，`FindClass` 在原生线程上也找不到它们，因此统一走
//! `Context.getClassLoader()` 再 `loadClass`。

use crate::PlatformError;
use jni::{
    objects::{JClass, JClassLoader, JObject},
    refs::LoaderContext,
    strings::JNIStr,
};

/// 在 Application 上下文里执行一次 JNI 调用。
///
/// 调用线程可能是 `android_main`，也可能是引擎的 tokio 线程：`attach_current_thread`
/// 会按需附着，结束时只拆自己附着的线程。
#[allow(unsafe_code)]
pub(crate) fn with_context<T>(
    call: impl FnOnce(&mut jni::Env, &JObject) -> jni::errors::Result<T>,
) -> Result<T, PlatformError> {
    let context = ndk_context::android_context();
    // SAFETY: `ndk_context` 由 Android 运行时（android-activity）在进入 `android_main`
    // 前初始化；VM / Application 指针在进程存活期间有效。
    let vm = unsafe { jni::JavaVM::from_raw(context.vm().cast()) };
    vm.attach_current_thread(|env| -> jni::errors::Result<T> {
        // SAFETY: 同上，Application 是全局引用，生命周期覆盖本次调用；包装成局部
        // `JObject` 只为传参与取类加载器，不删除该引用。
        let app = unsafe { JObject::from_raw(env, context.context().cast()) };
        call(env, &app)
    })
    .map_err(|error| PlatformError::Glue {
        detail: error.to_string(),
    })
}

/// 加载应用类：`name` 用 JNI 二进制名（`dev.localsync.Glue`）。
pub(crate) fn load_class<'local>(
    env: &mut jni::Env<'local>,
    app: &JObject,
    name: &JNIStr,
) -> jni::errors::Result<JClass<'local>> {
    let loader = env
        .call_method(
            app,
            jni::jni_str!("getClassLoader"),
            jni::jni_sig!("()Ljava/lang/ClassLoader;"),
            &[],
        )?
        .l()?;
    let loader = JClassLoader::cast_local(env, loader)?;
    LoaderContext::Loader(&loader).load_class(env, name, false)
}
