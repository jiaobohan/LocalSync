//! 传输吞吐基准（手动执行，不进默认门禁）。
//!
//! 规格：`doc/Dev.md` 第三节的命令、`doc/Roadmap.md` 的性能基线节。
//!
//! 走真实 QUIC 回环 + 真实文件系统，覆盖两条压力路径：
//!
//! - 单大文件：受 QUIC 流控窗口 / MTU / 拥塞控制限制；
//! - 大量小文件：受每文件控制往返、落盘 fsync 与元数据 syscall 限制。
//!
//! 数值只用于同机前后对比（`git stash` 前后各跑一次），不作跨机承诺；
//! 断言只检查内容正确性，不设速度下限，避免慢机器 / 机械盘误报。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    fs,
    io::Write as _,
    path::Path,
    time::{Duration, Instant},
};

use localsync_proto::SyncMode;
use localsync_testkit::DualEngine;

const MIB: f64 = 1024.0 * 1024.0;

fn report(label: &str, bytes: u64, files: usize, elapsed: Duration) {
    let secs = elapsed.as_secs_f64();
    let safe = secs.max(f64::MIN_POSITIVE);
    println!(
        "{label}: {:.1} MiB / {files} 文件 / {secs:.3} s → {:.1} MiB/s，{:.0} 文件/s",
        bytes as f64 / MIB,
        bytes as f64 / MIB / safe,
        files as f64 / safe,
    );
}

/// 按 1 MiB 块流式写入，避免为基准文件准备整块内存。
fn write_filled(path: &Path, size: u64) {
    let chunk = vec![0x5a_u8; 1024 * 1024];
    let mut file = fs::File::create(path).unwrap();
    let mut written = 0_u64;
    while written < size {
        let want = usize::try_from((size - written).min(chunk.len() as u64)).unwrap();
        file.write_all(&chunk[..want]).unwrap();
        written = written.saturating_add(want as u64);
    }
    file.sync_all().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "吞吐基准，手动执行：cargo test -p localsync-engine --test perf_transfer --offline -- --ignored --nocapture"]
async fn perf_single_large_file() {
    const SIZE: u64 = 192 * 1024 * 1024;

    let mut fixture = DualEngine::new("perf-large");
    fixture.connect().await;
    fixture.create_mapping(SyncMode::Loose);
    write_filled(&fixture.a.root.path().join("large.bin"), SIZE);

    let started = Instant::now();
    let summary = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    let elapsed = started.elapsed();

    assert_eq!(summary.pulled_files, 1);
    assert_eq!(summary.verify_diff, 0);
    let target = fixture.b.root.path().join("large.bin");
    assert_eq!(fs::metadata(&target).unwrap().len(), SIZE);
    report("单大文件（含扫描与校验）", summary.pulled_bytes, 1, elapsed);

    let started = Instant::now();
    let idle = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(idle.pulled_files, 0);
    println!(
        "第二轮零变更（扫描 + 取清单 + 校验）：{:.3} s",
        started.elapsed().as_secs_f64()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "吞吐基准，手动执行：cargo test -p localsync-engine --test perf_transfer --offline -- --ignored --nocapture"]
async fn perf_many_small_files() {
    const FILES: usize = 2000;
    const FILE_SIZE: usize = 32 * 1024;

    let mut fixture = DualEngine::new("perf-small");
    fixture.connect().await;
    fixture.create_mapping(SyncMode::Loose);
    let payload = vec![0x5a_u8; FILE_SIZE];
    for index in 0..FILES {
        let relative = format!("dir{:02}/file-{index:04}.bin", index % 20);
        fixture.a.root.write(&relative, &payload);
    }

    let started = Instant::now();
    let summary = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    let elapsed = started.elapsed();

    assert_eq!(summary.pulled_files, u64::try_from(FILES).unwrap());
    assert_eq!(summary.verify_diff, 0);
    let bytes = u64::try_from(FILES * FILE_SIZE).unwrap();
    assert_eq!(summary.pulled_bytes, bytes);
    report("小文件（含扫描与校验）", bytes, FILES, elapsed);

    let started = Instant::now();
    let idle = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(idle.pulled_files, 0);
    println!(
        "第二轮零变更（扫描 + 取清单 + 校验）：{:.3} s",
        started.elapsed().as_secs_f64()
    );
}
