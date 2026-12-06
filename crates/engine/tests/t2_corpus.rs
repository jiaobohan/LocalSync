//! T2 恶意清单语义语料：结构合法但内容有害的清单必须被引擎护栏拒绝。
//!
//! 双引擎夹具 + 脚本化服务端：服务端不发真实文件，只按语料回清单。
//! 线缆级结构非法输入在 `crates/proto/tests/t2_wire_fuzz.rs` 覆盖。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;

use localsync_engine::{DeletePreview, EngineError, PullProgress};
use localsync_proto::{ManifestOpen, Msg};
use localsync_testkit::{DualEngine, corpus};
use localsync_transport::Session;

/// 脚本化服务端：每收到一次 `ManifestOpen` 就回下一份语料，回够 `max` 次后退出。
async fn answer_manifest_requests(session: &Session, flows: Vec<Vec<Msg>>, max: usize) -> usize {
    let mut served = 0;
    while served < max {
        match session.recv_message().await {
            Ok(Msg::ManifestOpen(ManifestOpen { .. })) => {
                let flow = &flows[served.min(flows.len() - 1)];
                for message in flow {
                    if session.send_message(message).await.is_err() {
                        return served;
                    }
                }
                served += 1;
            }
            Ok(Msg::Bye(_)) | Err(_) => break,
            Ok(_) => {}
        }
    }
    served
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_manifests_fail_without_changing_peer_state() {
    let mut fixture = DualEngine::new("corpus-fetch");
    fixture.connect().await;
    let mapping = fixture.create_mapping(localsync_proto::SyncMode::Loose);
    let cases = corpus::fetch_reject_cases(mapping);
    assert!(cases.len() >= 5);

    for case in cases {
        let server_session = fixture.a.session.clone().unwrap();
        let client_session = fixture.b.session.clone().unwrap();
        let before = fixture
            .b
            .engine
            .mapping(mapping)
            .unwrap()
            .unwrap()
            .peer_digest;

        let server = answer_manifest_requests(&server_session, vec![case.messages], 1);
        let client = fixture
            .b
            .engine
            .fetch_manifest_with_entries(&client_session, mapping);
        let (served, result) = tokio::join!(server, client);

        assert_eq!(served, 1, "用例 {} 未收到清单请求", case.name);
        let error = result.expect_err(case.name);
        assert!(
            matches!(
                error,
                EngineError::ManifestInconsistent { .. } | EngineError::Protocol(_)
            ),
            "用例 {} 应整轮作废，实际 {error:?}",
            case.name
        );
        assert_eq!(
            fixture
                .b
                .engine
                .mapping(mapping)
                .unwrap()
                .unwrap()
                .peer_digest,
            before,
            "用例 {} 失败后不得更新对端清单摘要",
            case.name
        );
    }

    fixture.close_sessions().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reserved_prefix_is_rejected_before_any_write() {
    let mut fixture = DualEngine::new("corpus-reserved");
    fixture.connect().await;
    let mapping = fixture.create_mapping(localsync_proto::SyncMode::Loose);
    let case = corpus::semantic_cases(mapping)
        .into_iter()
        .find(|case| case.name == "reserved-localsync-prefix")
        .unwrap();

    let server_session = fixture.a.session.clone().unwrap();
    let client_session = fixture.b.session.clone().unwrap();
    let server = answer_manifest_requests(&server_session, vec![case.messages], 1);
    let choices: HashMap<localsync_proto::PathKey, localsync_diff::ConflictChoice> = HashMap::new();
    let mut confirm = |_preview: &DeletePreview| true;
    let mut progress = |_update: PullProgress| {};
    let client = fixture.b.engine.sync_mapping(
        &client_session,
        mapping,
        localsync_proto::SyncMode::Loose,
        &choices,
        None,
        None,
        &mut confirm,
        &mut progress,
    );
    let (served, result) = tokio::join!(server, client);
    assert_eq!(served, 1);

    let error = result.expect_err("保留前缀不得写入");
    assert!(
        matches!(
            error,
            EngineError::Fs(localsync_fs::FsError::PathRejected { .. })
        ),
        "保留前缀应被路径护栏拒绝，实际 {error:?}"
    );
    assert!(!fixture.b.root.exists(".localsync/evil.txt"));
    fixture.close_sessions().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn case_fold_collision_is_never_written_on_insensitive_platforms() {
    if localsync_platform::path_style() != localsync_proto::PathStyle::Insensitive {
        return;
    }

    let mut fixture = DualEngine::new("corpus-collision");
    fixture.connect().await;
    let mapping = fixture.create_mapping(localsync_proto::SyncMode::Loose);
    let case = corpus::semantic_cases(mapping)
        .into_iter()
        .find(|case| case.name == "case-fold-collision")
        .unwrap();

    let server_session = fixture.a.session.clone().unwrap();
    let client_session = fixture.b.session.clone().unwrap();
    let server = answer_manifest_requests(&server_session, vec![case.messages], 2);
    let choices: HashMap<localsync_proto::PathKey, localsync_diff::ConflictChoice> = HashMap::new();
    let mut confirm = |_preview: &DeletePreview| true;
    let mut progress = |_update: PullProgress| {};
    let client = fixture.b.engine.sync_mapping(
        &client_session,
        mapping,
        localsync_proto::SyncMode::Loose,
        &choices,
        None,
        None,
        &mut confirm,
        &mut progress,
    );
    let (served, result) = tokio::join!(server, client);
    assert_eq!(served, 2, "预演与校验各取一次清单");

    let summary = result.expect("碰撞应跳过而不是整轮失败");
    assert_eq!(summary.collisions, 1);
    assert!(!fixture.b.root.exists("A.txt"));
    assert!(!fixture.b.root.exists("a.txt"));
    fixture.close_sessions().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn windows_reserved_names_are_rejected_before_write() {
    if !localsync_platform::requires_windows_compat() {
        return;
    }

    let mut fixture = DualEngine::new("corpus-windows-name");
    fixture.connect().await;
    let mapping = fixture.create_mapping(localsync_proto::SyncMode::Loose);
    let case = corpus::semantic_cases(mapping)
        .into_iter()
        .find(|case| case.name == "windows-reserved-name")
        .unwrap();

    let server_session = fixture.a.session.clone().unwrap();
    let client_session = fixture.b.session.clone().unwrap();
    let server = answer_manifest_requests(&server_session, vec![case.messages], 1);
    let choices: HashMap<localsync_proto::PathKey, localsync_diff::ConflictChoice> = HashMap::new();
    let mut confirm = |_preview: &DeletePreview| true;
    let mut progress = |_update: PullProgress| {};
    let client = fixture.b.engine.sync_mapping(
        &client_session,
        mapping,
        localsync_proto::SyncMode::Loose,
        &choices,
        None,
        None,
        &mut confirm,
        &mut progress,
    );
    let (served, result) = tokio::join!(server, client);
    assert_eq!(served, 1);
    let error = result.expect_err("Windows 保留名不得写入");
    assert!(
        matches!(
            error,
            EngineError::Fs(localsync_fs::FsError::PathRejected { .. })
        ),
        "实际 {error:?}"
    );
    assert!(!fixture.b.root.exists("CON.txt"));
    fixture.close_sessions().await;
}
