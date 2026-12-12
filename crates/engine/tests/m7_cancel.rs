//! M7ai：执行期的协作式取消。
//!
//! 取消语义与断线 / 杀进程一致（`doc/StateMachine.md`「失败与中断」）：已完成
//! 文件不回滚、当前文件不落盘但保留可续传前缀、跳过一致性校验、终局
//! `Cancelled`；严格方向租约必须在取消后释放，否则下一次同步会拿到 `StrictBusy`。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use localsync_engine::{CancelToken, PullProgress, SyncTerminal};
use localsync_proto::SyncMode;
use localsync_testkit::DualEngine;

/// 4 MiB + 17 字节：跨多个 1 MiB 帧，保证取消落在文件中间而不是首尾。
const BIG_FILE_BYTES: usize = 4 * 1024 * 1024 + 17;

/// 列出 `.localsync/tmp` 下全部临时文件（含子目录）。
fn temp_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.join(".localsync").join("tmp")];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

fn big_payload() -> Vec<u8> {
    (0..BIG_FILE_BYTES)
        .map(|index| (index % 251) as u8)
        .collect()
}

/// 取消落在文件中间：目标路径不得出现半文件，临时前缀长度等于已写入字节，
/// 下一轮续传并把整份内容补齐。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cancel_mid_file_keeps_resumable_prefix_and_releases_strict_lease() {
    let mut fixture = DualEngine::new("cancel-mid-file");
    fixture.connect().await;
    fixture.create_mapping(SyncMode::Strict);

    let payload = big_payload();
    fixture.a.root.write("big.bin", &payload);
    fixture.a.root.write("small.txt", b"small");

    let cancel = CancelToken::new();
    let progress_cancel = cancel.clone();
    let recorded = Arc::new(AtomicU64::new(0));
    let progress_recorded = Arc::clone(&recorded);
    let summary = fixture
        .sync_a_to_b_cancellable(SyncMode::Strict, &cancel, move |progress: &PullProgress| {
            if progress.received > 0 && progress.received < progress.total {
                progress_recorded.store(progress.received, Ordering::Relaxed);
                progress_cancel.cancel();
            }
        })
        .await
        .expect("取消是正常终局，不是错误");

    assert_eq!(summary.terminal, SyncTerminal::Cancelled);
    assert_eq!(summary.pulled_files, 0, "当前文件未完成，不计入已拉取");
    assert_eq!(summary.verify_diff, 0, "取消不做一致性校验");
    assert!(
        !fixture.b.root.exists("big.bin"),
        "取消后目标路径不得出现半文件"
    );

    let written = recorded.load(Ordering::Relaxed);
    assert!(written > 0, "取消应发生在至少写入一帧之后");
    assert!(written < BIG_FILE_BYTES as u64, "取消应发生在文件收完之前");
    let temps = temp_files(fixture.b.root.path());
    assert_eq!(temps.len(), 1, "只应保留当前文件的临时前缀");
    assert_eq!(
        fs::metadata(&temps[0]).unwrap().len(),
        written,
        "临时前缀长度必须等于取消时已写入的字节"
    );

    // 严格方向租约若泄漏，下面这次 prepare 会直接拿到 StrictBusy。
    let resumed = fixture
        .sync_a_to_b(SyncMode::Strict)
        .await
        .expect("取消后同一映射必须能重新同步");
    assert_eq!(resumed.terminal, SyncTerminal::Consistent);
    assert_eq!(resumed.pulled_files, 2);
    assert_eq!(resumed.resumed_files, 1, "续传前缀应被复用");
    assert_eq!(resumed.verify_diff, 0);
    assert_eq!(fixture.b.root.read("big.bin"), payload);
    assert_eq!(fixture.b.root.read("small.txt"), b"small");
    assert!(temp_files(fixture.b.root.path()).is_empty());
}

/// 取消落在最后一件收完之后、一致性校验之前：已完成内容照常落盘，但不校验。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cancel_after_last_file_keeps_content_but_skips_verify() {
    let mut fixture = DualEngine::new("cancel-after-file");
    fixture.connect().await;
    fixture.create_mapping(SyncMode::Loose);
    fixture.a.root.write("only.txt", b"complete");

    let cancel = CancelToken::new();
    let progress_cancel = cancel.clone();
    let summary = fixture
        .sync_a_to_b_cancellable(SyncMode::Loose, &cancel, move |progress: &PullProgress| {
            if progress.total > 0 && progress.received == progress.total {
                // 内容已经收完：本件按正常路径落盘，停止发生在下一次文件边界。
                progress_cancel.cancel();
            }
        })
        .await
        .expect("取消是正常终局，不是错误");

    assert_eq!(summary.terminal, SyncTerminal::Cancelled);
    assert_eq!(summary.pulled_files, 1);
    assert_eq!(summary.verify_diff, 0, "取消跳过一致性校验");
    assert_eq!(fixture.b.root.read("only.txt"), b"complete");
    assert!(
        temp_files(fixture.b.root.path()).is_empty(),
        "已收完的文件不得留下临时文件"
    );
}
