//! M6 同步模式：严格 / 宽松、回收站、冲突三选项、G3 确认、G2 方向仲裁与一致性校验。
//!
//! 全部走 127.0.0.1 的真实 QUIC；源端与目标端都是临时目录。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    collections::HashMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use localsync_diff::ConflictChoice;
use localsync_engine::{
    DeletePreview, Engine, EngineError, PullSummary, SyncTerminal, generate_session_id,
};
use localsync_identity::Identity;
use localsync_platform as platform;
use localsync_proto::{
    Bye, ByeReason, Capabilities, DeviceId, MappingId, Msg, PathBytes, PathKey, PeerName, SyncMode,
};
use localsync_store::{NewDevice, Store, TrustState};
use localsync_transport::{PeerEndpoint, Session};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let unique = format!(
            "localsync-m6-{label}-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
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

    fn read(&self, relative: &str) -> Vec<u8> {
        fs::read(self.path.join(relative)).unwrap()
    }

    fn exists(&self, relative: &str) -> bool {
        self.path.join(relative).symlink_metadata().is_ok()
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
        .union(Capabilities::RESUME_OFFSET)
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

async fn connect(a: &PeerEndpoint, b: &PeerEndpoint) -> (Arc<Session>, Arc<Session>) {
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

fn engine(peer: DeviceId) -> Engine {
    Engine::with_scanning(
        store_with_peer(peer),
        capabilities(),
        platform::path_style(),
    )
}

fn setup_mapping(
    engine_a: &mut Engine,
    engine_b: &mut Engine,
    a_id: DeviceId,
    b_id: DeviceId,
    a_root: &TempDir,
    b_root: &TempDir,
) -> MappingId {
    let record = engine_a.create_mapping(b_id, a_root.encoded()).unwrap();
    let listing = engine_a.build_listing(b_id).unwrap();
    engine_b.apply_listing(a_id, &listing).unwrap();
    engine_b
        .accept_mapping(record.mapping_id, b_root.encoded(), SyncMode::Loose)
        .unwrap();
    record.mapping_id
}

async fn close(a: &Arc<Session>, b: &Arc<Session>) {
    let _ = a
        .send_message(&Msg::Bye(Bye {
            reason: ByeReason::SessionEnd,
        }))
        .await;
    let _ = b
        .send_message(&Msg::Bye(Bye {
            reason: ByeReason::SessionEnd,
        }))
        .await;
    a.close();
    b.close();
}

#[allow(clippy::too_many_arguments)]
async fn run_sync(
    engine: &mut Engine,
    session: &Session,
    mapping: MappingId,
    mode: SyncMode,
    choices: &HashMap<PathKey, ConflictChoice>,
    default_choice: Option<ConflictChoice>,
    allow: bool,
    previews: &mut Vec<DeletePreview>,
) -> Result<PullSummary, EngineError> {
    let mut confirm = |preview: &DeletePreview| {
        previews.push(preview.clone());
        allow
    };
    let mut progress = |_| {};
    engine
        .sync_mapping(
            session,
            mapping,
            mode,
            choices,
            default_choice,
            None,
            &mut confirm,
            &mut progress,
        )
        .await
}

fn path(text: &str) -> PathBytes {
    PathBytes::from_utf8(text).unwrap()
}

fn key(text: &str) -> PathKey {
    path(text).key(platform::path_style())
}

fn decode(entry: &localsync_store::TrashEntry) -> (PathBuf, PathBuf) {
    (
        platform::decode_path(&entry.original_path).unwrap(),
        platform::decode_path(&entry.trash_path).unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn strict_sync_trashes_local_only_and_verifies_zero() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("strict-source");
    let b_root = TempDir::new("strict-target");
    a_root.write("remote.txt", b"from source");
    a_root.write("same.txt", b"same");
    b_root.write("same.txt", b"same");
    b_root.write("local.txt", b"local only");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();

    assert_eq!(previews.len(), 1, "首次严格同步必须确认");
    assert!(previews[0].first_strict_sync);
    assert_eq!(previews[0].deletions, vec![path("local.txt")]);
    assert_eq!(summary.deleted_files, 1);
    assert_eq!(summary.deleted_dirs, 0);
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert_eq!(summary.verify_diff, 0);
    assert!(!b_root.exists("local.txt"));
    assert_eq!(b_root.read("remote.txt"), b"from source");
    assert_eq!(b_root.read("same.txt"), b"same");

    let trash = engine_b.store().trash_entries(mapping, false).unwrap();
    assert_eq!(trash.len(), 1);
    let (original, trashed) = decode(&trash[0]);
    assert_eq!(original, PathBuf::from("local.txt"));
    assert!(trashed.starts_with(Path::new(".localsync").join("trash")));
    assert_eq!(
        fs::read(b_root.path.join(&trashed)).unwrap(),
        b"local only",
        "旧内容必须完整保留在回收站"
    );
    assert!(
        engine_b
            .store()
            .baseline(mapping, key("local.txt").as_bytes())
            .unwrap()
            .is_none(),
        "删除后旧基线必须移除"
    );

    // 记录一次成功的严格同步，第二轮不再触发"首次"确认。
    let log = engine_b
        .store_mut()
        .begin_sync(
            mapping,
            generate_session_id().unwrap(),
            *b_id.as_bytes(),
            SyncMode::Strict,
            true,
            0,
        )
        .unwrap();
    engine_b
        .store_mut()
        .finish_sync(
            log,
            localsync_store::SyncStatus::Consistent,
            Some(0),
            None,
            1,
        )
        .unwrap();

    // 第二轮：源端仍没有 local.txt，不产生新删除，也不再确认。
    let mut previews = Vec::new();
    let second = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert!(previews.is_empty(), "稳定后不应反复确认");
    assert_eq!(second.deleted_files, 0);
    assert_eq!(second.terminal, SyncTerminal::Consistent);
    assert_eq!(second.verify_diff, 0);

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn loose_sync_never_deletes_and_ignores_local_only_in_verify() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("loose-source");
    let b_root = TempDir::new("loose-target");
    a_root.write("remote.txt", b"from source");
    b_root.write("local.txt", b"local only");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();

    assert!(previews.is_empty(), "宽松模式没有待删清单，不需要确认");
    assert_eq!(summary.deleted_files, 0);
    assert_eq!(summary.deleted_dirs, 0);
    assert_eq!(summary.retained_local, 1);
    assert_eq!(summary.verify_diff, 0, "仅本机项不计入宽松校验");
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert_eq!(b_root.read("local.txt"), b"local only");
    assert_eq!(b_root.read("remote.txt"), b"from source");
    assert!(
        engine_b
            .store()
            .trash_entries(mapping, true)
            .unwrap()
            .is_empty()
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn overwrite_trashes_the_old_version_first() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("overwrite-source");
    let b_root = TempDir::new("overwrite-target");
    a_root.write("a.txt", b"v1");
    b_root.write("a.txt", b"v1");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    // 第一轮建立基线。
    let mut previews = Vec::new();
    let first = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(first.terminal, SyncTerminal::Consistent);

    // 源端单方修改 → 覆盖前旧版必须入回收站。
    a_root.write("a.txt", b"v2");
    let second = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(b_root.read("a.txt"), b"v2");
    assert_eq!(second.deleted_files, 1);
    assert_eq!(second.terminal, SyncTerminal::Consistent);
    let trash = engine_b.store().trash_entries(mapping, false).unwrap();
    assert_eq!(trash.len(), 1);
    let (_, trashed) = decode(&trash[0]);
    assert_eq!(fs::read(b_root.path.join(trashed)).unwrap(), b"v1");

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn conflict_keep_remote_trashes_local_and_converges() {
    let (mut engine_b, _a_root, b_root, mapping, a_session, b_session, serve) =
        conflict_setup("keep-remote").await;

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        Some(ConflictChoice::KeepRemote),
        true,
        &mut previews,
    )
    .await
    .unwrap();

    assert_eq!(b_root.read("c.txt"), b"remote version");
    assert_eq!(summary.conflicts_resolved, 1);
    assert_eq!(summary.pending, 0);
    assert_eq!(summary.deleted_files, 1);
    assert_eq!(summary.verify_diff, 0);
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert_eq!(
        engine_b
            .store()
            .trash_entries(mapping, false)
            .unwrap()
            .len(),
        1
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn conflict_keep_both_archives_local_version() {
    let (mut engine_b, _a_root, b_root, mapping, a_session, b_session, serve) =
        conflict_setup("keep-both").await;

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        Some(ConflictChoice::KeepBoth),
        true,
        &mut previews,
    )
    .await
    .unwrap();

    assert_eq!(b_root.read("c.txt"), b"remote version");
    assert_eq!(summary.archived_conflicts, 1);
    assert_eq!(summary.conflicts_resolved, 1);
    assert_eq!(summary.pending, 0);
    assert_eq!(summary.verify_diff, 0);
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert!(
        engine_b
            .store()
            .trash_entries(mapping, true)
            .unwrap()
            .is_empty(),
        "KeepBoth 归档到 conflicts，不写回收站"
    );
    let conflicts = b_root.path.join(".localsync").join("conflicts");
    let archived: Vec<PathBuf> = fs::read_dir(conflicts)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(archived.len(), 1);
    assert!(archived[0].join("c.txt").exists());
    assert_eq!(
        fs::read(archived[0].join("c.txt")).unwrap(),
        b"local version"
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn conflict_keep_local_is_pending_and_never_overwritten() {
    let (mut engine_b, _a_root, b_root, mapping, a_session, b_session, serve) =
        conflict_setup("keep-local").await;

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        Some(ConflictChoice::KeepLocal),
        true,
        &mut previews,
    )
    .await
    .unwrap();

    assert_eq!(b_root.read("c.txt"), b"local version");
    assert_eq!(summary.pending, 1);
    assert_eq!(summary.conflicts_resolved, 1);
    assert_eq!(summary.verify_diff, 0, "待定项不计入校验差异");
    assert_eq!(summary.terminal, SyncTerminal::Pending);
    let baseline = engine_b
        .store()
        .baseline(mapping, key("c.txt").as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(baseline.status, localsync_store::BaselineStatus::Pending);

    // 再次同步仍按冲突处理，不会把待定项静默覆盖。
    let second = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(b_root.read("c.txt"), b"local version");
    assert_eq!(second.pending, 1);
    assert_eq!(second.terminal, SyncTerminal::Pending);

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unresolved_conflict_is_pending_and_not_overwritten() {
    let (mut engine_b, _a_root, b_root, mapping, a_session, b_session, serve) =
        conflict_setup("unresolved").await;

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(b_root.read("c.txt"), b"local version");
    assert_eq!(summary.pending, 1);
    assert_eq!(summary.conflicts_resolved, 0);
    assert_eq!(summary.terminal, SyncTerminal::Pending);
    assert_eq!(
        engine_b.store().trash_entries(mapping, true).unwrap().len(),
        0
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

async fn conflict_setup(
    label: &str,
) -> (
    Engine,
    TempDir,
    TempDir,
    MappingId,
    Arc<Session>,
    Arc<Session>,
    tokio::task::JoinHandle<()>,
) {
    let a_endpoint = endpoint(label);
    let b_endpoint = endpoint(&format!("{label}-peer"));
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new(&format!("{label}-source"));
    let b_root = TempDir::new(&format!("{label}-target"));
    a_root.write("c.txt", b"remote version");
    b_root.write("c.txt", b"local version");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    (
        engine_b, a_root, b_root, mapping, a_session, b_session, serve,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn g3_cancel_aborts_before_any_write() {
    let a_endpoint = endpoint("g3");
    let b_endpoint = endpoint("g3-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("g3-source");
    let b_root = TempDir::new("g3-target");
    a_root.write("remote.txt", b"source");
    b_root.write("local.txt", b"local");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let result = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        None,
        false,
        &mut previews,
    )
    .await;
    assert!(matches!(result, Err(EngineError::SyncCancelled)));
    assert_eq!(previews.len(), 1);
    assert_eq!(b_root.read("local.txt"), b"local");
    assert!(!b_root.exists("remote.txt"), "取消后不得执行任何写操作");
    assert!(
        engine_b
            .store()
            .trash_entries(mapping, true)
            .unwrap()
            .is_empty()
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn g3_thresholds_use_first_sync_and_deletion_counts() {
    let a_endpoint = endpoint("g3-threshold");
    let b_endpoint = endpoint("g3-threshold-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("g3-threshold-source");
    let b_root = TempDir::new("g3-threshold-target");
    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    // 先造一条成功的严格同步记录，去掉"首次"触发条件。
    let log = engine_b
        .store_mut()
        .begin_sync(
            mapping,
            generate_session_id().unwrap(),
            *b_id.as_bytes(),
            SyncMode::Strict,
            true,
            0,
        )
        .unwrap();
    engine_b
        .store_mut()
        .finish_sync(
            log,
            localsync_store::SyncStatus::Consistent,
            Some(0),
            None,
            1,
        )
        .unwrap();

    // 101 个本机独有条目 → 超过 100 阈值。
    for index in 0..101 {
        b_root.write(&format!("local-{index:03}.txt"), b"local");
    }

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(previews.len(), 1);
    assert!(!previews[0].first_strict_sync);
    assert_eq!(previews[0].deletions.len(), 101);
    assert_eq!(summary.deleted_files, 101);
    assert_eq!(summary.terminal, SyncTerminal::Consistent);

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn type_change_keep_remote_replaces_file_with_directory() {
    let a_endpoint = endpoint("type");
    let b_endpoint = endpoint("type-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("type-source");
    let b_root = TempDir::new("type-target");
    a_root.write("node/child.txt", b"child");
    b_root.write("node", b"i am a file");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        Some(ConflictChoice::KeepRemote),
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(summary.terminal, SyncTerminal::Consistent, "{summary:?}");
    assert_eq!(summary.verify_diff, 0);
    assert_eq!(b_root.read("node/child.txt"), b"child");
    assert_eq!(
        engine_b
            .store()
            .trash_entries(mapping, false)
            .unwrap()
            .len(),
        1,
        "旧文件必须先入回收站"
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn trash_can_be_restored_with_original_content() {
    let a_endpoint = endpoint("restore");
    let b_endpoint = endpoint("restore-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("restore-source");
    let b_root = TempDir::new("restore-target");
    b_root.write("keep.txt", b"my precious");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert!(!b_root.exists("keep.txt"));

    let entry = engine_b
        .store()
        .trash_entries(mapping, false)
        .unwrap()
        .remove(0);
    let (original, trashed) = decode(&entry);
    localsync_fs::restore_from_trash(&b_root.path, &original, &trashed).unwrap();
    engine_b
        .store_mut()
        .mark_trash_restored(entry.trash_id, 1)
        .unwrap();
    assert_eq!(b_root.read("keep.txt"), b"my precious");

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn expired_trash_is_cleaned_on_next_sync() {
    let a_endpoint = endpoint("expire");
    let b_endpoint = endpoint("expire-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("expire-source");
    let b_root = TempDir::new("expire-target");
    b_root.write("old.txt", b"old");
    b_root.write("new.txt", b"new");
    a_root.write("new.txt", b"new");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let old_ms = 1_000_i64;
    let moved = localsync_fs::move_to_trash(&b_root.path, &path("old.txt"), old_ms).unwrap();
    let original = platform::encode_path(&moved.original_relative).unwrap();
    let trashed = platform::encode_path(&moved.trash_relative).unwrap();
    engine_b
        .store_mut()
        .record_trash(
            &localsync_store::NewTrashEntry {
                mapping_id: mapping,
                original_path: &original,
                path_key: key("old.txt").as_bytes(),
                kind: moved.kind,
                size: moved.size,
                hash: Some(localsync_proto::Digest::from_bytes(
                    *blake3::hash(b"old").as_bytes(),
                )),
                trash_path: &trashed,
                deleted_at: old_ms,
            },
            None,
        )
        .unwrap();
    let trashed_path = platform::decode_path(&trashed).unwrap();
    assert!(b_root.path.join(&trashed_path).exists());

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert!(
        !b_root.path.join(&trashed_path).exists(),
        "过期文件必须被清理"
    );
    assert!(
        engine_b.store().trash_entry(1).unwrap().is_none(),
        "过期清理后索引行必须删除"
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_strict_sync_keeps_only_the_smaller_device_direction() {
    let a_endpoint = endpoint("arb-a");
    let b_endpoint = endpoint("arb-b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    assert_ne!(a_id, b_id, "设备 ID 必须不同");
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("arb-source-a");
    let b_root = TempDir::new("arb-source-b");
    a_root.write("a.txt", b"only a");
    b_root.write("b.txt", b"only b");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let a_future = async {
        let mut previews = Vec::new();
        let result = run_sync(
            &mut engine_a,
            &a_session,
            mapping,
            SyncMode::Strict,
            &HashMap::new(),
            None,
            true,
            &mut previews,
        )
        .await;
        match result {
            Ok(summary) => {
                let _ = a_session
                    .send_message(&Msg::Bye(Bye {
                        reason: ByeReason::SessionEnd,
                    }))
                    .await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                a_session.close();
                Ok::<_, EngineError>((true, summary))
            }
            Err(error) if is_busy(&error) => {
                // 败方退让后继续服务赢家的拉取，直到收到 Bye。
                let served = engine_a.serve(&a_session).await;
                a_session.close();
                if let Err(error) = served
                    && !is_connection_closed(&error)
                {
                    return Err(error);
                }
                Ok((false, PullSummary::default()))
            }
            Err(error) => Err(error),
        }
    };

    let b_future = async {
        let mut previews = Vec::new();
        let result = run_sync(
            &mut engine_b,
            &b_session,
            mapping,
            SyncMode::Strict,
            &HashMap::new(),
            None,
            true,
            &mut previews,
        )
        .await;
        match result {
            Ok(summary) => {
                let _ = b_session
                    .send_message(&Msg::Bye(Bye {
                        reason: ByeReason::SessionEnd,
                    }))
                    .await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                b_session.close();
                Ok::<_, EngineError>((true, summary))
            }
            Err(error) if is_busy(&error) => {
                let served = engine_b.serve(&b_session).await;
                b_session.close();
                if let Err(error) = served
                    && !is_connection_closed(&error)
                {
                    return Err(error);
                }
                Ok((false, PullSummary::default()))
            }
            Err(error) => Err(error),
        }
    };

    let (a_result, b_result) = tokio::join!(a_future, b_future);
    let (a_won, a_summary) = a_result.unwrap();
    let (b_won, b_summary) = b_result.unwrap();
    assert_ne!(a_won, b_won, "两端必须恰好有一方保留方向");

    if a_id < b_id {
        assert!(a_won, "设备 ID 较小的一方必须保留方向");
        assert_eq!(a_summary.terminal, SyncTerminal::Consistent);
        assert_eq!(b_summary.terminal, SyncTerminal::Consistent);
        assert_eq!(a_root.read("b.txt"), b"only b");
        assert!(!a_root.exists("a.txt"));
        assert_eq!(b_root.read("b.txt"), b"only b", "败方不得被同步");
    } else {
        assert!(b_won, "设备 ID 较小的一方必须保留方向");
        assert_eq!(b_summary.terminal, SyncTerminal::Consistent);
        assert_eq!(b_root.read("a.txt"), b"only a");
        assert!(!b_root.exists("b.txt"));
        assert_eq!(a_root.read("a.txt"), b"only a", "败方不得被同步");
    }
}

/// 一方发起同步；若被对端 `Busy` 拒绝则转入服务模式，直到胜方结束会话。
/// 返回 `(是否保留方向, 终局摘要)`。
async fn race_direction(
    engine: &mut Engine,
    session: &Arc<Session>,
    mapping: MappingId,
    mode: SyncMode,
) -> Result<(bool, PullSummary), EngineError> {
    let mut previews = Vec::new();
    let result = run_sync(
        engine,
        session,
        mapping,
        mode,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await;
    match result {
        Ok(summary) => {
            let _ = session
                .send_message(&Msg::Bye(Bye {
                    reason: ByeReason::SessionEnd,
                }))
                .await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            session.close();
            Ok((true, summary))
        }
        Err(error) if is_busy(&error) => {
            let served = engine.serve(session).await;
            session.close();
            if let Err(error) = served
                && !is_connection_closed(&error)
            {
                return Err(error);
            }
            Ok((false, PullSummary::default()))
        }
        Err(error) => Err(error),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_loose_sync_arbitrates_one_direction() {
    let a_endpoint = endpoint("arb-loose-a");
    let b_endpoint = endpoint("arb-loose-b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    assert_ne!(a_id, b_id, "设备 ID 必须不同");
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("loose-arb-a");
    let b_root = TempDir::new("loose-arb-b");
    a_root.write("a.txt", b"only a");
    b_root.write("b.txt", b"only b");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let (a_result, b_result) = tokio::join!(
        race_direction(&mut engine_a, &a_session, mapping, SyncMode::Loose),
        race_direction(&mut engine_b, &b_session, mapping, SyncMode::Loose),
    );
    let (a_won, a_summary) = a_result.unwrap();
    let (b_won, b_summary) = b_result.unwrap();
    assert_ne!(a_won, b_won, "两端必须恰好有一方保留方向");

    if a_id < b_id {
        assert!(a_won, "设备 ID 较小的一方必须保留方向");
        assert_eq!(a_summary.terminal, SyncTerminal::Consistent);
        assert_eq!(a_summary.verify_diff, 0);
        assert_eq!(a_root.read("a.txt"), b"only a", "宽松模式保留本机独有文件");
        assert_eq!(a_root.read("b.txt"), b"only b");
        assert_eq!(b_root.read("b.txt"), b"only b");
        assert!(!b_root.exists("a.txt"), "败方不得被同步");
    } else {
        assert!(b_won, "设备 ID 较小的一方必须保留方向");
        assert_eq!(b_summary.terminal, SyncTerminal::Consistent);
        assert_eq!(b_summary.verify_diff, 0);
        assert_eq!(b_root.read("a.txt"), b"only a");
        assert_eq!(b_root.read("b.txt"), b"only b", "宽松模式保留本机独有文件");
        assert_eq!(a_root.read("a.txt"), b"only a");
        assert!(!a_root.exists("b.txt"), "败方不得被同步");
    }
}

fn is_busy(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::PeerFault {
            code: localsync_proto::FaultCode::Busy,
            ..
        } | EngineError::StrictBusy { .. }
    )
}

fn is_connection_closed(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::Transport(
            localsync_transport::TransportError::Read { .. }
                | localsync_transport::TransportError::ConnectionLost { .. }
        )
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn type_change_keep_local_leaves_the_directory_pending() {
    let a_endpoint = endpoint("type-local");
    let b_endpoint = endpoint("type-local-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("type-local-source");
    let b_root = TempDir::new("type-local-target");
    a_root.write("node", b"remote file");
    b_root.write("node/child.txt", b"local child");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        Some(ConflictChoice::KeepLocal),
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(summary.pending, 1);
    assert_eq!(summary.verify_diff, 0, "待定的类型冲突不计入校验");
    assert_eq!(summary.terminal, SyncTerminal::Pending);
    assert_eq!(b_root.read("node/child.txt"), b"local child");
    assert!(
        engine_b
            .store()
            .pending_keys(mapping)
            .unwrap()
            .iter()
            .any(|stored| stored == key("node").as_bytes())
    );

    // 未重新选择前，下一轮仍是待定，不会被源端文件覆盖。
    let second = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(second.terminal, SyncTerminal::Pending);
    assert_eq!(b_root.read("node/child.txt"), b"local child");

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn strict_sync_trashes_nested_local_only_entries_files_first() {
    let a_endpoint = endpoint("nested");
    let b_endpoint = endpoint("nested-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("nested-source");
    let b_root = TempDir::new("nested-target");
    b_root.write("dir/child.txt", b"child");
    b_root.write("dir/sub/leaf.txt", b"leaf");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(summary.terminal, SyncTerminal::Consistent, "{summary:?}");
    assert_eq!(summary.verify_diff, 0);
    assert!(!b_root.exists("dir"));
    let trash = engine_b.store().trash_entries(mapping, false).unwrap();
    // 两个文件 + 子目录 + 顶层目录；目录不重复计数，子目录先于顶层目录。
    assert_eq!(summary.deleted_files, 2);
    assert_eq!(summary.deleted_dirs, 2);
    assert_eq!(trash.len(), 4);
    for entry in trash {
        let (_, trashed) = decode(&entry);
        assert!(b_root.path.join(trashed).exists(), "回收站内容必须完整");
    }

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn first_strict_sync_confirms_direction_even_without_deletions() {
    let a_endpoint = endpoint("first-strict");
    let b_endpoint = endpoint("first-strict-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("first-strict-source");
    let b_root = TempDir::new("first-strict-target");
    a_root.write("remote.txt", b"from source");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(previews.len(), 1, "首次严格同步必须确认方向");
    assert!(previews[0].first_strict_sync);
    assert!(previews[0].deletions.is_empty());
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert_eq!(b_root.read("remote.txt"), b"from source");

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn local_single_side_change_is_overwritten_and_trashed() {
    let a_endpoint = endpoint("local-change");
    let b_endpoint = endpoint("local-change-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("local-change-source");
    let b_root = TempDir::new("local-change-target");
    a_root.write("a.txt", b"v1");
    b_root.write("a.txt", b"v1");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();

    // 只有本机改动：源端仍是唯一真值，旧版先入回收站。
    b_root.write("a.txt", b"v2-local");
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Loose,
        &HashMap::new(),
        None,
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(b_root.read("a.txt"), b"v1");
    assert_eq!(summary.deleted_files, 1);
    assert_eq!(summary.conflicts_resolved, 0, "单方修改不是冲突");
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    let trash = engine_b.store().trash_entries(mapping, false).unwrap();
    let (_, trashed) = decode(&trash[0]);
    assert_eq!(fs::read(b_root.path.join(trashed)).unwrap(), b"v2-local");

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn type_change_keep_remote_trashes_directory_before_writing_file() {
    let a_endpoint = endpoint("type-dir");
    let b_endpoint = endpoint("type-dir-peer");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("type-dir-source");
    let b_root = TempDir::new("type-dir-target");
    a_root.write("node", b"i am a file");
    b_root.write("node/child.txt", b"child");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut previews = Vec::new();
    let summary = run_sync(
        &mut engine_b,
        &b_session,
        mapping,
        SyncMode::Strict,
        &HashMap::new(),
        Some(ConflictChoice::KeepRemote),
        true,
        &mut previews,
    )
    .await
    .unwrap();
    assert_eq!(summary.terminal, SyncTerminal::Consistent, "{summary:?}");
    assert_eq!(summary.verify_diff, 0);
    assert_eq!(b_root.read("node"), b"i am a file");
    assert!(!b_root.exists("node/child.txt"));
    let trash = engine_b.store().trash_entries(mapping, false).unwrap();
    assert_eq!(trash.len(), 1, "整个旧目录作为一个回收站条目");
    assert_eq!(trash[0].kind, localsync_proto::EntryKind::Dir);
    let (_, trashed) = decode(&trash[0]);
    assert_eq!(
        fs::read(b_root.path.join(trashed).join("child.txt")).unwrap(),
        b"child"
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}
