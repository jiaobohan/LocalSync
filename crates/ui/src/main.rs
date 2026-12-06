//! 桌面入口：界面实现与进程内测试都在 `lib.rs`，Android 入口是
//! `lib.rs` 的 `android_main`。

fn main() -> Result<(), Box<dyn std::error::Error>> {
    localsync_ui_app::run_desktop()
}
