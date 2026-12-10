//! M5 传输引擎：端到端拉取、续传、断线保留临时文件、路径校验。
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

use localsync_engine::{Engine, PullProgress, generate_session_id};
use localsync_identity::Identity;
use localsync_platform as platform;
use localsync_proto::{
    Bye, ByeReason, Capabilities, DeviceId, MappingId, Msg, PathBytes, PeerName, SyncMode,
};
use localsync_store::{BaselineStatus, NewDevice, Store, TrustState};
use localsync_transport::{PeerEndpoint, Session};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let unique = format!(
            "localsync-m5-{label}-{}-{}-{}",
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
        .union(Capabilities::PIPELINED_TRANSFER)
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

fn mtime_ns(path: &Path) -> i64 {
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    match modified.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX),
        Err(error) => -i64::try_from(error.duration().as_nanos()).unwrap_or(i64::MAX),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn pull_creates_files_directories_mtime_and_baselines() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("source");
    let b_root = TempDir::new("target");
    a_root.write("hello.txt", b"hello world");
    a_root.write("nested/two.bin", &[0xab; 4096]);
    a_root.write("empty.txt", b"");
    a_root.write(".localsync/trash/ignored.txt", b"ignored");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let source_mtime = mtime_ns(&a_root.path.join("hello.txt"));
    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut seen = 0_u64;
    let mut saw_overall = false;
    let mut progress = |update: PullProgress| {
        seen = seen.max(update.received);
        assert!(update.received <= update.total);
        if update.files_total > 0 {
            saw_overall = true;
            assert!(update.file_index < update.files_total);
            assert!(update.bytes_done <= update.bytes_total);
        }
    };
    let summary = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();

    assert_eq!(summary.pulled_files, 3);
    assert_eq!(summary.created_dirs, 1);
    assert_eq!(summary.pulled_bytes, 11 + 4096);
    assert_eq!(summary.deleted_files, 0);
    assert_eq!(summary.deleted_dirs, 0);
    assert!(seen > 0);
    assert!(saw_overall, "执行同步时必须上报整体文件 / 字节进度");

    assert_eq!(b_root.read("hello.txt"), b"hello world");
    assert_eq!(b_root.read("nested/two.bin"), vec![0xab; 4096]);
    assert_eq!(b_root.read("empty.txt"), b"");
    assert!(!b_root.path.join(".localsync/trash/ignored.txt").exists());
    assert!(
        (mtime_ns(&b_root.path.join("hello.txt")) - source_mtime).abs() <= 1_000_000,
        "mtime 必须保留"
    );

    let hello_key = PathBytes::from_utf8("hello.txt")
        .unwrap()
        .key(platform::path_style());
    let baseline = engine_b
        .store()
        .baseline(mapping, hello_key.as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(baseline.size, 11);
    assert_eq!(baseline.status, BaselineStatus::Synced);
    assert_eq!(
        baseline.hash,
        localsync_proto::Digest::from_bytes(*blake3::hash(b"hello world").as_bytes())
    );

    // 第二轮：本机已与源端一致，零拉取。
    let mut progress = |_| {};
    let second = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(second.pulled_files, 0);
    assert_eq!(second.pulled_bytes, 0);
    assert_eq!(second.created_dirs, 0);

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn already_identical_files_get_a_baseline_without_transfer() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("same-source");
    let b_root = TempDir::new("same-target");
    a_root.write("same.txt", b"same content");
    b_root.write("same.txt", b"same content");

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut progress = |_| {};
    let summary = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(summary.pulled_files, 0, "内容一致不应传输");
    let key = PathBytes::from_utf8("same.txt")
        .unwrap()
        .key(platform::path_style());
    let baseline = engine_b
        .store()
        .baseline(mapping, key.as_bytes())
        .unwrap()
        .expect("内容一致的文件也必须留下基线");
    assert_eq!(
        baseline.hash,
        localsync_proto::Digest::from_bytes(*blake3::hash(b"same content").as_bytes())
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn overwrite_refreshes_hash_cache_so_identical_files_are_not_replaced_again() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("stale-source");
    let b_root = TempDir::new("stale-target");
    // 两端初始内容与 mtime 相同：缓存行 (size, mtime) 会与目标端旧文件一致。
    // 源端随后改成同长度内容并还原 mtime（模拟保留时间戳的写入），强制重哈希
    // 让源端清单反映新内容；目标端若不在覆盖后刷新缓存，下一轮会拿旧哈希
    // 把已经一致的文件判成“对方已更新”并再次替换。
    let stamp = 1_700_000_000_123_456_700_i64;
    a_root.write("note.txt", b"version one");
    b_root.write("note.txt", b"version one");
    platform::set_mtime(&a_root.path.join("note.txt"), stamp).unwrap();
    platform::set_mtime(&b_root.path.join("note.txt"), stamp).unwrap();

    let mut engine_a = engine(b_id);
    engine_a.set_force_rehash(true);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut progress = |_| {};
    let first = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(first.pulled_files, 0, "内容一致不应传输");

    a_root.write("note.txt", b"version two");
    platform::set_mtime(&a_root.path.join("note.txt"), stamp).unwrap();

    let second = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(second.pulled_files, 1);
    assert_eq!(second.deleted_files, 1, "覆盖前旧版必须入回收站");
    assert_eq!(b_root.read("note.txt"), b"version two");
    assert_eq!(
        second.verify_diff, 0,
        "覆盖后两端内容一致，校验不应再有差异"
    );
    assert_eq!(second.terminal, localsync_engine::SyncTerminal::Consistent);

    let key = PathBytes::from_utf8("note.txt")
        .unwrap()
        .key(platform::path_style());
    let directory = engine_b
        .store()
        .mapping(mapping)
        .unwrap()
        .unwrap()
        .local_directory_id
        .unwrap();
    let cached = engine_b
        .store()
        .hash_cache_get(directory, key.as_bytes())
        .unwrap()
        .expect("拉取落盘必须刷新哈希缓存");
    assert_eq!(
        cached.hash,
        localsync_proto::Digest::from_bytes(*blake3::hash(b"version two").as_bytes())
    );

    // 第三轮：两端内容已一致，不得再次替换或产生校验差异。
    let third = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(third.pulled_files, 0, "内容一致后不得再次替换");
    assert_eq!(third.deleted_files, 0);
    assert_eq!(third.verify_diff, 0);
    assert_eq!(third.terminal, localsync_engine::SyncTerminal::Consistent);

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn resumed_pull_reuses_temp_prefix_and_verifies_full_hash() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("resume-source");
    let b_root = TempDir::new("resume-target");
    let content: Vec<u8> = (0..8 * 1024 * 1024)
        .map(|index| (index % 251) as u8)
        .collect();
    a_root.write("big.bin", &content);

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    // 模拟上一次中断留下的临时文件。
    let path = PathBytes::from_utf8("big.bin").unwrap();
    let target = localsync_fs::PullTarget::prepare(&b_root.path, mapping, &path).unwrap();
    fs::write(target.temp(), &content[..3 * 1024 * 1024]).unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut progress = |_| {};
    let summary = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();

    assert_eq!(summary.pulled_files, 1);
    assert_eq!(summary.resumed_files, 1);
    assert_eq!(summary.pulled_bytes, content.len() as u64 - 3 * 1024 * 1024);
    assert_eq!(b_root.read("big.bin"), content);
    assert!(!target.temp().exists());

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bad_resume_prefix_is_detected_and_retried_from_scratch() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("bad-prefix-source");
    let b_root = TempDir::new("bad-prefix-target");
    let content: Vec<u8> = (0..2 * 1024 * 1024)
        .map(|index| (index % 241) as u8)
        .collect();
    a_root.write("file.bin", &content);

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let path = PathBytes::from_utf8("file.bin").unwrap();
    let target = localsync_fs::PullTarget::prepare(&b_root.path, mapping, &path).unwrap();
    fs::write(target.temp(), vec![0x00; 1024 * 1024]).unwrap();

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });

    let mut progress = |_| {};
    let summary = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();

    assert_eq!(summary.pulled_files, 1);
    assert_eq!(summary.resumed_files, 0, "前缀不符后应从 0 重传");
    assert_eq!(b_root.read("file.bin"), content);
    assert!(!target.temp().exists());

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn interrupted_pull_leaves_no_half_target_and_resumes() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());
    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;

    let a_root = TempDir::new("interrupt-source");
    let b_root = TempDir::new("interrupt-target");
    let content: Vec<u8> = (0..4 * 1024 * 1024)
        .map(|index| (index % 239) as u8)
        .collect();
    a_root.write("file.bin", &content);

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
        engine_a
    });

    // 收到 1 MiB 后强制断开，模拟传输中断（强杀时磁盘上的状态相同：
    // 目标路径不存在，临时文件保留）。
    let close_session = Arc::clone(&b_session);
    let mut progress = move |update: PullProgress| {
        if update.received >= 1024 * 1024 {
            close_session.close();
        }
    };
    let result = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await;
    assert!(result.is_err(), "断开连接后拉取必须失败");
    assert!(
        !b_root.path.join("file.bin").exists(),
        "目标路径不得出现半文件"
    );
    let temp_dir = b_root
        .path
        .join(".localsync")
        .join("tmp")
        .join(mapping.to_hex());
    let temps: Vec<PathBuf> = fs::read_dir(&temp_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(temps.len(), 1, "必须保留一个可续传的临时文件");
    assert!(fs::metadata(&temps[0]).unwrap().len() > 0);

    let mut engine_a = tokio::time::timeout(Duration::from_secs(5), serve)
        .await
        .unwrap()
        .unwrap();

    // 重连后继续：从临时文件长度续传，最终内容完整。
    let (a_session2, b_session2) = connect(&a_endpoint, &b_endpoint).await;
    let serve_session = Arc::clone(&a_session2);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });
    let mut progress = |_| {};
    let summary = engine_b
        .pull_mapping(
            &b_session2,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(summary.pulled_files, 1);
    assert_eq!(summary.resumed_files, 1);
    assert_eq!(b_root.read("file.bin"), content);

    close(&a_session2, &b_session2).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), serve).await;
}

#[test]
fn malicious_paths_never_escape_the_mapping_root() {
    let root = TempDir::new("fuzz-root");
    let mapping = MappingId::from_bytes([7; 16]);

    let structural: &[&[u8]] = &[
        b"",
        b"/absolute",
        b"../escape",
        b"a/../../escape",
        b"a/./b",
        b"a//b",
        b"a/",
        b"a\\b",
        b"nul\0byte",
        b"control\x01byte",
    ];
    for bytes in structural {
        assert!(
            PathBytes::new(localsync_proto::PathEncoding::Raw, bytes.to_vec()).is_err(),
            "结构非法路径必须被解码拒绝：{bytes:?}"
        );
    }

    // 伪随机字节：能被 `PathBytes` 接受的路径，准备出的目标必须仍在根内。
    let mut state = 0x1234_5678_9abc_def0_u64;
    let mut accepted = 0;
    for _ in 0..2000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let len = (state % 48) as usize;
        let mut bytes = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            bytes.push((state >> 33) as u8);
        }
        let Ok(path) = PathBytes::new(localsync_proto::PathEncoding::Raw, bytes) else {
            continue;
        };
        accepted += 1;
        match localsync_fs::PullTarget::prepare(&root.path, mapping, &path) {
            Ok(target) => {
                assert!(
                    target
                        .target()
                        .starts_with(fs::canonicalize(&root.path).unwrap()),
                    "路径 {} 逃出了映射根",
                    path.display_lossy()
                );
            }
            Err(_) => {
                // Windows 兼容检查 / 符号链接 / 路径过长等拒绝也是安全结果。
            }
        }
    }
    assert!(accepted > 0, "随机语料至少要有一个被接受的路径");
}

#[test]
fn session_id_generation_is_random() {
    let first = generate_session_id().unwrap();
    let second = generate_session_id().unwrap();
    assert_ne!(first, second);
}

fn temp_len(root: &Path, mapping: MappingId) -> u64 {
    let dir = root.join(".localsync").join("tmp").join(mapping.to_hex());
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.metadata().ok())
            .map(|metadata| metadata.len())
            .sum(),
        Err(_) => 0,
    }
}

fn file_hash(path: &Path) -> blake3::Hash {
    use std::io::Read as _;

    let mut file = fs::File::open(path).unwrap();
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    hasher.finalize()
}

/// 1 GiB 手动验收：中断两次后继续，内容哈希完整。
///
/// `cargo test -p localsync-engine --test m5_transfer --offline -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "1 GiB 手动验收，耗时较长"]
async fn one_gib_interrupted_twice_then_completes() {
    let a_endpoint = endpoint("a");
    let b_endpoint = endpoint("b");
    let (a_id, b_id) = (a_endpoint.device_id(), b_endpoint.device_id());

    let a_root = TempDir::new("gib-source");
    let b_root = TempDir::new("gib-target");
    let size = 1024_u64 * 1024 * 1024;
    let chunk = vec![0x5a_u8; 1024 * 1024];
    {
        use std::io::Write as _;
        let mut file = fs::File::create(a_root.path.join("one-gib.bin")).unwrap();
        let mut written = 0_u64;
        while written < size {
            let want = usize::try_from((size - written).min(chunk.len() as u64)).unwrap();
            file.write_all(&chunk[..want]).unwrap();
            written += want as u64;
        }
    }

    let mut engine_a = engine(b_id);
    let mut engine_b = engine(a_id);
    let mapping = setup_mapping(&mut engine_a, &mut engine_b, a_id, b_id, &a_root, &b_root);

    let target_path = b_root.path.join("one-gib.bin");
    for round in 1..=2_u32 {
        let resume_len = temp_len(&b_root.path, mapping);
        assert!(resume_len < size, "第 {round} 轮开始前不应已经完成");
        let stop_at = (resume_len + 64 * 1024 * 1024).min(size - 1024 * 1024);

        let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;
        let serve_session = Arc::clone(&a_session);
        let serve = tokio::spawn(async move {
            let _ = engine_a.serve(&serve_session).await;
            engine_a
        });

        let close_session = Arc::clone(&b_session);
        let mut progress = move |update: PullProgress| {
            if update.received >= stop_at {
                close_session.close();
            }
        };
        let result = engine_b
            .pull_mapping(
                &b_session,
                mapping,
                SyncMode::Loose,
                &HashMap::new(),
                None,
                &mut progress,
            )
            .await;
        assert!(result.is_err(), "第 {round} 轮应当被中断");
        assert!(!target_path.exists(), "目标路径不得出现半文件");
        engine_a = tokio::time::timeout(Duration::from_secs(5), serve)
            .await
            .unwrap()
            .unwrap();
        let after = temp_len(&b_root.path, mapping);
        assert!(after > resume_len, "第 {round} 轮必须有写入进展");
        println!("第 {round} 轮中断：临时文件 {after} 字节");
    }

    let (a_session, b_session) = connect(&a_endpoint, &b_endpoint).await;
    let serve_session = Arc::clone(&a_session);
    let serve = tokio::spawn(async move {
        let _ = engine_a.serve(&serve_session).await;
    });
    let mut progress = |_| {};
    let summary = engine_b
        .pull_mapping(
            &b_session,
            mapping,
            SyncMode::Loose,
            &HashMap::new(),
            None,
            &mut progress,
        )
        .await
        .unwrap();
    assert_eq!(summary.pulled_files, 1);
    assert_eq!(summary.resumed_files, 1);
    assert_eq!(fs::metadata(&target_path).unwrap().len(), size);

    assert_eq!(
        file_hash(&target_path),
        file_hash(&a_root.path.join("one-gib.bin"))
    );

    close(&a_session, &b_session).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), serve).await;
}
