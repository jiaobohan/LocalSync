//! T2 崩溃注入：在持久化边界制造失败，验证重跑能自行收敛。
//!
//! 注入点语义见 `doc/Testing.md`「崩溃注入点」。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use localsync_proto::SyncMode;
use localsync_testkit::{DualEngine, FaultScript, HookPoint};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_before_file_finalize_keeps_temp_and_resumes() {
    let mut fixture = DualEngine::new("crash-finalize");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);

    let contents = vec![0x5a_u8; 3 * 1024 * 1024 + 77];
    fixture.a.root.write("large.bin", &contents);

    let script = FaultScript::shared().fail_once(HookPoint::FileBeforeFinalize);
    fixture.b.engine.set_hooks(script.clone());

    let error = fixture
        .sync_a_to_b(SyncMode::Loose)
        .await
        .expect_err("第一次同步应在原子替换前失败");
    assert!(matches!(error, localsync_engine::EngineError::Hook(_)));
    assert_eq!(script.failures(), 1);
    assert!(!fixture.b.root.exists("large.bin"), "目标不得出现半文件");
    assert!(
        temp_bytes(&fixture.b.root) > 0,
        "失败后应保留临时文件供续传"
    );

    fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(fixture.b.root.read("large.bin"), contents);
    assert_eq!(fixture.b.engine.baselines(mapping).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_after_file_replace_repairs_baseline_on_retry() {
    let mut fixture = DualEngine::new("crash-baseline");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);
    fixture.a.root.write("note.txt", b"hello");

    let script = FaultScript::shared().fail_once(HookPoint::FileAfterReplace);
    fixture.b.engine.set_hooks(script.clone());

    let error = fixture
        .sync_a_to_b(SyncMode::Loose)
        .await
        .expect_err("第一次同步应在写基线前失败");
    assert!(matches!(error, localsync_engine::EngineError::Hook(_)));
    assert_eq!(fixture.b.root.read("note.txt"), b"hello");
    assert!(
        fixture.b.engine.baselines(mapping).unwrap().is_empty(),
        "崩溃点之后基线尚未写入"
    );

    // 第二轮看到内容一致，走 Skip 补写基线。
    fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(fixture.b.engine.baselines(mapping).unwrap().len(), 1);

    let idle = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(idle.pulled_files, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_after_scan_generation_does_not_advance_twice() {
    let mut fixture = DualEngine::new("crash-generation");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);
    fixture.a.root.write("doc.txt", b"content");

    let script = FaultScript::shared().fail_once(HookPoint::ScanBeforePublish);
    fixture.a.engine.set_hooks(script.clone());

    fixture.a.engine.refresh_local(mapping).unwrap_err();
    let after_crash = fixture.a.engine.mapping(mapping).unwrap().unwrap();
    assert_eq!(script.hit_count(HookPoint::ScanBeforePublish), 1);

    let recovered = fixture.a.engine.refresh_local(mapping).unwrap();
    assert_eq!(recovered.generation, after_crash.generation);
    let err = fixture.a.engine.local_snapshot(mapping);
    assert!(err.is_some(), "重跑后快照应已发布");
}

fn temp_bytes(root: &localsync_testkit::TempDir) -> u64 {
    let dir = root.path().join(".localsync").join("tmp");
    walk_bytes(&dir)
}

fn walk_bytes(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let metadata = entry.metadata().expect("读取元数据");
            if metadata.is_dir() {
                walk_bytes(&entry.path())
            } else {
                metadata.len()
            }
        })
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_before_hash_cache_write_recomputes_on_retry() {
    let mut fixture = DualEngine::new("crash-hash");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);
    fixture.a.root.write("hash.txt", b"content");

    let script = FaultScript::shared().fail_once(HookPoint::ScanBeforeHashPersist);
    fixture.a.engine.set_hooks(script.clone());
    fixture.a.engine.refresh_local(mapping).unwrap_err();
    assert_eq!(script.failures(), 1);

    let directory = fixture
        .a
        .engine
        .mapping(mapping)
        .unwrap()
        .unwrap()
        .local_directory_id
        .unwrap();
    let key = localsync_proto::PathBytes::from_utf8("hash.txt")
        .unwrap()
        .key(localsync_platform::path_style());
    assert!(
        fixture
            .a
            .engine
            .store()
            .hash_cache_get(directory, key.as_bytes())
            .unwrap()
            .is_none(),
        "注入点之前不得写缓存"
    );

    fixture.a.engine.refresh_local(mapping).unwrap();
    assert!(
        fixture
            .a
            .engine
            .store()
            .hash_cache_get(directory, key.as_bytes())
            .unwrap()
            .is_some(),
        "重跑必须写回哈希缓存"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_before_generation_reuses_cache_and_advances_once() {
    let mut fixture = DualEngine::new("crash-generation-2");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);
    fixture.a.root.write("gen.txt", b"content");

    let script = FaultScript::shared().fail_once(HookPoint::ScanBeforeGeneration);
    let before = fixture.a.engine.mapping(mapping).unwrap().unwrap();
    fixture.a.engine.set_hooks(script.clone());
    fixture.a.engine.refresh_local(mapping).unwrap_err();

    let after_crash = fixture.a.engine.mapping(mapping).unwrap().unwrap();
    assert_eq!(after_crash.generation, before.generation);
    assert_eq!(after_crash.manifest_digest, before.manifest_digest);
    let snapshot = fixture
        .a
        .engine
        .local_snapshot(mapping)
        .expect("旧快照仍在");
    assert_eq!(
        snapshot.generation, before.generation,
        "代数落库失败时快照不得推进"
    );

    let recovered = fixture.a.engine.refresh_local(mapping).unwrap();
    assert_eq!(recovered.generation, before.generation + 1);
    assert_eq!(script.failures(), 1);
    assert_eq!(script.hit_count(HookPoint::ScanBeforeGeneration), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_before_peer_manifest_store_refetches_on_retry() {
    let mut fixture = DualEngine::new("crash-manifest-store");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);
    fixture.a.root.write("store.txt", b"payload");

    let before = fixture.b.engine.mapping(mapping).unwrap().unwrap();
    let script = FaultScript::shared().fail_once(HookPoint::ManifestBeforeStore);
    fixture.b.engine.set_hooks(script.clone());
    let error = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap_err();
    assert!(matches!(error, localsync_engine::EngineError::Hook(_)));
    let after = fixture.b.engine.mapping(mapping).unwrap().unwrap();
    assert_eq!(after.peer_generation, before.peer_generation);
    assert_eq!(after.peer_digest, before.peer_digest);
    assert!(!fixture.b.root.exists("store.txt"));

    fixture
        .b
        .engine
        .set_hooks(std::sync::Arc::new(localsync_engine::NoHooks));
    fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(fixture.b.root.read("store.txt"), b"payload");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_before_manifest_chunk_or_end_retries_full_exchange() {
    for point in [HookPoint::ManifestBeforeChunk, HookPoint::ManifestBeforeEnd] {
        let mut fixture = DualEngine::new("crash-manifest-wire");
        fixture.connect().await;
        fixture.create_mapping(SyncMode::Loose);
        fixture.a.root.write("chunk.txt", b"payload");

        let script = FaultScript::shared().fail_once(point);
        fixture.a.engine.set_hooks(script.clone());
        let result = fixture.sync_a_to_b(SyncMode::Loose).await;
        assert!(result.is_err(), "{point} 必须中止清单发送");
        assert_eq!(script.failures(), 1);
        assert!(!fixture.b.root.exists("chunk.txt"));

        fixture
            .a
            .engine
            .set_hooks(std::sync::Arc::new(localsync_engine::NoHooks));
        fixture.connect().await;
        fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
        assert_eq!(fixture.b.root.read("chunk.txt"), b"payload");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_before_verify_repairs_on_next_sync() {
    let mut fixture = DualEngine::new("crash-verify");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);
    fixture.a.root.write("verify.txt", b"payload");

    let script = FaultScript::shared().fail_once(HookPoint::SyncBeforeVerify);
    fixture.b.engine.set_hooks(script.clone());
    let error = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap_err();
    assert!(matches!(error, localsync_engine::EngineError::Hook(_)));
    assert_eq!(fixture.b.root.read("verify.txt"), b"payload");

    fixture
        .b
        .engine
        .set_hooks(std::sync::Arc::new(localsync_engine::NoHooks));
    let summary = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(summary.verify_diff, 0);
    assert_eq!(summary.pulled_files, 0);
    assert_eq!(fixture.b.engine.baselines(mapping).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_after_trash_move_is_recovered_from_disk_metadata() {
    let mut fixture = DualEngine::new("crash-trash");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Strict);
    fixture.b.root.write("stale.txt", b"must-keep");

    let script = FaultScript::shared().fail_once(HookPoint::TrashAfterMove);
    fixture.b.engine.set_hooks(script.clone());
    let error = fixture
        .sync_a_to_b(SyncMode::Strict)
        .await
        .expect_err("回收站索引前应中止");
    assert!(matches!(error, localsync_engine::EngineError::Hook(_)));
    assert!(!fixture.b.root.exists("stale.txt"));
    assert!(
        fixture
            .b
            .engine
            .store()
            .trash_entries(mapping, false)
            .unwrap()
            .is_empty(),
        "崩溃点之前索引为空"
    );

    // 下一轮执行开头从磁盘元数据补记索引；文件仍在回收站，可撤销。
    fixture
        .b
        .engine
        .set_hooks(std::sync::Arc::new(localsync_engine::NoHooks));
    fixture.sync_a_to_b(SyncMode::Strict).await.unwrap();
    let entries = fixture
        .b
        .engine
        .store()
        .trash_entries(mapping, false)
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].original_path.is_empty());
    assert!(entries[0].hash.is_none());

    let now = fixture.b.engine.now_ms();
    localsync_engine::restore_trash(fixture.b.engine.store_mut(), entries[0].trash_id, now)
        .unwrap();
    assert_eq!(fixture.b.root.read("stale.txt"), b"must-keep");
}
