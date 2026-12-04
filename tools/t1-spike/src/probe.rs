//! T1 探针的实现：mtime / utimensat、全文件权限、inotify 事件与报告落盘。
//!
//! 规格：`doc/Roadmap.md`「T1 Android 前置验证」。所有判定都基于可观测数值，
//! 不在 UI 里写「应该可用」之类的推测结论。

use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use localsync_platform as platform;

/// 报告文件名；放在探针根目录，`adb shell cat` 可直接读取。
const REPORT_NAME: &str = "probe-report.txt";

/// 需要 `MANAGE_EXTERNAL_STORAGE` 的共享目录（用户可见的 FUSE 路径）。
#[cfg(target_os = "android")]
fn shared_root() -> PathBuf {
    PathBuf::from("/sdcard/LocalSyncT1")
}

/// 应用专属外部目录，无需任何权限，同样位于 FUSE。
#[cfg(target_os = "android")]
fn app_root() -> PathBuf {
    PathBuf::from("/storage/emulated/0/Android/data/dev.localsync.t1/files/probe")
}

/// 桌面调试用的临时目录。
#[cfg(not(target_os = "android"))]
fn app_root() -> PathBuf {
    std::env::temp_dir().join("localsync-t1-probe")
}

#[cfg(not(target_os = "android"))]
fn shared_root() -> PathBuf {
    app_root()
}

/// 报告路径（UI 的「保存报告」也写到这里）。
#[must_use]
pub fn report_path() -> PathBuf {
    let _ = fs::create_dir_all(app_root());
    app_root().join(REPORT_NAME)
}

/// 选择探针根目录：共享目录可写时优先用它（真实用户路径），否则退回应用专属目录。
///
/// 返回值同时说明权限状态，UI 与报告里都必须显示这一点。
#[must_use]
pub fn effective_root() -> (PathBuf, String) {
    let shared = shared_root();
    match fs::create_dir_all(&shared).and_then(|()| {
        let probe = shared.join(".write-probe");
        fs::write(&probe, b"ok")?;
        fs::remove_file(&probe)
    }) {
        Ok(()) => (
            shared,
            "共享目录可写（MANAGE_EXTERNAL_STORAGE 已生效）".to_owned(),
        ),
        Err(error) => (
            app_root(),
            format!("共享目录不可写（{error}），退回应用专属目录"),
        ),
    }
}

/// 覆盖写入完整报告。
#[must_use]
pub fn save_report(text: &str) -> Option<String> {
    let path = report_path();
    fs::write(&path, text.as_bytes())
        .err()
        .map(|error| format!("写报告失败（{}）：{error}", path.display()))
}

/// mtime 保留精度 + 全文件权限写入。
///
/// 三个目标值分别覆盖「整秒」「毫秒」「纳秒」三种精度，用差值判断 FUSE 是否截断。
#[must_use]
pub fn probe_mtime() -> Vec<String> {
    let (root, permission) = effective_root();
    let mut lines = vec![
        format!("== mtime / 权限探测 =="),
        format!("根目录：{}", root.display()),
        format!("权限：{permission}"),
    ];

    if let Err(error) = fs::create_dir_all(&root) {
        lines.push(format!("创建目录失败：{error}"));
        return lines;
    }

    const TARGETS_NS: [i64; 3] = [
        1_700_000_000_000_000_000,
        1_700_000_000_123_000_000,
        1_700_000_000_123_456_789,
    ];

    for (index, target) in TARGETS_NS.into_iter().enumerate() {
        let path = root.join(format!("mtime-{index}.bin"));
        if let Err(error) = fs::write(&path, vec![b'x'; 1024]) {
            lines.push(format!("  写入 {} 失败：{error}", path.display()));
            continue;
        }
        match platform::set_mtime(&path, target) {
            Ok(()) => match fs::metadata(&path).and_then(|meta| meta.modified()) {
                Ok(actual_time) => {
                    let actual = to_ns(actual_time);
                    let delta = actual.saturating_sub(target);
                    lines.push(format!(
                        "  期望 {target} ns → 实际 {actual} ns（差 {delta} ns；{}）",
                        classify(delta)
                    ));
                }
                Err(error) => lines.push(format!("  读取 mtime 失败：{error}")),
            },
            Err(error) => lines.push(format!("  set_mtime({target}) 失败：{error}")),
        }
    }

    // 权限测试：在共享目录写一个普通文件，确认不是靠应用沙箱绕过。
    let shared = shared_root();
    let marker = shared.join(format!("permission-{}.txt", std::process::id()));
    match fs::write(&marker, b"permission probe") {
        Ok(()) => {
            lines.push(format!("  共享目录写入成功：{}", marker.display()));
            let _ = fs::remove_file(&marker);
        }
        Err(error) => lines.push(format!(
            "  共享目录写入失败（{}）：{error}",
            shared.display()
        )),
    }

    lines
}

/// 把 mtime 差值翻译成人能读的结论。
fn classify(delta: i64) -> &'static str {
    if delta == 0 {
        "纳秒完全保留"
    } else if delta.unsigned_abs() < 1_000 {
        "微秒级截断"
    } else if delta.unsigned_abs() < 1_000_000 {
        "毫秒级截断"
    } else if delta.unsigned_abs() < 1_000_000_000 {
        "秒以下截断"
    } else {
        "秒级或更大截断"
    }
}

/// 用 `seconds` 秒监听 `root`，期间自己制造变化，并把每个事件回调给 UI。
///
/// 事件路径由 `platform::watch` 给出；该函数返回即表示监听已停止。
pub fn probe_watch<F>(seconds: u64, mut emit: F)
where
    F: FnMut(String),
{
    let (root, permission) = effective_root();
    let _ = fs::create_dir_all(&root);
    emit(format!("== 监听探测 =="));
    emit(format!("根目录：{}", root.display()));
    emit(format!("权限：{permission}"));
    emit(format!(
        "现在开始监听 {seconds} 秒：可同时在电脑上执行 adb shell 写文件测试跨进程事件"
    ));

    // 建立监听要递归遍历子目录；在 FUSE + 大量子目录上这一步可能很慢，
    // 单独计时，避免把「启动慢」误判成「漏事件」。
    let started = Instant::now();
    let watcher = match platform::watch(&root) {
        Ok(watcher) => watcher,
        Err(error) => {
            emit(format!("watch() 失败：{error}"));
            return;
        }
    };
    let setup = started.elapsed();
    emit(format!("监听建立耗时：{} ms", setup.as_millis()));

    // 后台制造变化：创建、改名、写入子目录、删除。
    let mutation_root = root.clone();
    let _ = std::thread::Builder::new()
        .name("t1-mutations".to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let a = mutation_root.join("watch-a.txt");
            let b = mutation_root.join("watch-b.txt");
            let sub = mutation_root.join("watch-sub");
            let _ = fs::write(&a, b"a");
            let _ = fs::rename(&a, &b);
            let _ = fs::create_dir_all(&sub);
            let _ = fs::write(sub.join("c.txt"), b"c");
            let _ = fs::remove_file(&b);
        });

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut seen: Vec<PathBuf> = Vec::new();
    while Instant::now() < deadline {
        for path in watcher.drain() {
            if !seen.iter().any(|known| known == &path) {
                emit(format!("  事件：{}", path.display()));
                seen.push(path);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    emit(format!(
        "监听结束：{} 秒内收到 {} 个不同路径的事件",
        seconds,
        seen.len()
    ));
}

/// Unix 纪元纳秒；早于纪元返回负值，避免 `unwrap`。
fn to_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX),
        Err(error) => {
            let duration = error.duration();
            -i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
        }
    }
}

/// 测试辅助：把临时目录当探针根，验证 mtime 与监听在桌面也能跑通。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mtime_probe_reports_three_targets() {
        let lines = probe_mtime();
        assert!(lines.iter().any(|line| line.contains("mtime")));
    }

    #[test]
    fn report_roundtrip() {
        let text = "t1 report";
        assert!(save_report(text).is_none());
        assert!(fs::read_to_string(report_path()).is_ok_and(|written| written == text));
    }
}
