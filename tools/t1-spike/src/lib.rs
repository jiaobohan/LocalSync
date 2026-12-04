//! T1 前置验证探针（见 `doc/Roadmap.md` 第三节）。
//!
//! 桌面入口在 `main.rs`，Android 入口是 [`android_main`]。

pub mod probe;
pub mod ui;

/// Android 的 native 入口：由 `android-activity` 在原生线程上调用。
///
/// 必须保持 `no_mangle`，符号名固定为 `android_main`。
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub fn android_main(app: slint::android::AndroidApp) {
    if let Err(error) = slint::android::init(app) {
        eprintln!("Slint 后端初始化失败：{error}");
        return;
    }
    if let Err(error) = ui::run() {
        eprintln!("探针窗口退出：{error}");
    }
}
