//! M3 回环集成：映射对账与清单流式交换。
//!
//! 全部走 127.0.0.1 的真实 QUIC；清单来源是夹具，不依赖真实目录扫描。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{net::SocketAddr, sync::Arc, time::Duration};

use localsync_engine::{
    Engine, FixtureManifestSource, ManifestOutcome, ManifestSource as _, NoManifestSource,
};
use localsync_identity::Identity;
use localsync_proto::{
    Bye, ByeReason, Capabilities, ChunkLimits, DeviceId, ManifestBegin, ManifestChunk,
    ManifestChunker, ManifestEnd, MappingId, MappingsChanged, MappingsListing, Msg, PeerName,
    SyncMode,
};
use localsync_store::{NewDevice, Store, TrustState};
use localsync_transport::{PeerEndpoint, Session};

fn capabilities() -> Capabilities {
    Capabilities::STREAMING_MANIFEST.union(Capabilities::MANIFEST_SKIP)
}

fn endpoint(name: &str) -> PeerEndpoint {
    PeerEndpoint::bind(
        Identity::generate().unwrap(),
        PeerName::new(name).unwrap(),
        capabilities(),
        "0.0.0.0:0".parse().unwrap(),
    )
    .unwrap()
}

fn loopback(endpoint: &PeerEndpoint) -> SocketAddr {
    let local = endpoint.local_addr().unwrap();
    SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        local.port(),
    )
}

/// 映射根字节：平台绝对路径（M4 起根路径必须是绝对路径）。
fn root(label: &str) -> Vec<u8> {
    let path = std::env::temp_dir().join(format!("localsync-m3-{label}"));
    localsync_platform::encode_path(&path).unwrap()
}

fn store_with_peer(peer: DeviceId) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    store
        .upsert_device(&NewDevice {
            device_id: peer,
            public_key: vec![0x5a; 44],
            display_name: "peer".to_owned(),
            trust_state: TrustState::Trusted,
            now_ms: 0,
        })
        .unwrap();
    store
}

async fn connect(
    a_endpoint: &PeerEndpoint,
    b_endpoint: &PeerEndpoint,
) -> (Arc<Session>, Arc<Session>) {
    let (dialed, accepted) = tokio::join!(
        a_endpoint.dial(loopback(b_endpoint), Some(b_endpoint.device_id())),
        b_endpoint.accept()
    );
    let a_session = dialed.unwrap();
    let b_session = accepted.unwrap();
    let (info_a, info_b) = tokio::join!(
        a_session.establish(Some(b_endpoint.device_id())),
        b_session.establish(Some(a_endpoint.device_id()))
    );
    let info_a = info_a.unwrap();
    let info_b = info_b.unwrap();
    assert_eq!(info_a.capabilities, capabilities());
    assert_eq!(info_b.capabilities, capabilities());
    (Arc::new(a_session), Arc::new(b_session))
}

/// 建好一条已接受的双向映射：A 创建、B 接受。
fn setup_mapping(
    engine_a: &mut Engine,
    engine_b: &mut Engine,
    a_id: DeviceId,
    b_id: DeviceId,
) -> MappingId {
    let record = engine_a.create_mapping(b_id, root("a")).unwrap();
    let listing = engine_a.build_listing(b_id).unwrap();
    engine_b.apply_listing(a_id, &listing).unwrap();
    let accepted = engine_b
        .accept_mapping(record.mapping_id, root("b"), SyncMode::Loose)
        .unwrap();
    assert!(accepted.accepted);
    record.mapping_id
}

async fn close_sessions(a_session: &Arc<Session>, b_session: &Arc<Session>) {
    let _ = a_session
        .send_message(&Msg::Bye(Bye {
            reason: ByeReason::SessionEnd,
        }))
        .await;
    let _ = b_session
        .send_message(&Msg::Bye(Bye {
            reason: ByeReason::SessionEnd,
        }))
        .await;
    a_session.close();
    b_session.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_reconciliation_adds_pending_and_accepts() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let mut engine_a = Engine::new(
        store_with_peer(b_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );
    let mut engine_b = Engine::new(
        store_with_peer(a_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );

    let mapping = engine_a.create_mapping(b_id, root("a")).unwrap();

    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();

    let pending = engine_b.mapping(mapping.mapping_id).unwrap().unwrap();
    assert!(pending.is_pending());
    assert_eq!(pending.peer_generation, 0);

    engine_b
        .accept_mapping(mapping.mapping_id, root("b"), SyncMode::Loose)
        .unwrap();
    let accepted = engine_b.mapping(mapping.mapping_id).unwrap().unwrap();
    assert!(accepted.accepted);
    assert_eq!(accepted.local_root, root("b"));

    close_sessions(&a_session, &b_session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn fetch_manifest_streams_and_second_fetch_skips() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let source = Arc::new(FixtureManifestSource::new(10, 7));
    let mut engine_a = Engine::new(store_with_peer(b_id), source.clone(), capabilities());
    let mut engine_b = Engine::new(
        store_with_peer(a_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );

    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id);
    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let first = engine_b.fetch_manifest(&b_session, mapping).await.unwrap();
    let ManifestOutcome::Received(summary) = first else {
        panic!("首次拉取必须收到完整清单");
    };
    assert_eq!(summary.entry_count, 10);
    assert_eq!(summary.generation, 7);
    assert_eq!(summary.digest, source.digest_for(mapping));

    let second = engine_b.fetch_manifest(&b_session, mapping).await.unwrap();
    assert_eq!(
        second,
        ManifestOutcome::NotModified {
            generation: 7,
            digest: source.digest_for(mapping)
        }
    );

    close_sessions(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn fetch_manifest_with_entries_reuses_cached_entries_when_unchanged() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let source = Arc::new(FixtureManifestSource::new(10, 7));
    let mut engine_a = Engine::new(store_with_peer(b_id), source.clone(), capabilities());
    let mut engine_b = Engine::new(
        store_with_peer(a_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );

    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id);
    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let (first, first_entries) = engine_b
        .fetch_manifest_with_entries(&b_session, mapping)
        .await
        .unwrap();
    assert_eq!(first.entry_count, 10);
    assert_eq!(first_entries.len(), 10);

    // 代数 / 摘要未变：对端回 ManifestNotModified，条目直接复用缓存，不再重传。
    let (second, second_entries) = engine_b
        .fetch_manifest_with_entries(&b_session, mapping)
        .await
        .unwrap();
    assert_eq!(second.generation, first.generation);
    assert_eq!(second.digest, first.digest);
    assert_eq!(second.entry_count, first.entry_count);
    assert_eq!(second.total_bytes, first.total_bytes);
    assert!(
        Arc::ptr_eq(&first_entries, &second_entries),
        "未变化时必须复用缓存的清单条目"
    );

    close_sessions(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn metadata_only_fetch_does_not_poison_the_entry_cache() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let source = Arc::new(FixtureManifestSource::new(3, 1));
    let mut engine_a = Engine::new(store_with_peer(b_id), source.clone(), capabilities());
    let mut engine_b = Engine::new(
        store_with_peer(a_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );

    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id);
    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    // 只拿摘要：缓存里没有条目，后续需要条目时不得发 known_* 跳过。
    let outcome = engine_b.fetch_manifest(&b_session, mapping).await.unwrap();
    assert!(matches!(outcome, ManifestOutcome::Received(_)));

    let (_, entries) = engine_b
        .fetch_manifest_with_entries(&b_session, mapping)
        .await
        .unwrap();
    assert_eq!(entries.len(), 3, "必须重新拿到完整条目");

    close_sessions(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn both_directions_can_pull_from_accepted_mapping() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let source_a = Arc::new(FixtureManifestSource::new(4, 1));
    let source_b = Arc::new(FixtureManifestSource::new(6, 2));
    let mut engine_a = Engine::new(store_with_peer(b_id), source_a, capabilities());
    let mut engine_b = Engine::new(store_with_peer(a_id), source_b, capabilities());

    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id);
    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();

    // B 作为源端：即使映射由 A 创建，B 仍可提供自己的本地目录清单。
    let serve_session = Arc::clone(&b_session);
    let serve = tokio::spawn(async move {
        let _ = engine_b.serve(&serve_session).await;
    });
    let outcome = engine_a.fetch_manifest(&a_session, mapping).await.unwrap();
    let ManifestOutcome::Received(summary) = outcome else {
        panic!("反向拉取必须收到清单");
    };
    assert_eq!(summary.entry_count, 6);
    assert_eq!(summary.generation, 2);

    close_sessions(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unknown_mapping_returns_fault() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let mut engine_a = Engine::new(
        store_with_peer(b_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );
    let mut engine_b = Engine::new(
        store_with_peer(a_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );

    // B 有一行指向 A 的镜像映射，但 A 从未创建它。
    let phantom = MappingId::from_bytes([9; 16]);
    let listing = MappingsListing {
        mappings: vec![localsync_proto::MappingInfo {
            mapping_id: phantom,
            name: localsync_proto::ShareName::new("docs").unwrap(),
            generation: 3,
            digest: Some(localsync_proto::Digest::from_bytes([3; 32])),
            state: localsync_proto::MappingState::Active,
        }],
    };
    engine_b.apply_listing(a_id, &listing).unwrap();
    engine_b
        .accept_mapping(phantom, root("b"), SyncMode::Loose)
        .unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });
    let error = engine_b
        .fetch_manifest(&b_session, phantom)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        localsync_engine::EngineError::PeerFault {
            code: localsync_proto::FaultCode::UnknownMapping,
            ..
        }
    ));

    close_sessions(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn hundred_thousand_entries_stream_through_staging() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let entries = 100_000;
    let source = Arc::new(FixtureManifestSource::new(entries, 11));
    let mut engine_a = Engine::new(store_with_peer(b_id), source, capabilities());
    let mut engine_b = Engine::new(
        store_with_peer(a_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id);
    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });
    let outcome = engine_b.fetch_manifest(&b_session, mapping).await.unwrap();
    let ManifestOutcome::Received(summary) = outcome else {
        panic!("必须收到完整清单");
    };
    assert_eq!(summary.entry_count, entries);

    close_sessions(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), serve).await;
}

#[test]
fn revoking_grant_degrades_listing_without_deleting_mapping() {
    let b_id = DeviceId::from_bytes([2; 32]);
    let mut engine = Engine::new(
        store_with_peer(b_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );
    let mapping = engine.create_mapping(b_id, root("a")).unwrap();

    let active = engine.build_listing(b_id).unwrap();
    assert_eq!(
        active.mappings[0].state,
        localsync_proto::MappingState::Active
    );

    engine.revoke_grant(mapping.mapping_id).unwrap();
    let degraded = engine.build_listing(b_id).unwrap();
    assert_eq!(
        degraded.mappings[0].state,
        localsync_proto::MappingState::GrantRevoked
    );
    assert!(engine.mapping(mapping.mapping_id).unwrap().is_some());
}

/// 已发布共享在关系表里尚未物化出向关系时，构建列表必须为已信任对端补齐，
/// 否则对端首轮对账收不到本端共享目录。
#[test]
fn published_share_without_mapping_is_included_in_listing() {
    let mut engine = Engine::new(
        Store::open_in_memory().unwrap(),
        Arc::new(NoManifestSource),
        capabilities(),
    );
    engine
        .create_share(root("orphan-share"), "docs".to_owned())
        .unwrap();
    let peer = DeviceId::from_bytes([9; 32]);
    engine
        .store_mut()
        .upsert_device(&NewDevice {
            device_id: peer,
            public_key: vec![0x5a; 44],
            display_name: "peer".to_owned(),
            trust_state: TrustState::Trusted,
            now_ms: 0,
        })
        .unwrap();

    let first = engine.build_listing(peer).unwrap();
    assert_eq!(first.mappings.len(), 1, "已信任对端的共享目录必须进列表");
    assert_eq!(first.mappings[0].name.as_str(), "docs");
    let mapping_id = first.mappings[0].mapping_id;
    let record = engine.mapping(mapping_id).unwrap().unwrap();
    assert!(record.is_created());
    assert_eq!(record.peer_device_id, peer);

    // 再次构建不重复建关系。
    let second = engine.build_listing(peer).unwrap();
    assert_eq!(second.mappings.len(), 1);
    assert_eq!(second.mappings[0].mapping_id, mapping_id);
}

/// 等待清单期间收到 `MappingsChanged`：事件不占请求槽，清单交换必须照常完成。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mappings_changed_during_manifest_fetch_is_absorbed() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let source = Arc::new(FixtureManifestSource::new(4, 1));
    let mut engine_a = Engine::new(
        store_with_peer(b_id),
        Arc::clone(&source) as Arc<dyn localsync_engine::ManifestSource>,
        capabilities(),
    );
    let mut engine_b = Engine::new(
        store_with_peer(a_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id);

    let record = engine_a.store().mapping(mapping).unwrap().unwrap();
    let header = source.header(&record).unwrap();
    let mut stream = source.stream(&record).unwrap();
    let server_session = Arc::clone(&a_session);
    let server = tokio::spawn(async move {
        let request = server_session.recv_message().await.unwrap();
        assert!(matches!(request, Msg::ManifestOpen(open) if open.mapping_id == mapping));
        // 清单响应之前插入事件：接收端不得把它当成“等待清单响应时收到 …”。
        server_session
            .send_message(&Msg::MappingsChanged(MappingsChanged))
            .await
            .unwrap();
        server_session
            .send_message(&Msg::ManifestBegin(ManifestBegin {
                mapping_id: mapping,
                generation: header.generation,
                entry_count: header.entry_count,
                total_bytes: header.total_bytes,
                digest: header.digest,
            }))
            .await
            .unwrap();

        let mut chunker = ManifestChunker::new(ChunkLimits::default()).unwrap();
        let mut seq = 0_u32;
        while let Some(entry) = stream.next_entry().unwrap() {
            if let Some(entries) = chunker.push(entry).unwrap() {
                server_session
                    .send_message(&Msg::ManifestChunk(ManifestChunk { seq, entries }))
                    .await
                    .unwrap();
                seq += 1;
            }
        }
        if let Some(entries) = chunker.finish() {
            server_session
                .send_message(&Msg::ManifestChunk(ManifestChunk { seq, entries }))
                .await
                .unwrap();
            seq += 1;
        }
        server_session
            .send_message(&Msg::ManifestEnd(ManifestEnd {
                mapping_id: mapping,
                generation: header.generation,
                digest: header.digest,
                chunk_count: seq,
            }))
            .await
            .unwrap();
    });

    let outcome = engine_b.fetch_manifest(&b_session, mapping).await.unwrap();
    assert!(matches!(outcome, ManifestOutcome::Received(_)));
    assert!(
        engine_b.peer_listing_stale(),
        "清单等待期间收到的事件必须被记录，留给空闲点刷新"
    );

    server.await.unwrap();
    close_sessions(&a_session, &b_session).await;
}

/// 首次对账时创建端共享项若尚未物化出向关系，对方仍必须收到该共享目录。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_sends_share_created_before_trust_without_mapping() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    // A 在没有任何已配对设备时创建共享项，关系尚未物化；随后 B 才成为可信设备。
    let mut engine_a = Engine::new(
        Store::open_in_memory().unwrap(),
        Arc::new(NoManifestSource),
        capabilities(),
    );
    engine_a
        .create_share(root("reconcile-orphan-a"), "phone-share".to_owned())
        .unwrap();
    engine_a
        .store_mut()
        .upsert_device(&NewDevice {
            device_id: b_id,
            public_key: vec![0x5b; 44],
            display_name: "pc".to_owned(),
            trust_state: TrustState::Trusted,
            now_ms: 0,
        })
        .unwrap();

    let mut engine_b = Engine::new(
        store_with_peer(a_id),
        Arc::new(NoManifestSource),
        capabilities(),
    );
    engine_b
        .create_share(root("reconcile-orphan-b"), "pc-share".to_owned())
        .unwrap();
    // 让 A 侧也存在常规共享，验证双向都正常。
    engine_a
        .create_share(root("reconcile-orphan-a2"), "phone-share-2".to_owned())
        .unwrap();

    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();

    let a_mirror_for_b = engine_b
        .store()
        .mappings_for_peer(a_id)
        .unwrap()
        .into_iter()
        .filter(|record| !record.is_created())
        .map(|record| record.name)
        .collect::<Vec<_>>();
    assert!(
        a_mirror_for_b.iter().any(|name| name == "phone-share"),
        "PC 应收到手机共享目录：{a_mirror_for_b:?}"
    );
    let b_mirror_for_a = engine_a
        .store()
        .mappings_for_peer(b_id)
        .unwrap()
        .into_iter()
        .filter(|record| !record.is_created())
        .map(|record| record.name)
        .collect::<Vec<_>>();
    assert!(
        b_mirror_for_a.iter().any(|name| name == "pc-share"),
        "手机应收到电脑共享目录：{b_mirror_for_a:?}"
    );

    close_sessions(&a_session, &b_session).await;
}
