//! 界面文案的多语言支持。
//!
//! - Slint 静态文案走 `@tr(...)` 与打包翻译（`crates/ui/i18n/<lang>/LC_MESSAGES/localsync-ui.po`）；
//! - Rust 侧动态文案走 [`t!`]，翻译表由 `build.rs` 从同一份 `.po` 生成；
//! - 英文是源语言与默认回退；中文由 `zh-CN` 目录提供；
//! - 语言偏好只属于界面，取值 `system` / `zh-CN` / `en` 由宿主持久化。

use std::cell::Cell;
use std::fmt::{Display, Write as _};

include!(concat!(env!("OUT_DIR"), "/catalog.rs"));

/// 实际生效的界面语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    /// 简体中文。
    ZhCn,
    /// 英文（源语言与默认回退）。
    En,
}

/// 用户在界面里选择的语言偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LocalePreference {
    /// 跟随系统。
    #[default]
    System,
    /// 简体中文。
    ZhCn,
    /// 英文。
    En,
}

impl LocalePreference {
    /// 从设置值解析；未知值回到跟随系统。
    #[must_use]
    pub fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("zh-CN") => Self::ZhCn,
            Some("en") => Self::En,
            _ => Self::System,
        }
    }

    /// 写入设置的稳定值。
    #[must_use]
    pub const fn as_setting(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }

    /// 本机页语言分段控件的选中下标。
    #[must_use]
    pub const fn index(self) -> i32 {
        match self {
            Self::System => 0,
            Self::ZhCn => 1,
            Self::En => 2,
        }
    }

    /// 从分段控件下标还原偏好。
    #[must_use]
    pub const fn from_index(index: i32) -> Self {
        match index {
            1 => Self::ZhCn,
            2 => Self::En,
            _ => Self::System,
        }
    }
}

/// 规范化系统语言标签并选择支持的语言。
///
/// `zh*` 选简体中文，其余一律回退英文（源语言）。
#[must_use]
pub fn locale_from_tag(tag: &str) -> Locale {
    let normalized = tag.trim().replace('_', "-");
    let without_encoding = normalized.split('.').next().unwrap_or("");
    let base = without_encoding.split('@').next().unwrap_or("");
    let lower = base.to_ascii_lowercase();
    if lower == "zh" || lower.starts_with("zh-") {
        Locale::ZhCn
    } else {
        Locale::En
    }
}

/// 根据语言偏好与系统标签解析最终语言。
#[must_use]
pub fn resolve(preference: LocalePreference, system_locale: Option<&str>) -> Locale {
    match preference {
        LocalePreference::ZhCn => Locale::ZhCn,
        LocalePreference::En => Locale::En,
        LocalePreference::System => system_locale.map_or(Locale::En, locale_from_tag),
    }
}

thread_local! {
    static CURRENT: Cell<Locale> = const {
        #[cfg(test)]
        {
            Cell::new(Locale::ZhCn)
        }
        #[cfg(not(test))]
        {
            Cell::new(Locale::En)
        }
    };
}

/// 当前生效语言。
#[must_use]
pub fn current_locale() -> Locale {
    CURRENT.with(Cell::get)
}

/// 设置当前生效语言（只影响当前线程；UI 与测试都在主线程使用）。
pub fn set_locale(locale: Locale) {
    CURRENT.with(|current| current.set(locale));
}

/// 把当前语言同步给 Slint 的打包翻译。
///
/// 必须在创建首个组件之后调用；失败时保持默认源语言英文。
pub fn apply_slint_locale() -> Result<(), slint::SelectBundledTranslationError> {
    match current_locale() {
        Locale::ZhCn => slint::select_bundled_translation("zh-CN"),
        Locale::En => slint::select_bundled_translation(""),
    }
}

fn lookup_singular(msgid: &str) -> Option<&'static str> {
    match current_locale() {
        Locale::En => None,
        Locale::ZhCn => ZH_CN_MESSAGES
            .binary_search_by(|(id, _)| (*id).cmp(msgid))
            .ok()
            .map(|index| ZH_CN_MESSAGES[index].1),
    }
}

fn format_template(template: &str, args: &[&dyn Display]) -> String {
    let mut output = String::with_capacity(template.len() + 16);
    let mut chars = template.char_indices().peekable();
    let mut sequential = 0usize;
    while let Some((_, ch)) = chars.next() {
        match ch {
            '{' => {
                if matches!(chars.peek(), Some((_, '{'))) {
                    chars.next();
                    output.push('{');
                    continue;
                }
                let mut placeholder = String::new();
                let mut closed = false;
                for (_, next) in chars.by_ref() {
                    if next == '}' {
                        closed = true;
                        break;
                    }
                    placeholder.push(next);
                }
                if !closed {
                    output.push('{');
                    output.push_str(&placeholder);
                    continue;
                }
                if placeholder.is_empty() {
                    if let Some(arg) = args.get(sequential) {
                        let _ = write!(output, "{arg}");
                    }
                    sequential += 1;
                } else if let Ok(index) = placeholder.parse::<usize>() {
                    if let Some(arg) = args.get(index) {
                        let _ = write!(output, "{arg}");
                    }
                } else {
                    // 英文源文可能保留描述性占位符（如 `{name}`），按出现顺序消耗参数。
                    if let Some(arg) = args.get(sequential) {
                        let _ = write!(output, "{arg}");
                    }
                    sequential += 1;
                }
            }
            '}' => {
                if matches!(chars.peek(), Some((_, '}'))) {
                    chars.next();
                }
                output.push('}');
            }
            other => output.push(other),
        }
    }
    output
}

/// 翻译并格式化一条非复数文案。
#[must_use]
pub fn message(msgid: &'static str, args: &[&dyn Display]) -> String {
    let template = lookup_singular(msgid).unwrap_or(msgid);
    format_template(template, args)
}

/// 翻译无参数文案（返回 `String` 以便统一覆盖到 `SharedString`）。
#[macro_export]
macro_rules! t {
    ($msgid:literal $(, $arg:expr)* $(,)?) => {
        $crate::i18n::message($msgid, &[$(&$arg as &dyn ::std::fmt::Display),*])
    };
}

/// 翻译复数文案：`{n}` 为数量，额外参数用 `{0}` 等位置占位符。
#[macro_export]
macro_rules! tn {
    ($singular:literal, $plural:literal, $count:expr $(, $arg:expr)* $(,)?) => {
        $crate::i18n::plural_message(
            $singular,
            $plural,
            $count as i64,
            &[$(&$arg as &dyn ::std::fmt::Display),*],
        )
    };
}

/// 宿主 / 引擎仍以中文返回的说明文案；英文界面下把已知固定文案映射为英文。
///
/// 这是过渡层：新代码的界面文案必须走 [`message`] 的英文 msgid，不再往这里加。
#[must_use]
pub fn localize_host_detail(detail: &str) -> String {
    if current_locale() != Locale::En {
        return detail.to_owned();
    }
    const STATIC_DETAILS: &[(&str, &str)] = &[
        ("宿主启动超时", "Host startup timed out"),
        (
            "连接超时：对端无响应，设备可能已离线",
            "Connection timed out: the remote device is not responding and may be offline",
        ),
        ("用户取消", "Cancelled by user"),
        ("本机主动断开", "Disconnected locally"),
        (
            "当前没有与对端的会话；请先连接",
            "No active session with the remote device; connect first",
        ),
        (
            "对端已取消或断开",
            "Remote device cancelled or disconnected",
        ),
        ("配对请求已超时", "Pairing request timed out"),
        ("已开始配对", "Pairing started"),
        ("本机清理应用数据", "Clearing app data locally"),
        ("应用数据已清理", "App data cleared"),
        (
            "连接的设备不是已配对的设备：请确认对端在线，或重新配对",
            "The connected device is not paired: confirm the remote device is online or pair again",
        ),
        ("设备尚未配对：请先配对", "Device is not paired; pair first"),
        ("配对完成，正在重新连接", "Pairing complete; reconnecting"),
        ("宿主已停止", "Host stopped"),
        (
            "当前已有会话；请先断开",
            "A session is already active; disconnect first",
        ),
        ("对端结束会话", "Remote device ended the session"),
        ("连接断开", "Connection lost"),
        ("端点已关闭", "Endpoint closed"),
        (
            "没有可执行的预演结果；请先预演",
            "No preview result to execute; run a preview first",
        ),
        ("配对已取消", "Pairing cancelled"),
        (
            "正在配对；请先完成或取消",
            "Pairing in progress; finish or cancel it first",
        ),
        (
            "等待本机确认超时",
            "Timed out waiting for local confirmation",
        ),
        (
            "等待对端配对确认超时",
            "Timed out waiting for remote pairing confirmation",
        ),
        ("配对请求被拒绝", "Pairing request declined"),
        ("已拒绝配对请求", "Pairing request declined"),
        ("目录不存在", "Folder does not exist"),
        (
            "只能为「我的目录」设置共享范围",
            "Share scope is only available for My folders",
        ),
        ("连接对端超时", "Timed out connecting to the remote device"),
        (
            "对端握手超时；请让对方稍后重试",
            "Remote handshake timed out; ask the other side to retry later",
        ),
        (
            "对端设备与目标不符",
            "The remote device does not match the target",
        ),
        ("对端忙", "Remote device busy"),
        ("对端拒绝", "Remote device declined"),
        (
            "短码不一致，配对被拒绝",
            "Codes do not match; pairing declined",
        ),
        (
            "配对连接任务已取消",
            "Pairing connection task was cancelled",
        ),
        (
            "发现到的设备没有可用地址",
            "The discovered device has no usable address",
        ),
        ("设备地址无效", "Invalid device address"),
        ("未选择保存位置", "No save folder selected"),
        (
            "未设置默认下载目录，请选择保存位置",
            "No default download folder is set; choose a save folder",
        ),
        (
            "当前没有待处理的文件传输请求",
            "No pending file transfer request",
        ),
        (
            "对端版本不支持直接传输文件",
            "The remote device does not support direct file transfer",
        ),
        (
            "请先完成或取消当前预演",
            "Finish or cancel the current preview first",
        ),
        (
            "请先接受或拒绝文件传输请求",
            "Accept or decline the file transfer request first",
        ),
        ("请选择至少一个文件", "Choose at least one file"),
        ("用户拒绝接收", "Declined by user"),
        ("传输已取消", "Transfer cancelled"),
        ("对端中止了传输", "The remote device aborted the transfer"),
        (
            "当前会话正忙，请稍后再传输",
            "The session is busy; try transferring again later",
        ),
    ];
    if let Some((_, translated)) = STATIC_DETAILS.iter().find(|(zh, _)| *zh == detail) {
        return (*translated).to_owned();
    }
    if let Some(rest) = detail.strip_prefix("配对失败次数过多") {
        return format!("Too many pairing failures: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("导出日志失败：") {
        return format!("Failed to export logs: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("发送配对确认失败：") {
        return format!("Failed to send pairing confirmation: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("写入信任库失败：") {
        return format!("Failed to write trust store: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("等待对端配对确认失败：") {
        return format!("Failed waiting for remote pairing confirmation: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("导出配对短码失败：") {
        return format!("Failed to export pairing code: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("派生配对短码失败：") {
        return format!("Failed to derive pairing code: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("部分目录或文件无法读取") {
        return format!("Some folders or files are unreadable{rest}");
    }
    if let Some(rest) = detail.strip_prefix("对方拒绝接收：") {
        return format!("Declined by the remote device: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("传输中止：") {
        return format!("Transfer aborted: {rest}");
    }
    if let Some(rest) = detail.strip_prefix("无法创建保存目录 ") {
        return format!("Failed to create save folder {rest}");
    }
    if let Some(rest) = detail.strip_prefix("无法访问保存目录 ") {
        return format!("Failed to access save folder {rest}");
    }
    detail.to_owned()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_tags_are_normalized() {
        assert_eq!(locale_from_tag("zh-CN"), Locale::ZhCn);
        assert_eq!(locale_from_tag("zh_CN.UTF-8"), Locale::ZhCn);
        assert_eq!(locale_from_tag("zh-Hant-TW"), Locale::ZhCn);
        assert_eq!(locale_from_tag("en-US"), Locale::En);
        assert_eq!(locale_from_tag("fr-FR"), Locale::En);
        assert_eq!(locale_from_tag("C"), Locale::En);
    }

    #[test]
    fn preference_overrides_system_locale() {
        assert_eq!(
            resolve(LocalePreference::System, Some("zh-CN")),
            Locale::ZhCn
        );
        assert_eq!(resolve(LocalePreference::System, Some("en-US")), Locale::En);
        assert_eq!(resolve(LocalePreference::System, None), Locale::En);
        assert_eq!(resolve(LocalePreference::ZhCn, Some("en-US")), Locale::ZhCn);
        assert_eq!(resolve(LocalePreference::En, Some("zh-CN")), Locale::En);
        for index in 0..3 {
            assert_eq!(
                LocalePreference::from_index(index).index(),
                index,
                "index round-trip"
            );
        }
    }

    #[test]
    fn catalog_has_expected_language() {
        assert!(!ZH_CN_MESSAGES.is_empty());
        assert!(
            ZH_CN_MESSAGES.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "singular catalog must be sorted and unique"
        );
    }

    #[test]
    fn format_reorders_and_resolves_arguments() {
        assert_eq!(
            format_template("Hello {}, {0}", &[&"world"]),
            "Hello world, world"
        );
        assert_eq!(format_template("{1} then {0}", &[&"a", &"b"]), "b then a");
        assert_eq!(format_template("{{ok}} {}", &[&1]), "{ok} 1");
        assert_eq!(format_template("{name} items", &[&3]), "3 items");
    }

    fn decode_source_literal(raw: &str) -> String {
        let mut out = String::new();
        let mut chars = raw.chars();
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                out.push(ch);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        }
        out
    }

    fn source_msgids(source: &str, marker: &str) -> Vec<String> {
        let mut ids = Vec::new();
        let mut offset = 0_usize;
        while let Some(relative) = source[offset..].find(marker) {
            let start = offset + relative;
            let previous = source[..start].chars().next_back();
            if previous.is_some_and(|ch| ch.is_alphanumeric() || ch == '_') {
                offset = start + marker.len();
                continue;
            }
            let rest = &source[start + marker.len()..];
            offset = source.len() - rest.len();
            let mut raw = String::new();
            let mut escaped = false;
            for ch in rest.chars() {
                if escaped {
                    raw.push('\\');
                    raw.push(ch);
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    break;
                } else {
                    raw.push(ch);
                }
            }
            ids.push(decode_source_literal(&raw));
        }
        ids
    }

    #[test]
    fn zh_cn_catalog_covers_every_ui_message() {
        set_locale(Locale::ZhCn);
        let mut msgids = source_msgids(include_str!("../ui/main.slint"), "@tr(\"");
        msgids.extend(source_msgids(
            include_str!("../ui/components.slint"),
            "@tr(\"",
        ));
        let lib = include_str!("lib.rs");
        let cut = lib.find("mod tests {").unwrap_or(lib.len());
        let production = &lib[..cut];
        msgids.extend(source_msgids(production, "t!(\""));
        assert!(!msgids.is_empty());
        let mut missing = Vec::new();
        for msgid in &msgids {
            if lookup_singular(msgid).is_none() {
                missing.push(msgid.clone());
            }
        }
        assert!(missing.is_empty(), "zh-CN 缺少界面文案翻译：{missing:?}");
        for (msgid, msgstr) in ZH_CN_MESSAGES {
            assert_eq!(
                placeholder_count(msgid),
                placeholder_count(msgstr),
                "占位符数量不一致：{msgid:?} -> {msgstr:?}"
            );
        }
    }

    fn placeholder_count(template: &str) -> usize {
        let mut count = 0;
        let mut chars = template.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '{' {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    continue;
                }
                if chars.any(|next| next == '}') {
                    count += 1;
                }
            } else if ch == '}' && chars.peek() == Some(&'}') {
                chars.next();
            }
        }
        count
    }

    #[test]
    fn host_details_map_to_english_only() {
        set_locale(Locale::En);
        assert_eq!(localize_host_detail("本机主动断开"), "Disconnected locally");
        assert_eq!(localize_host_detail("已配对"), "已配对");
        set_locale(Locale::ZhCn);
        assert_eq!(localize_host_detail("本机主动断开"), "本机主动断开");
    }
}
