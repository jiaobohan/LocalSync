//! M7 预演 / 执行拆分：预演零用户数据写入、取消释放严格方向、执行按预演快照应用冲突选择。
//!
//! 全部走 127.0.0.1 的真实 QUIC；源端与目标端都是临时目录。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    collections::HashMap,
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::UNIX_EPOCH,
};

use localsync_diff::ConflictChoice;
use localsync_engine::{CompareMode, Engine, EngineError, SyncTerminal, generate_session_id};
use localsync_identity::Identity;
use localsync_platform as platform;
use localsync_proto::{Capabilities, DeviceId, MappingId, PathBytes, PathKey, PeerName, SyncMode};
use localsync_store::{NewDevice, Store, SyncStatus, TrustState};
use localsync_transport::{PeerEndpoint, Session};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let unique = format!(
            "localsync-m7-{label}-{}-{}-{}",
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

fn path(text: &str) -> PathBytes {
    PathBytes::from_utf8(text).unwrap()
}

fn key(text: &str) -> PathKey {
    path(text).key(platform::path_style())
}

/// 源端 a 提供服务，目标端 b 预演 / 执行。
async fn setup() -> (TempDir, TempDir, Engine, MappingId, Arc<Session>) {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("source");
    let b_root = TempDir::new("target");
    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    tokio::spawn(async move {
        let _ = engine_a.serve(&a_session).await;
    });
    (a_root, b_root, engine_b, mapping, b_session)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn preview_writes_nothing_and_execute_applies_choices() {
    let (source, target, mut engine, mapping, session) = setup().await;
    source.write("remote.txt", b"from source");
    source.write("same.txt", b"same");
    source.write("conflict.txt", b"source version");
    target.write("same.txt", b"same");
    target.write("local.txt", b"local only");
    target.write("conflict.txt", b"local version");

    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Strict)
        .await
        .unwrap();

    let summary = prepared.plan_summary();
    assert_eq!(summary.local_only, 1);
    assert_eq!(summary.remote_only, 1);
    assert_eq!(summary.different, 1);
    assert_eq!(summary.same, 1);
    assert_eq!(summary.trashes, 1);
    assert_eq!(summary.pulls, 1);
    assert_eq!(summary.conflicts, 1);
    assert_eq!(prepared.total_entries, 3);

    let preview = prepared.delete_preview().expect("首次严格同步必须确认");
    assert!(preview.first_strict_sync);
    assert_eq!(preview.deletions, vec![path("local.txt")]);

    // 预演不写用户数据：目标目录原样，回收站为空。
    assert!(target.exists("local.txt"));
    assert_eq!(target.read("conflict.txt"), b"local version");
    assert!(!target.exists("remote.txt"));
    assert!(
        engine
            .store()
            .trash_entries(mapping, false)
            .unwrap()
            .is_empty()
    );

    let mut choices = HashMap::new();
    choices.insert(key("conflict.txt"), ConflictChoice::KeepRemote);
    let log_id = engine
        .store_mut()
        .begin_sync(
            mapping,
            generate_session_id().unwrap(),
            [0_u8; 32],
            SyncMode::Strict,
            true,
            0,
        )
        .unwrap();
    let mut progress = |_| {};
    let summary = engine
        .execute_sync(
            &session,
            prepared,
            &choices,
            None,
            Some(log_id),
            &mut progress,
        )
        .await
        .unwrap();
    engine
        .store_mut()
        .finish_sync(log_id, SyncStatus::Consistent, Some(0), None, 1)
        .unwrap();

    // local.txt 严格删除 + conflict.txt 旧版覆盖前入回收站。
    assert_eq!(summary.deleted_files, 2);
    assert_eq!(summary.pulled_files, 2);
    assert_eq!(summary.conflicts_resolved, 1);
    assert_eq!(summary.verify_diff, 0);
    assert_eq!(summary.terminal, SyncTerminal::Consistent);

    assert_eq!(target.read("conflict.txt"), b"source version");
    assert_eq!(target.read("remote.txt"), b"from source");
    assert!(!target.exists("local.txt"));

    let mut originals: Vec<Vec<u8>> = engine
        .store()
        .trash_entries(mapping, false)
        .unwrap()
        .into_iter()
        .map(|entry| entry.original_path)
        .collect();
    originals.sort();
    let mut expected = vec![
        platform::encode_path(std::path::Path::new("local.txt")).unwrap(),
        platform::encode_path(std::path::Path::new("conflict.txt")).unwrap(),
    ];
    expected.sort();
    assert_eq!(originals, expected);

    // 租约已释放，第二轮预演不再需要确认，执行零动作。
    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Strict)
        .await
        .unwrap();
    assert!(!prepared.first_strict_sync);
    assert!(prepared.delete_preview().is_none());
    assert_eq!(prepared.plan_summary().trashes, 0);
    let summary = engine
        .execute_sync(
            &session,
            prepared,
            &HashMap::new(),
            None,
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert_eq!(summary.deleted_files, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cancelled_preview_releases_strict_lease_and_writes_nothing() {
    let (source, target, mut engine, mapping, session) = setup().await;
    source.write("remote.txt", b"from source");
    target.write("local.txt", b"local only");

    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Strict)
        .await
        .unwrap();
    assert!(prepared.delete_preview().is_some());

    // 预演期间严格方向被占用。
    match engine
        .prepare_sync(&session, mapping, SyncMode::Strict)
        .await
    {
        Err(EngineError::StrictBusy { .. }) => {}
        other => panic!("同一映射的第二次严格预演应被拒绝，实际 {other:?}"),
    }

    engine.cancel_sync(&prepared);
    assert!(target.exists("local.txt"));
    assert!(!target.exists("remote.txt"));
    assert!(
        engine
            .store()
            .trash_entries(mapping, false)
            .unwrap()
            .is_empty()
    );

    // 取消后可以重新预演。
    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Strict)
        .await
        .unwrap();
    engine.cancel_sync(&prepared);
}

/// 宽松预演同样占用方向租约，取消后释放；避免双方同时拉取。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn loose_preview_holds_and_releases_sync_direction() {
    let (source, _target, mut engine, mapping, session) = setup().await;
    source.write("remote.txt", b"from source");

    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Loose)
        .await
        .unwrap();
    match engine
        .prepare_sync(&session, mapping, SyncMode::Loose)
        .await
    {
        Err(EngineError::StrictBusy { .. }) => {}
        other => panic!("宽松预演期间第二次预演应被拒绝，实际 {other:?}"),
    }
    engine.cancel_sync(&prepared);
    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Loose)
        .await
        .unwrap();
    engine.cancel_sync(&prepared);
}

/// 宿主在等待预演时丢弃 future，拿不到 `PreparedSync`，必须用 `abort_prepare`
/// 释放方向租约；否则同一目录的下一次严格预演会一直 `StrictBusy`。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn abort_prepare_releases_strict_lease_without_prepared_result() {
    let (source, _target, mut engine, mapping, session) = setup().await;
    source.write("remote.txt", b"from source");

    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Strict)
        .await
        .unwrap();
    // 模拟宿主丢弃 future：没有 PreparedSync 可交给 cancel_sync。
    drop(prepared);
    engine.abort_prepare(mapping, SyncMode::Strict);

    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Strict)
        .await
        .unwrap();
    engine.cancel_sync(&prepared);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn loose_preview_never_deletes_and_needs_no_confirmation() {
    let (source, target, mut engine, mapping, session) = setup().await;
    source.write("remote.txt", b"from source");
    target.write("local.txt", b"local only");

    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Loose)
        .await
        .unwrap();
    let summary = prepared.plan_summary();
    assert_eq!(summary.retains, 1);
    assert_eq!(summary.pulls, 1);
    assert_eq!(summary.trashes, 0);
    assert!(prepared.delete_preview().is_none());

    let mut progress = |_| {};
    let summary = engine
        .execute_sync(
            &session,
            prepared,
            &HashMap::new(),
            None,
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(summary.retained_local, 1);
    assert_eq!(summary.deleted_files, 0);
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert!(target.exists("local.txt"));
    assert_eq!(target.read("remote.txt"), b"from source");
}

/// 「按名称判断变化」：同路径同类型即一致，不拉取、不写基线；切回哈希口径后
/// 内容差异仍然可见（按名称口径不会把未核对的内容写成"一致版本"）。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn name_only_preview_skips_content_and_never_writes_a_baseline() {
    let (source, target, mut engine, mapping, session) = setup().await;
    // 同大小、不同内容：默认口径是冲突，按名称口径是一致。
    source.write("note.txt", b"source version");
    target.write("note.txt", b"local version!");

    let prepared = engine
        .prepare_sync_with(&session, mapping, SyncMode::Loose, CompareMode::NameOnly)
        .await
        .unwrap();
    let summary = prepared.plan_summary();
    assert_eq!(summary.same, 1);
    assert_eq!(summary.different, 0);
    assert_eq!(summary.conflicts, 0);
    assert_eq!(summary.pulls, 0);
    assert_eq!(prepared.compare, CompareMode::NameOnly);

    let mut progress = |_| {};
    let summary = engine
        .execute_sync(
            &session,
            prepared,
            &HashMap::new(),
            None,
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(summary.pulled_files, 0);
    assert_eq!(summary.compare, CompareMode::NameOnly);
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert_eq!(target.read("note.txt"), b"local version!");
    assert!(
        engine
            .store()
            .baseline(mapping, key("note.txt").as_bytes())
            .unwrap()
            .is_none(),
        "按名称口径不得写基线"
    );

    // 切回哈希口径：没有基线 + 内容不同 → 冲突，证明统计口径没有被污染。
    let prepared = engine
        .prepare_sync(&session, mapping, SyncMode::Loose)
        .await
        .unwrap();
    assert_eq!(prepared.plan_summary().conflicts, 1);
    assert_eq!(prepared.compare, CompareMode::Hash);
}

/// 按名称口径只放宽「双方同路径」的判等：镜像模式下仅本机存在的文件仍然入回收站，
/// 会话日志记录本次未校验内容。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn name_only_strict_still_trashes_local_only_files() {
    let (source, target, mut engine, mapping, session) = setup().await;
    source.write("note.txt", b"source version");
    target.write("note.txt", b"local version!");
    target.write("local-only.txt", b"keep me");

    let prepared = engine
        .prepare_sync_with(&session, mapping, SyncMode::Strict, CompareMode::NameOnly)
        .await
        .unwrap();
    let summary = prepared.plan_summary();
    assert_eq!(summary.same, 1, "同路径文件按名称视为一致");
    assert_eq!(summary.conflicts, 0);
    assert_eq!(summary.trashes, 1, "仅本机存在的条目仍要删除");
    assert!(prepared.delete_preview().is_some(), "首次严格同步仍要确认");

    let log_id = engine
        .store_mut()
        .begin_sync(
            mapping,
            generate_session_id().unwrap(),
            [0_u8; 32],
            SyncMode::Strict,
            false,
            0,
        )
        .unwrap();
    let mut progress = |_| {};
    let summary = engine
        .execute_sync(
            &session,
            prepared,
            &HashMap::new(),
            None,
            Some(log_id),
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(summary.compare, CompareMode::NameOnly);
    assert_eq!(summary.deleted_files, 1);
    assert_eq!(summary.terminal, SyncTerminal::Consistent);
    assert!(!target.exists("local-only.txt"));
    assert_eq!(target.read("note.txt"), b"local version!");
    assert_eq!(
        engine.store().trash_entries(mapping, false).unwrap().len(),
        1
    );
    assert!(
        !engine
            .store()
            .sync_log(log_id)
            .unwrap()
            .unwrap()
            .content_verified,
        "按名称会话必须在 sync_log 中标注未校验内容"
    );
}
