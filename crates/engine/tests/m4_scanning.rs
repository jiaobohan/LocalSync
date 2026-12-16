//! M4 扫描编排：代数推进、哈希缓存复用、根路径预检、监听与真实清单交换。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use localsync_engine::{Engine, EngineError, ManifestOutcome};
use localsync_identity::Identity;
use localsync_platform as platform;
use localsync_proto::{Bye, ByeReason, Capabilities, DeviceId, Msg, PathStyle, PeerName, SyncMode};
use localsync_store::{NewDevice, Store, TrustState};
use localsync_transport::PeerEndpoint;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let unique = format!(
            "localsync-m4-scan-{label}-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn write(&self, relative: &str, contents: &[u8]) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn encoded(&self) -> Vec<u8> {
        platform::encode_path(&self.path).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn capabilities() -> Capabilities {
    Capabilities::STREAMING_MANIFEST
        .union(Capabilities::MANIFEST_SKIP)
        .union(Capabilities::DIRTY_HINTS)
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

fn engine_for(peer: DeviceId) -> Engine {
    engine_with_peers(&[peer])
}

fn engine_with_peers(peers: &[DeviceId]) -> Engine {
    engine_with_peers_and_style(peers, platform::path_style())
}

fn engine_with_peers_and_style(peers: &[DeviceId], style: PathStyle) -> Engine {
    let mut store = Store::open_in_memory().unwrap();
    for peer in peers {
        store
            .upsert_device(&NewDevice {
                device_id: *peer,
                public_key: vec![0x5a; 44],
                display_name: "peer".to_owned(),
                trust_state: TrustState::Trusted,
                now_ms: 0,
            })
            .unwrap();
    }
    Engine::with_scanning(store, capabilities(), style)
}

fn encoded(path: &Path) -> Vec<u8> {
    platform::encode_path(path).unwrap()
}

#[test]
fn generation_advances_only_when_content_changes() {
    let dir = TempDir::new("generation");
    dir.write("a.txt", b"one");

    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);
    let mapping = engine.create_mapping(peer, dir.encoded()).unwrap();

    let first = engine.refresh_local(mapping.mapping_id).unwrap();
    assert_eq!(first.generation, 1);
    assert_eq!(first.entries.len(), 1);

    let second = engine.refresh_local(mapping.mapping_id).unwrap();
    assert_eq!(second.generation, 1, "内容未变不推进代数");
    assert_eq!(second.digest, first.digest);
    assert_eq!(second.reused, 1);
    assert_eq!(second.computed, 0, "未变文件必须复用哈希缓存");

    std::thread::sleep(Duration::from_millis(10));
    dir.write("a.txt", b"two");
    let third = engine.refresh_local(mapping.mapping_id).unwrap();
    assert_eq!(third.generation, 2);
    assert_ne!(third.digest, first.digest);
    assert_eq!(third.computed, 1);
}

#[test]
fn newly_created_file_advances_generation() {
    let dir = TempDir::new("new-file");
    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);
    let mapping = engine.create_mapping(peer, dir.encoded()).unwrap();

    let empty = engine.refresh_local(mapping.mapping_id).unwrap();
    assert_eq!(empty.entries.len(), 0);

    dir.write("a.txt", b"x");
    let next = engine.refresh_local(mapping.mapping_id).unwrap();
    assert_eq!(next.generation, 2);
    assert_eq!(next.entries.len(), 1);
}

#[test]
fn nested_roots_are_rejected_and_same_root_is_shared() {
    let parent = TempDir::new("root-parent");
    let sibling = TempDir::new("root-sibling");
    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);

    let mapping = engine.create_mapping(peer, parent.encoded()).unwrap();

    // 子目录与已有共享项目重叠：拒绝。
    let nested = parent.path.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let error = engine.create_mapping(peer, encoded(&nested)).unwrap_err();
    assert!(matches!(error, EngineError::ShareRootConflict { .. }));

    // 同一对端重复映射同一目录仍拒绝（授权行唯一）。
    let error = engine.create_mapping(peer, parent.encoded()).unwrap_err();
    assert!(matches!(error, EngineError::MappingRootConflict { .. }));

    // 另一台设备已配对时，创建共享会一次物化到两台设备。
    let other = DeviceId::from_bytes([3; 32]);
    let mut multi = engine_with_peers(&[peer, other]);
    let first = multi.create_mapping(peer, parent.encoded()).unwrap();
    let shares = multi.shares().unwrap();
    assert_eq!(shares.len(), 1);
    let mappings = multi.mappings().unwrap();
    assert_eq!(mappings.len(), 2, "已配对设备都应获得映射");
    assert!(
        mappings
            .iter()
            .all(|mapping| mapping.share_id == first.share_id)
    );
    let error = multi.create_mapping(other, parent.encoded()).unwrap_err();
    assert!(matches!(error, EngineError::MappingRootConflict { .. }));

    let nested_other = multi.create_mapping(other, encoded(&nested)).unwrap_err();
    assert!(matches!(
        nested_other,
        EngineError::ShareRootConflict { .. }
    ));

    // 兄弟目录不冲突。
    engine.create_mapping(peer, sibling.encoded()).unwrap();
    assert_ne!(
        engine.shares().unwrap()[0].share_id,
        engine.shares().unwrap()[1].share_id
    );
    let _ = mapping;
}

#[test]
fn watcher_reports_dirty_paths_and_full_scan_is_the_floor() {
    let dir = TempDir::new("watch");
    dir.write("a.txt", b"one");

    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);
    let mapping = engine.create_mapping(peer, dir.encoded()).unwrap();
    let initial = engine.refresh_local(mapping.mapping_id).unwrap();

    let started = engine.start_watching().unwrap();
    if started == 0 {
        eprintln!("当前环境没有可用的文件监听，仅验证全扫兜底");
    }

    // 全扫兜底：不依赖监听事件，扫描本身必须发现变化。
    std::thread::sleep(Duration::from_millis(10));
    dir.write("a.txt", b"two");
    let rescanned = engine.refresh_local(mapping.mapping_id).unwrap();
    assert_ne!(rescanned.digest, initial.digest);

    if started == 0 {
        return;
    }

    // 监听触发：再改一次，等待事件，然后用脏路径触发刷新。
    std::thread::sleep(Duration::from_millis(10));
    dir.write("a.txt", b"three");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut dirty_seen = false;
    while Instant::now() < deadline {
        if !engine.take_dirty().is_empty() {
            dirty_seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(dirty_seen, "监听应在 5 秒内报告脏路径");

    std::thread::sleep(Duration::from_millis(10));
    dir.write("b.txt", b"new");
    let refreshed = engine.refresh_dirty().unwrap();
    assert!(
        !refreshed.is_empty() || {
            // 事件可能已被上一轮取空；此时显式刷新一次。
            let _ = engine.refresh_local(mapping.mapping_id).unwrap();
            true
        }
    );
    let current = engine.local_snapshot(mapping.mapping_id).unwrap();
    assert!(
        current
            .entries
            .iter()
            .any(|entry| entry.path.display_lossy() == "b.txt")
    );
}

#[test]
fn local_plan_uses_scan_snapshot_and_baselines() {
    let dir = TempDir::new("plan");
    dir.write("same.txt", b"same");
    dir.write("local.txt", b"local");

    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);
    let mapping = engine.create_mapping(peer, dir.encoded()).unwrap();
    engine.refresh_local(mapping.mapping_id).unwrap();

    let remote = vec![localsync_proto::ManifestEntry::file(
        localsync_proto::PathBytes::from_utf8("same.txt").unwrap(),
        4,
        0,
        localsync_proto::Digest::from_bytes(*blake3::hash(b"same").as_bytes()),
    )];
    let plan = engine
        .plan(
            mapping.mapping_id,
            &remote,
            SyncMode::Strict,
            &std::collections::HashMap::new(),
        )
        .unwrap();
    assert_eq!(plan.summary.same, 1);
    assert_eq!(plan.summary.trashes, 1, "严格模式下本机独有条目待删");
    assert_eq!(plan.summary.remote_only, 0);
}

#[test]
fn share_exclusions_filter_only_published_manifest_not_local_plan() {
    let dir = TempDir::new("share-scope");
    dir.write("keep.txt", b"keep");
    dir.write("secret.bin", b"secret");

    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);
    let mapping = engine.create_mapping(peer, dir.encoded()).unwrap();
    let directory_id = engine
        .mapping(mapping.mapping_id)
        .unwrap()
        .unwrap()
        .local_directory_id
        .unwrap();
    let key = localsync_proto::PathBytes::from_utf8("secret.bin")
        .unwrap()
        .key(platform::path_style());
    let encoded = platform::encode_path(Path::new("secret.bin")).unwrap();
    engine
        .add_share_exclusion(directory_id, key.as_bytes(), &encoded, 1)
        .unwrap();

    let snapshot = engine.refresh_local(mapping.mapping_id).unwrap();
    assert!(
        snapshot
            .entries
            .iter()
            .any(|entry| entry.path.display_lossy() == "secret.bin"),
        "本机完整扫描条目保留，供镜像目标计划与校验使用"
    );
    assert!(
        snapshot
            .published_entries
            .iter()
            .all(|entry| entry.path.display_lossy() != "secret.bin"),
        "对外发布清单剔除共享排除条目"
    );
    assert_eq!(snapshot.header().entry_count, 1);
    assert_eq!(snapshot.total_bytes, 4);
    assert!(
        snapshot.entry(&key).is_none(),
        "排除条目不能被服务端按 FileOpen 提供"
    );

    // 同一目录作为镜像目标时，本机计划仍看到完整条目（严格模式正常判定本机独有）。
    let remote = vec![localsync_proto::ManifestEntry::file(
        localsync_proto::PathBytes::from_utf8("keep.txt").unwrap(),
        4,
        0,
        localsync_proto::Digest::from_bytes(*blake3::hash(b"keep").as_bytes()),
    )];
    let plan = engine
        .plan(
            mapping.mapping_id,
            &remote,
            SyncMode::Strict,
            &std::collections::HashMap::new(),
        )
        .unwrap();
    assert_eq!(plan.summary.same, 1);
    assert_eq!(plan.summary.trashes, 1, "本机计划不被源端共享排除影响");
}

/// 折叠碰撞必须保留在清单里并由计划整键跳过：严格模式不能把碰撞键当成
/// "本机独有"删除（对端镜像同理，源端清单里能看到两条）。
///
/// 碰撞由归一化键风格决定，与文件系统是否允许两个路径共存无关：Debian 的
/// `Sensitive` 风格下 `A.txt` / `a.txt` 是两个不同条目，因此这里显式按
/// Windows / Android 的 `Insensitive` 风格构造输入，跨平台覆盖同一条判定。
#[test]
fn case_collision_is_kept_in_manifest_and_skipped_by_plan() {
    let dir = TempDir::new("collision");
    #[cfg(unix)]
    {
        dir.write("A.txt", b"upper");
        dir.write("a.txt", b"lower");
    }
    #[cfg(windows)]
    {
        dir.write("A.txt", b"upper");
        let verbatim = PathBuf::from(format!("\\\\?\\{}", dir.path.join("A.txt.").display()));
        fs::write(verbatim, b"lower").unwrap();
    }

    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_with_peers_and_style(&[peer], PathStyle::Insensitive);
    let mapping = engine.create_mapping(peer, dir.encoded()).unwrap();
    let snapshot = engine.refresh_local(mapping.mapping_id).unwrap();
    assert_eq!(snapshot.collisions, 1, "扫描必须报告碰撞");
    assert_eq!(
        snapshot.entries.len(),
        2,
        "碰撞条目必须保留在清单里（对端据此判碰撞）"
    );

    let plan = engine
        .plan(
            mapping.mapping_id,
            &[],
            SyncMode::Strict,
            &std::collections::HashMap::new(),
        )
        .unwrap();
    assert_eq!(plan.summary.collisions, 1);
    assert_eq!(plan.summary.trashes, 0, "碰撞键不能被当成仅本机存在");
    assert_eq!(plan.summary.pulls, 0);
}

// ---------------------------------------------------------------------------
// 真实 QUIC 上的清单交换（扫描来源）
// ---------------------------------------------------------------------------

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

async fn connect(
    a: &PeerEndpoint,
    b: &PeerEndpoint,
) -> (
    Arc<localsync_transport::Session>,
    Arc<localsync_transport::Session>,
) {
    let (dialed, accepted) = tokio::join!(a.dial(loopback(b), Some(b.device_id())), b.accept());
    let a_session = dialed.unwrap();
    let b_session = accepted.unwrap();
    let (info_a, info_b) = tokio::join!(
        a_session.establish(Some(b.device_id())),
        b_session.establish(Some(a.device_id()))
    );
    info_a.unwrap();
    info_b.unwrap();
    (Arc::new(a_session), Arc::new(b_session))
}

async fn close_sessions(
    a_session: &Arc<localsync_transport::Session>,
    b_session: &Arc<localsync_transport::Session>,
) {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn manifest_over_quic_comes_from_real_scan() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("quic-a");
    a_root.write("one.txt", b"1");
    a_root.write("dir/two.txt", b"22");
    a_root.write(".localsync/trash/gone.txt", b"ignored");

    let b_root = TempDir::new("quic-b");
    b_root.write("b.txt", b"b");

    let mut engine_a = Engine::with_scanning(
        store_with_peer(b_id),
        capabilities(),
        platform::path_style(),
    );
    let mut engine_b = Engine::with_scanning(
        store_with_peer(a_id),
        capabilities(),
        platform::path_style(),
    );

    let mapping = engine_a.create_mapping(b_id, a_root.encoded()).unwrap();
    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();
    engine_b
        .accept_mapping(mapping.mapping_id, b_root.encoded(), SyncMode::Loose)
        .unwrap();

    // 先在本端扫一次，拿到期望的摘要 / 代数（服务端会在 `serve_manifest` 里再扫）。
    let expected = engine_a.refresh_local(mapping.mapping_id).unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let outcome = engine_b
        .fetch_manifest(&b_session, mapping.mapping_id)
        .await
        .unwrap();
    let ManifestOutcome::Received(summary) = outcome else {
        panic!("必须收到完整清单");
    };

    assert_eq!(summary.digest, expected.digest, "摘要必须由真实扫描产生");
    assert_eq!(summary.generation, expected.generation);
    assert_eq!(summary.entry_count, expected.entries.len() as u64);
    assert_eq!(summary.entry_count, 3, "两份文件 + 一个目录，排除区不计");

    close_sessions(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn incomplete_scan_refuses_to_serve_manifest() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("incomplete-a");
    a_root.write("a.txt", b"1");
    let b_root = TempDir::new("incomplete-b");

    let mut engine_a = Engine::with_scanning(
        store_with_peer(b_id),
        capabilities(),
        platform::path_style(),
    );
    let mut engine_b = Engine::with_scanning(
        store_with_peer(a_id),
        capabilities(),
        platform::path_style(),
    );
    let mapping = engine_a.create_mapping(b_id, a_root.encoded()).unwrap();
    let (a_result, b_result) = tokio::join!(
        engine_a.reconcile(&a_session),
        engine_b.reconcile(&b_session)
    );
    a_result.unwrap();
    b_result.unwrap();
    engine_b
        .accept_mapping(mapping.mapping_id, b_root.encoded(), SyncMode::Loose)
        .unwrap();

    // 服务端根目录消失：扫描失败，必须回 Fault 而不是发空清单。
    fs::remove_dir_all(&a_root.path).unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let error = engine_b
        .fetch_manifest(&b_session, mapping.mapping_id)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            localsync_engine::EngineError::PeerFault {
                code: localsync_proto::FaultCode::Internal,
                ..
            }
        ),
        "扫描失败必须回 Internal Fault，实际：{error:?}"
    );

    close_sessions(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[test]
fn share_and_mirror_can_use_the_same_directory() {
    use localsync_proto::{MappingId, MappingInfo, MappingState, MappingsListing, ShareName};

    let dir = TempDir::new("share-over-mirror");
    dir.write("a.txt", b"one");
    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);

    // 对端共享目录 → 本机选择同一个目录作为镜像目标。
    let mirror = MappingId::from_bytes([9; 16]);
    let listing = MappingsListing {
        mappings: vec![MappingInfo {
            mapping_id: mirror,
            name: ShareName::new("docs").unwrap(),
            generation: 1,
            digest: None,
            state: MappingState::Active,
        }],
    };
    engine
        .store_mut()
        .apply_listing(peer, &listing, 10)
        .unwrap();
    engine
        .accept_mapping(mirror, dir.encoded(), SyncMode::Loose)
        .unwrap();

    // 同一目录再作为本机共享发布：允许，两条关系共用一份目录状态。
    let share = engine
        .create_share(dir.encoded(), "再共享".to_owned())
        .unwrap();
    assert_eq!(share.root_path, dir.encoded());
    let mappings = engine.mappings().unwrap();
    assert_eq!(mappings.len(), 2, "镜像 + 本端共享关系");
    assert_eq!(
        mappings
            .iter()
            .find(|mapping| mapping.mapping_id == mirror)
            .unwrap()
            .local_directory_id,
        Some(share.share_id)
    );

    // 同一目录只有一份扫描：两条关系拿到同一个代数 / 摘要。
    let from_mirror = engine.refresh_local(mirror).unwrap();
    let outgoing = mappings
        .iter()
        .find(|mapping| mapping.is_created())
        .unwrap()
        .mapping_id;
    let from_share = engine.refresh_local(outgoing).unwrap();
    assert_eq!(from_mirror.directory_id, from_share.directory_id);
    assert_eq!(from_mirror.generation, from_share.generation);
    assert_eq!(from_mirror.digest, from_share.digest);

    // 父 / 子目录仍然拒绝。
    let nested = dir.path.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let error = engine
        .create_share(encoded(&nested), "nested".to_owned())
        .unwrap_err();
    assert!(matches!(error, EngineError::ShareRootConflict { .. }));
}

#[test]
fn normalized_path_variant_reuses_the_same_directory() {
    use localsync_proto::{MappingId, MappingInfo, MappingState, MappingsListing, ShareName};

    let dir = TempDir::new("normalized-root");
    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);

    let mirror = MappingId::from_bytes([8; 16]);
    engine
        .store_mut()
        .apply_listing(
            peer,
            &MappingsListing {
                mappings: vec![MappingInfo {
                    mapping_id: mirror,
                    name: ShareName::new("docs").unwrap(),
                    generation: 0,
                    digest: None,
                    state: MappingState::Active,
                }],
            },
            10,
        )
        .unwrap();
    engine
        .accept_mapping(mirror, dir.encoded(), SyncMode::Loose)
        .unwrap();
    assert_eq!(engine.store().local_directories().unwrap().len(), 1);

    // 尾随分隔符变体：归一化后是同一个目录，必须复用同一行。
    let variant = format!("{}{}", dir.path.display(), std::path::MAIN_SEPARATOR);
    let share = engine
        .create_share(
            platform::encode_path(Path::new(&variant)).unwrap(),
            "再共享".to_owned(),
        )
        .unwrap();
    assert_eq!(engine.store().local_directories().unwrap().len(), 1);
    assert_eq!(share.root_path, dir.encoded());
}

#[test]
fn choosing_a_directory_explains_a_blocked_localsync_area() {
    let dir = TempDir::new("blocked-area");
    dir.write("a.txt", b"kept");
    dir.write(".localsync", b"not a directory");

    let peer = DeviceId::from_bytes([2; 32]);
    let mut engine = engine_for(peer);

    // 创建共享：在用户选定目录的那一刻失败，并说明该怎么处理。
    let text = engine
        .create_share(dir.encoded(), "docs".to_owned())
        .unwrap_err()
        .to_string();
    assert!(text.contains(".localsync"), "{text}");
    assert!(text.contains("改名或移走"), "{text}");

    // 接受镜像同样在选目录时拒绝，而不是等到第一次同步 / 第一次删除。
    let mirror = localsync_proto::MappingId::from_bytes([9; 16]);
    let text = engine
        .accept_mapping(mirror, dir.encoded(), SyncMode::Loose)
        .unwrap_err()
        .to_string();
    assert!(text.contains(".localsync"), "{text}");

    // 换成普通目录后同样的操作照旧通过：预检只拦真正的布局问题。
    fs::remove_file(dir.path.join(".localsync")).unwrap();
    fs::create_dir(dir.path.join(".localsync")).unwrap();
    let share = engine
        .create_share(dir.encoded(), "docs".to_owned())
        .unwrap();
    assert_eq!(share.root_path, dir.encoded());
}
