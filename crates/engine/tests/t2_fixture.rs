//! T2 双引擎夹具冒烟测试。
//!
//! 验证夹具本身：真实 QUIC 回环、映射对账 / 接受、可控时钟、严格 / 宽松同步。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;

use localsync_proto::SyncMode;
use localsync_testkit::{DualEngine, HookPoint, TempDir};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fixture_connects_maps_and_syncs_strictly() {
    let mut fixture = DualEngine::new("smoke-strict");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Strict);

    fixture.a.root.write("docs/a.txt", b"alpha");
    fixture
        .a
        .root
        .write("docs/nested/b.bin", &[0x00, 0xff, 0x7f]);

    let summary = fixture.sync_a_to_b(SyncMode::Strict).await.unwrap();
    assert_eq!(summary.pulled_files, 2);
    assert_eq!(summary.deleted_files, 0);
    assert_eq!(fixture.b.root.read("docs/a.txt"), b"alpha");
    assert_eq!(
        fixture.b.root.read("docs/nested/b.bin"),
        &[0x00, 0xff, 0x7f]
    );

    // 夹具时钟固定：时间戳可复现，不依赖机器时间。
    let record = fixture.a.engine.mapping(mapping).unwrap().unwrap();
    assert_eq!(record.created_at, fixture.a.clock.now_ms());
    assert_eq!(fixture.a.clock.now_ms(), fixture.b.clock.now_ms());

    // 第二轮零动作。
    let idle = fixture.sync_a_to_b(SyncMode::Strict).await.unwrap();
    assert_eq!(idle.pulled_files, 0);
    assert_eq!(idle.deleted_files, 0);
    assert_eq!(idle.verify_diff, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fixture_loose_keeps_local_and_records_reverse_sync() {
    let mut fixture = DualEngine::new("smoke-loose");
    fixture.connect().await;
    fixture.create_mapping(SyncMode::Loose);

    fixture.a.root.write("shared.txt", b"from-a");
    fixture.b.root.write("local-only.txt", b"keep-me");

    fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(fixture.b.root.read("shared.txt"), b"from-a");
    assert_eq!(fixture.b.root.read("local-only.txt"), b"keep-me");

    // 反向同步：B 独有文件成为 A 的源端条目，宽松模式补齐而不删除。
    fixture.b.root.write("from-b.txt", b"b");
    fixture.sync_b_to_a(SyncMode::Loose).await.unwrap();
    assert_eq!(fixture.a.root.read("from-b.txt"), b"b");
    assert_eq!(fixture.a.root.read("shared.txt"), b"from-a");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_local_root_switches_the_target_directory() {
    let mut fixture = DualEngine::new("change-root");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);
    fixture.a.root.write("keep.txt", b"alpha");
    fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    let old_root = fixture.b.root.path().to_path_buf();

    // 换到新目录：旧目录文件原样保留，新目录从空基线开始。
    let new_root = TempDir::new("change-root-target");
    new_root.write("local.txt", b"keep");
    fixture
        .b
        .engine
        .change_mapping_root(mapping, new_root.encoded())
        .unwrap();
    assert!(old_root.join("keep.txt").exists());
    assert!(!new_root.path().join("keep.txt").exists());
    let record = fixture.b.engine.mapping(mapping).unwrap().unwrap();
    assert_eq!(record.local_root, new_root.encoded());
    assert_eq!(record.generation, 0);
    assert!(record.manifest_digest.is_none());

    fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(
        fs::read(new_root.path().join("keep.txt")).unwrap(),
        b"alpha"
    );
    assert_eq!(
        fs::read(new_root.path().join("local.txt")).unwrap(),
        b"keep"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fault_script_records_injection_points() {
    let script = localsync_testkit::FaultScript::shared().fail_once(HookPoint::ScanBeforePublish);
    let mut fixture = DualEngine::new("fault-smoke");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);
    fixture.a.engine.set_hooks(script.clone());

    let error = fixture.a.engine.refresh_local(mapping).unwrap_err();
    assert!(matches!(error, localsync_engine::EngineError::Hook(_)));
    assert_eq!(script.hit_count(HookPoint::ScanBeforePublish), 1);
    assert_eq!(script.failures(), 1);

    // 故障已被消费，重跑成功；代数不因崩溃重复推进。
    let first = fixture.a.engine.refresh_local(mapping).unwrap();
    let second = fixture.a.engine.refresh_local(mapping).unwrap();
    assert_eq!(first.generation, second.generation);
}
