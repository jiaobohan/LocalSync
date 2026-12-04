//! 探针窗口：把 [`crate::probe`] 的结果实时显示在界面上，并把完整日志覆盖写入报告。
//!
//! 远程验证友好：启动即自动跑 mtime 探测；IME 每输入一个字符就落盘一次，
//! 因此只要在手机上打字，电脑侧 `adb shell cat` 就能取到结果，不必点按钮。

use slint::ComponentHandle as _;

slint::include_modules!();

/// 创建并运行探针窗口；阻塞到窗口关闭。
pub fn run() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;

    spawn_mtime(ui.as_weak());

    let weak = ui.as_weak();
    ui.on_probe_mtime(move || spawn_mtime(weak.clone()));

    let weak = ui.as_weak();
    ui.on_probe_watch(move || {
        let weak = weak.clone();
        let _ = std::thread::Builder::new()
            .name("t1-watch".to_owned())
            .spawn(move || {
                let mut emit = |line: String| push(&weak, &line);
                crate::probe::probe_watch(10, &mut emit);
            });
    });

    let weak = ui.as_weak();
    ui.on_save_report(move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let text = with_ime(ui.get_log_text().to_string(), &ui.get_ime_text());
        match crate::probe::save_report(&text) {
            Some(error) => push(&weak, &error),
            None => push(
                &weak,
                &format!("报告已保存：{}", crate::probe::report_path().display()),
            ),
        }
    });

    let weak = ui.as_weak();
    ui.on_ime_changed(move |text| {
        if let Some(ui) = weak.upgrade() {
            let full = with_ime(ui.get_log_text().to_string(), &text);
            let _ = crate::probe::save_report(&full);
        }
    });

    ui.run()
}

/// 启动一次 mtime 探测（后台线程，不阻塞 UI）。
fn spawn_mtime(weak: slint::Weak<AppWindow>) {
    let _ = std::thread::Builder::new()
        .name("t1-mtime".to_owned())
        .spawn(move || {
            for line in crate::probe::probe_mtime() {
                push(&weak, &line);
            }
        });
}

/// 把一行追加到界面日志，并把完整文本覆盖写入报告文件。
fn push(weak: &slint::Weak<AppWindow>, line: &str) {
    let weak = weak.clone();
    let line = line.to_owned();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let mut text = ui.get_log_text().to_string();
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line);
            ui.set_log_text(text.clone().into());
            let full = with_ime(text, &ui.get_ime_text());
            let _ = crate::probe::save_report(&full);
        }
    });
}

/// 报告末尾带上 IME 输入内容。
fn with_ime(mut log: String, ime: &str) -> String {
    log.push_str("\nIME 输入内容：");
    log.push_str(ime);
    log
}
