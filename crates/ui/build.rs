fn main() {
    if let Err(error) = slint_build::compile("ui/main.slint") {
        panic!("编译 Slint UI 失败：{error}");
    }
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/theme.slint");
    println!("cargo:rerun-if-changed=ui/components.slint");
    println!("cargo:rerun-if-changed=assets/icon.svg");
    embed_windows_icon();
}

/// Windows exe 文件图标：资源管理器 / 快捷方式读取 exe 内嵌资源，与 Slint
/// 运行时窗口图标（`MainWindow.icon`）互补。
#[cfg(windows)]
fn embed_windows_icon() {
    // 仅 Windows 目标：在 Windows 主机上交叉构建 Android 时不能把 .res 链接进 .so。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if let Err(error) =
        embed_resource::compile("assets/app.rc", embed_resource::NONE).manifest_optional()
    {
        panic!("嵌入 Windows 图标资源失败：{error}");
    }
}

#[cfg(not(windows))]
fn embed_windows_icon() {}
