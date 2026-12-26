//! 桌面入口：界面实现与进程内测试都在 `lib.rs`，Android 入口是
//! `lib.rs` 的 `android_main`。
//!
//! Windows release 使用 GUI 子系统：双击只打开应用窗口，不再附带控制台
//! 终端；debug 保留控制台，方便从终端查看日志与 panic。GUI 子系统下
//! stderr 不可见，启动失败改用原生对话框提示原因。

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    match localsync_ui_app::run_desktop() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report_startup_error(error.as_ref());
            ExitCode::FAILURE
        }
    }
}

/// 启动失败（窗口尚未创建）时的唯一可见通道：桌面 release 走原生错误
/// 对话框，其余构建仍写 stderr（带控制台）。
fn report_startup_error(error: &dyn std::error::Error) {
    #[cfg(all(windows, not(debug_assertions)))]
    {
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title(localsync_ui_app::startup_error_title())
            .set_description(error.to_string())
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    }
    #[cfg(not(all(windows, not(debug_assertions))))]
    {
        eprintln!("LocalSync 启动失败：{error}");
    }
}
