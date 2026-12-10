//! M5 请求流水线：预取窗口、栅栏与失败后的会话恢复。
//!
//! 规格：`doc/Protocol.md` 第二节 `PIPELINED_TRANSFER`、第六节「流水线拉取」；
//! `doc/Design.md`「传输与执行」。全部走真实 QUIC 回环。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use localsync_engine::{EngineError, HookPoint, SyncTerminal};
use localsync_proto::SyncMode;
use localsync_testkit::{Capabilities, DualEngine, FaultScript};

fn without_pipeline() -> Capabilities {
    Capabilities::STREAMING_MANIFEST
        .union(Capabilities::MANIFEST_SKIP)
        .union(Capabilities::RESUME_OFFSET)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pipelined_pull_prefetches_ahead_of_the_current_file() {
    let mut fixture = DualEngine::new("pipeline");
    fixture.connect().await;
    fixture.create_mapping(SyncMode::Loose);

    for index in 0..6 {
        fixture.a.root.write(&format!("f{index}.bin"), b"payload");
    }

    let summary = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(summary.pulled_files, 6);
    assert_eq!(summary.verify_diff, 0);
    // 窗口深度 4：本轮至少一次同时在途 4 个请求，而不是逐文件往返。
    assert_eq!(
        fixture.b.engine.pipeline_watermark(),
        4,
        "协商了 PIPELINED_TRANSFER 就必须把窗口填满"
    );

    for index in 0..6 {
        assert_eq!(fixture.b.root.read(&format!("f{index}.bin")), b"payload");
    }

    // 第二轮零变更，且不再发起任何请求。
    let idle = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(idle.pulled_files, 0);
    assert_eq!(fixture.b.engine.pipeline_watermark(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pull_without_pipelined_capability_stays_one_request_at_a_time() {
    let mut fixture = DualEngine::with_capabilities("no-pipeline", without_pipeline());
    fixture.connect().await;
    fixture.create_mapping(SyncMode::Loose);

    for index in 0..4 {
        fixture.a.root.write(&format!("f{index}.bin"), b"payload");
    }
    let summary = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(summary.pulled_files, 4);
    assert_eq!(summary.verify_diff, 0);
    // 没有能力位就不预取：水位最多是「当前项自己」这一条请求。
    assert_eq!(fixture.b.engine.pipeline_watermark(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_round_failure_drains_prefetch_and_keeps_session_usable() {
    let mut fixture = DualEngine::new("pipeline-drain");
    fixture.connect().await;
    fixture.create_mapping(SyncMode::Loose);
    for index in 0..5 {
        fixture.a.root.write(&format!("f{index}.bin"), b"x");
    }

    // 第一件在原子替换前失败：此时后续 3 件的请求已经发出（窗口深度 4）。
    let script = FaultScript::shared().fail_once(HookPoint::FileBeforeFinalize);
    fixture.b.engine.set_hooks(script.clone());
    let error = fixture
        .sync_a_to_b(SyncMode::Loose)
        .await
        .expect_err("注入点必须让本轮失败");
    assert!(matches!(error, EngineError::Hook(_)), "{error:?}");
    assert_eq!(script.failures(), 1);

    // 清空预取后会话必须仍可继续使用：不重连直接再跑一轮，全部文件到位。
    let summary = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert_eq!(summary.verify_diff, 0);
    assert_eq!(summary.pulled_files, 5);
    for index in 0..5 {
        assert_eq!(fixture.b.root.read(&format!("f{index}.bin")), b"x");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_file_acts_as_a_fence_for_the_prefetch_window() {
    let mut fixture = DualEngine::new("pipeline-fence");
    fixture.connect().await;
    let mapping = fixture.create_mapping(SyncMode::Loose);

    for index in 0..4 {
        fixture
            .a
            .root
            .write(&format!("f{index}.bin"), &vec![index as u8; 4096]);
    }
    // 先制造一个可续传的临时文件：该路径必须走现场请求（栅栏），
    // 否则续传失配后的整文件重试会打乱 FileOpen / FileAccept 的顺序。
    let temp_dir = fixture
        .b
        .root
        .path()
        .join(".localsync")
        .join("tmp")
        .join(mapping.to_hex());
    std::fs::create_dir_all(&temp_dir).unwrap();
    let path = localsync_proto::PathBytes::from_utf8("f1.bin").unwrap();
    let temp_name = format!(
        "{}{}",
        blake3::hash(path.as_bytes()).to_hex(),
        localsync_fs::TEMP_SUFFIX
    );
    std::fs::write(temp_dir.join(temp_name), vec![1_u8; 1024]).unwrap();

    let summary = fixture.sync_a_to_b(SyncMode::Loose).await.unwrap();
    assert_eq!(summary.pulled_files, 4);
    assert_eq!(summary.resumed_files, 1);
    assert_eq!(summary.verify_diff, 0);
    for index in 0..4 {
        assert_eq!(
            fixture.b.root.read(&format!("f{index}.bin")),
            vec![index as u8; 4096]
        );
    }
}
