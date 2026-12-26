use std::collections::BTreeMap;
use std::path::Path;

use slint_build::{CompilerConfiguration, DefaultTranslationContext};

fn main() {
    let config = CompilerConfiguration::new()
        .with_bundled_translations("i18n")
        .with_default_translation_context(DefaultTranslationContext::None);
    if let Err(error) = slint_build::compile_with_config("ui/main.slint", config) {
        panic!("编译 Slint UI 失败：{error}");
    }
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/theme.slint");
    println!("cargo:rerun-if-changed=ui/components.slint");
    println!("cargo:rerun-if-changed=assets/icon.svg");
    generate_catalog();
    embed_windows_icon();
}

fn rust_string(value: &str) -> String {
    format!("{value:?}")
}

/// 把 `i18n/zh-CN/LC_MESSAGES/localsync-ui.po` 编译成 Rust 侧静态文案表。
///
/// 与 Slint 的 `with_bundled_translations` 共用同一份 `.po`，翻译源只有一处；
/// 英文是源语言，不生成英文表。
fn generate_catalog() {
    println!("cargo:rerun-if-changed=i18n");
    let po_path = Path::new("i18n/zh-CN/LC_MESSAGES/localsync-ui.po");
    println!("cargo:rerun-if-changed=i18n/zh-CN/LC_MESSAGES/localsync-ui.po");
    let catalog = rspolib::pofile(po_path)
        .unwrap_or_else(|error| panic!("解析 {} 失败：{error}", po_path.display()));
    let mut singular: BTreeMap<String, String> = BTreeMap::new();
    for entry in &catalog.entries {
        if entry.obsolete || entry.fuzzy() || entry.msgid.is_empty() {
            continue;
        }
        if entry.msgid_plural.is_some() {
            continue;
        }
        let Some(msgstr) = entry.msgstr.as_deref().filter(|text| !text.is_empty()) else {
            continue;
        };
        if let Some(old) = singular.insert(entry.msgid.clone(), msgstr.to_owned())
            && old != msgstr
        {
            panic!("zh-CN 译文重复且不一致：{}", entry.msgid);
        }
    }
    let mut output = String::from("// 由 build.rs 从 zh-CN PO 生成，不要手改。\n");
    output.push_str("pub(crate) static ZH_CN_MESSAGES: &[(&str, &str)] = &[\n");
    for (msgid, msgstr) in &singular {
        output.push_str(&format!(
            "    ({}, {}),\n",
            rust_string(msgid),
            rust_string(msgstr)
        ));
    }
    output.push_str("];\n");
    let Some(out_dir) = std::env::var_os("OUT_DIR") else {
        panic!("OUT_DIR 未设置");
    };
    let out_path = Path::new(&out_dir).join("catalog.rs");
    if let Err(error) = std::fs::write(&out_path, output) {
        panic!("写入 {} 失败：{error}", out_path.display());
    }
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
