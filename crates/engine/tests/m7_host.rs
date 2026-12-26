//! M7 用户面宿主：命令 / 事件通道驱动的双端配对、映射对账与宽松同步。
//!
//! 不依赖 mDNS（`HostConfig.discovery = false`），两端用 `127.0.0.1` 直连，
//! 与 UI 使用同一条命令 / 事件通道。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use localsync_engine::{
    CompareMode, ConflictChoice, HostCommand, HostConfig, HostEvent, HostHandle, HostTarget,
    MappingView, PreviewClass, SyncTerminalView, TrashStateView,
};
use localsync_proto::{Bye, ByeReason, Msg, PeerName, SyncMode};
use localsync_store::{Store, SyncStatus};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "localsync-m7-host-{label}-{}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let path = std::env::temp_dir().join(unique);
    fs::create_dir_all(&path).unwrap();
    path
}

fn host(data_dir: &Path, name: &str) -> HostHandle {
    host_with_ttl(data_dir, name, Duration::from_secs(60))
}

fn host_with_ttl(data_dir: &Path, name: &str, pair_request_ttl: Duration) -> HostHandle {
    HostHandle::spawn(HostConfig {
        data_dir: data_dir.to_path_buf(),
        peer_name: PeerName::new(name).unwrap(),
        listen: "127.0.0.1:0".parse().unwrap(),
        discovery: false,
        pair_request_ttl,
    })
    .unwrap()
}

async fn wait_for(
    handle: &mut HostHandle,
    label: &str,
    predicate: impl Fn(&HostEvent) -> bool,
) -> HostEvent {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(15), handle.next_event())
            .await
            .unwrap_or_else(|_| panic!("等待 {label} 超时"))
            .expect("宿主已停止");
        if predicate(&event) {
            return event;
        }
        if let HostEvent::Error { detail } = &event {
            panic!("等待 {label} 时宿主报错：{detail}");
        }
    }
}

/// 请求一组回收站条目的可恢复状态；返回按行 ID 索引的结果。
async fn classify(
    handle: &mut HostHandle,
    trash_ids: &[i64],
) -> std::collections::HashMap<i64, TrashStateView> {
    handle.send(HostCommand::TrashClassify {
        trash_ids: trash_ids.to_vec(),
    });
    let event = wait_for(handle, "回收站状态校验", |event| {
        matches!(event, HostEvent::TrashStates { .. })
    })
    .await;
    let HostEvent::TrashStates { states } = event else {
        unreachable!();
    };
    states
        .into_iter()
        .map(|state| (state.trash_id, state.state))
        .collect()
}

fn mappings(event: &HostEvent) -> Option<&[MappingView]> {
    match event {
        HostEvent::Mappings(mappings) => Some(mappings),
        _ => None,
    }
}

async fn pair(a: &mut HostHandle, b: &mut HostHandle) {
    let a_addr = a.listen_addr();
    // A 无需任何“等待配对”命令：未配对入站连接直接登记为待处理请求。
    b.send(HostCommand::Pair {
        target: HostTarget::Direct(a_addr),
    });

    let request = wait_for(a, "A 的配对请求", |event| {
        matches!(event, HostEvent::PairRequest { .. })
    })
    .await;
    let HostEvent::PairRequest { code: code_a, .. } = request else {
        unreachable!();
    };
    let code_b = wait_for(b, "B 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let HostEvent::PairCode { code: code_b, .. } = code_b else {
        unreachable!();
    };
    assert_eq!(code_a, code_b, "同一条连接派生的短码必须一致");

    a.send(HostCommand::PairRespond { accept: true });
    b.send(HostCommand::PairRespond { accept: true });

    wait_for(a, "A 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    wait_for(b, "B 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
}

/// 本地 UDP 延迟代理：把客户端发往代理地址的报文转发给宿主，宿主回包延迟
/// 指定时间后再交给客户端；返回代理地址与“宿主已回出首个握手包”的信号。
async fn delaying_udp_proxy(
    target: SocketAddr,
    delay: Duration,
) -> (SocketAddr, tokio::sync::oneshot::Receiver<()>) {
    let client_socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let upstream_socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let proxy_addr = client_socket.local_addr().unwrap();
    let client_addr = Arc::new(Mutex::new(None::<SocketAddr>));
    let (server_replied_tx, server_replied_rx) = tokio::sync::oneshot::channel();

    let client_to_upstream = {
        let client_socket = Arc::clone(&client_socket);
        let upstream_socket = Arc::clone(&upstream_socket);
        let client_addr = Arc::clone(&client_addr);
        tokio::spawn(async move {
            let mut buf = vec![0_u8; 65535];
            loop {
                let (len, source) = client_socket.recv_from(&mut buf).await.unwrap();
                *client_addr.lock().unwrap() = Some(source);
                upstream_socket.send_to(&buf[..len], target).await.unwrap();
            }
        })
    };
    let upstream_to_client = {
        let client_socket = Arc::clone(&client_socket);
        let upstream_socket = Arc::clone(&upstream_socket);
        let client_addr = Arc::clone(&client_addr);
        tokio::spawn(async move {
            let mut buf = vec![0_u8; 65535];
            let mut server_replied_tx = Some(server_replied_tx);
            loop {
                let (len, _) = upstream_socket.recv_from(&mut buf).await.unwrap();
                if let Some(tx) = server_replied_tx.take() {
                    let _ = tx.send(());
                }
                let Some(destination) = *client_addr.lock().unwrap() else {
                    continue;
                };
                tokio::time::sleep(delay).await;
                client_socket
                    .send_to(&buf[..len], destination)
                    .await
                    .unwrap();
            }
        })
    };
    // 测试结束前代理任务随运行时一起回收。
    tokio::spawn(async move {
        let _ = (client_to_upstream.await, upstream_to_client.await);
    });
    (proxy_addr, server_replied_rx)
}

async fn connect(handle: &mut HostHandle, addr: std::net::SocketAddr) {
    handle.send(HostCommand::Connect {
        target: HostTarget::Direct(addr),
    });
    let event = wait_for(
        handle,
        "连接建立",
        |event| matches!(event, HostEvent::Connected(connection) if connection.trusted),
    )
    .await;
    let HostEvent::Connected(connection) = event else {
        unreachable!();
    };
    assert!(connection.outbound, "主动拨号端必须标记为出站会话");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn hosts_pair_and_sync_over_the_channel() {
    let a_data = temp_dir("data-a");
    let b_data = temp_dir("data-b");
    let a_root = temp_dir("root-a");
    let b_root = temp_dir("root-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    pair(&mut a, &mut b).await;

    // A 创建映射并把 root-a 授权给 B。
    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    // B 连接 A：对账后应出现待接受镜像。
    let a_addr = a.listen_addr();
    connect(&mut b, a_addr).await;
    let event = wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    assert!(mappings(&event).is_some());

    // B 接受映射。
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;

    fs::write(a_root.join("remote.txt"), b"from source").unwrap();
    fs::write(b_root.join("local.txt"), b"local only").unwrap();

    // 预演：只读，目标目录不变。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "B 的预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    assert_eq!(preview.mapping_id, mapping_id);
    assert_eq!(preview.counts.remote_only, 1);
    assert_eq!(preview.counts.retains, 1);
    assert!(preview.confirmation.is_none(), "宽松模式不需要删除确认");
    assert!(!b_root.join("remote.txt").exists(), "预演不得写盘");

    // 执行：拉取 remote.txt，保留 local.txt。
    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    let event = wait_for(&mut b, "B 的同步结束", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.mapping_id, mapping_id);
    assert_eq!(summary.terminal, SyncTerminalView::Consistent);
    assert_eq!(summary.pulled_files, 1);
    assert_eq!(summary.deleted_files, 0);
    assert_eq!(fs::read(b_root.join("remote.txt")).unwrap(), b"from source");
    assert_eq!(fs::read(b_root.join("local.txt")).unwrap(), b"local only");

    // 再检查一次变化：内容已一致的 remote.txt 计入 same，但不得出现在差异列表里。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "B 的第二次预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    assert_eq!(preview.counts.same, 1, "remote.txt 应计入无变化");
    assert!(
        preview
            .items
            .iter()
            .all(|item| item.class != PreviewClass::Same),
        "未变化文件不得进入预演差异列表"
    );
    assert_eq!(preview.items.len(), 1, "只剩本机独有项：{preview:?}");
    assert_eq!(preview.items[0].class, PreviewClass::LocalOnly);

    // 断开后两端都应收到会话结束；主动断开方的文案要能区分“本机主动”与“对端结束”。
    b.send(HostCommand::Disconnect);
    let event = wait_for(&mut b, "B 断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    let HostEvent::Disconnected { detail, .. } = event else {
        unreachable!();
    };
    assert_eq!(detail, "本机主动断开");
    let event = wait_for(&mut a, "A 会话结束", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    let HostEvent::Disconnected { detail, .. } = event else {
        unreachable!();
    };
    assert_eq!(detail, "对端结束会话");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn browse_reads_peer_tree_before_local_root_is_chosen() {
    let a_data = temp_dir("browse-data-a");
    let b_data = temp_dir("browse-data-b");
    let a_root = temp_dir("browse-root-a");
    let b_root = temp_dir("browse-root-b");

    fs::create_dir_all(a_root.join("docs/nested")).unwrap();
    fs::write(a_root.join("readme.txt"), b"root file").unwrap();
    fs::write(a_root.join("docs/nested/note.txt"), b"nested file").unwrap();

    let mut a = host(&a_data, "browse-a");
    let mut b = host(&b_data, "browse-b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    // B 只连接、不选择本机目录：浏览是只读的，不应被 accepted 拦住。
    connect(&mut b, a.listen_addr()).await;
    let event = wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    assert!(mappings(&event).unwrap()[0].root.is_none());

    b.send(HostCommand::BrowseMapping { mapping_id });
    let event = wait_for(
        &mut b,
        "B 浏览对方目录",
        |event| matches!(event, HostEvent::RemoteFiles(view) if view.mapping_id == mapping_id),
    )
    .await;
    let HostEvent::RemoteFiles(view) = event else {
        unreachable!();
    };
    assert!(view.error.is_none(), "浏览不应失败：{view:?}");

    let find = |text: &str| {
        view.entries
            .iter()
            .find(|entry| entry.path == Path::new(text))
            .unwrap_or_else(|| panic!("清单缺少 {text}：{:?}", view.entries))
    };
    assert_eq!(find("readme.txt").kind, localsync_proto::EntryKind::File);
    assert_eq!(find("readme.txt").size, 9);
    assert_eq!(find("docs").kind, localsync_proto::EntryKind::Dir);
    assert_eq!(find("docs/nested").kind, localsync_proto::EntryKind::Dir);
    assert_eq!(
        find("docs/nested/note.txt").kind,
        localsync_proto::EntryKind::File
    );

    // 浏览不写本机目录；B 仍未选择目标目录。
    assert_eq!(
        fs::read_dir(&b_root).unwrap().count(),
        0,
        "浏览不得向本机目标目录写入任何文件"
    );

    b.send(HostCommand::Disconnect);
    wait_for(&mut b, "B 断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn ignore_rules_skip_a_subtree_and_survive_preview_execute() {
    let a_data = temp_dir("ignore-data-a");
    let b_data = temp_dir("ignore-data-b");
    let a_root = temp_dir("ignore-root-a");
    let b_root = temp_dir("ignore-root-b");

    fs::create_dir_all(a_root.join("cache")).unwrap();
    fs::write(a_root.join("keep.txt"), b"keep").unwrap();
    fs::write(a_root.join("cache2.txt"), b"prefix sibling").unwrap();
    fs::write(a_root.join("cache/secret.bin"), b"secret").unwrap();

    let mut a = host(&a_data, "ignore-a");
    let mut b = host(&b_data, "ignore-b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    connect(&mut b, a.listen_addr()).await;
    wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;

    // 在文件结构面板选中 "cache"：规则随 Mappings 事件回到界面。
    b.send(HostCommand::SetIgnore {
        mapping_id,
        paths: vec![PathBuf::from("cache")],
        ignored: true,
    });
    let event = wait_for(&mut b, "忽略规则落库", |event| {
        mappings(event).is_some_and(|list| {
            list.iter().any(|mapping| {
                mapping.mapping_id == mapping_id
                    && mapping
                        .ignored_paths
                        .iter()
                        .any(|rule| rule.path == Path::new("cache"))
            })
        })
    })
    .await;
    let ignored_key = mappings(&event)
        .unwrap()
        .iter()
        .find(|mapping| mapping.mapping_id == mapping_id)
        .unwrap()
        .ignored_paths[0]
        .path_key
        .clone();
    assert_eq!(ignored_key.as_bytes(), b"cache");

    // 预演：cache 及其子项不出现，前缀相同的 cache2.txt 不受影响。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "忽略后的预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    let paths: Vec<String> = preview
        .items
        .iter()
        .map(|item| item.path.display().to_string())
        .collect();
    assert!(
        paths
            .iter()
            .all(|path| path != "cache" && !path.starts_with("cache/")),
        "被忽略子树不得进入预演：{paths:?}"
    );
    assert!(paths.iter().any(|path| path == "keep.txt"));
    assert!(paths.iter().any(|path| path == "cache2.txt"));

    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    let event = wait_for(&mut b, "忽略后的执行", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.terminal, SyncTerminalView::Consistent);
    assert_eq!(fs::read(b_root.join("keep.txt")).unwrap(), b"keep");
    assert_eq!(
        fs::read(b_root.join("cache2.txt")).unwrap(),
        b"prefix sibling"
    );
    assert!(!b_root.join("cache").exists(), "被忽略目录不得被创建");

    // 取消忽略后重新计算：同一棵子树恢复为可拉取。
    b.send(HostCommand::SetIgnore {
        mapping_id,
        paths: vec![PathBuf::from("cache")],
        ignored: false,
    });
    wait_for(&mut b, "取消忽略", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.ignored_paths.is_empty())
        })
    })
    .await;
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "取消忽略后的预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    assert!(
        preview
            .items
            .iter()
            .any(|item| item.path == Path::new("cache/secret.bin")),
        "取消忽略后子项必须重新出现在预演中：{:?}",
        preview.items
    );
    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    wait_for(&mut b, "取消忽略后的执行", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    assert_eq!(
        fs::read(b_root.join("cache/secret.bin")).unwrap(),
        b"secret"
    );

    // 一条命令可同时提交多条规则；取消时同样按路径批量删除。
    b.send(HostCommand::SetIgnore {
        mapping_id,
        paths: vec![PathBuf::from("cache"), PathBuf::from("keep.txt")],
        ignored: true,
    });
    wait_for(&mut b, "批量忽略", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.ignored_paths.len() == 2)
        })
    })
    .await;
    b.send(HostCommand::SetIgnore {
        mapping_id,
        paths: vec![PathBuf::from("cache"), PathBuf::from("keep.txt")],
        ignored: false,
    });
    wait_for(&mut b, "批量取消忽略", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.ignored_paths.is_empty())
        })
    })
    .await;

    b.send(HostCommand::Disconnect);
    wait_for(&mut b, "B 断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn name_filters_skip_same_name_entries_across_all_mappings() {
    let a_data = temp_dir("name-filter-a");
    let b_data = temp_dir("name-filter-b");
    let a_root = temp_dir("name-filter-root-a");
    let b_root = temp_dir("name-filter-root-b");
    fs::create_dir_all(a_root.join("nested")).unwrap();
    fs::create_dir_all(b_root.join("local-only")).unwrap();
    fs::write(a_root.join("keep.txt"), b"keep").unwrap();
    fs::write(a_root.join("nested/drop.tmp"), b"remote skip").unwrap();
    fs::write(b_root.join("local-only/drop.tmp"), b"local skip").unwrap();

    let mut a = host(&a_data, "alpha");
    let mut b = host(&b_data, "beta");
    ready(&mut a).await;
    ready(&mut b).await;
    pair(&mut a, &mut b).await;

    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    connect(&mut b, a.listen_addr()).await;
    wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Strict,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;

    // 名称必须是单个文件名：带路径分隔符的输入直接报可读错误，不落库。
    b.send(HostCommand::AddNameFilter {
        name: "nested/drop.tmp".to_owned(),
    });
    let event = loop {
        let event = tokio::time::timeout(Duration::from_secs(15), b.next_event())
            .await
            .expect("等待非法过滤名称错误超时")
            .expect("宿主已停止");
        if matches!(event, HostEvent::Error { .. }) {
            break event;
        }
    };
    let HostEvent::Error { detail } = event else {
        unreachable!();
    };
    assert!(
        detail.contains("单个文件名"),
        "错误应说明过滤名称限制：{detail}"
    );

    // 过滤只落本机；对所有目录 / 映射生效，重复添加幂等。
    b.send(HostCommand::AddNameFilter {
        name: "drop.tmp".to_owned(),
    });
    let event = wait_for(&mut b, "添加名称过滤", |event| {
        matches!(event, HostEvent::NameFilters(list) if list == &vec!["drop.tmp".to_owned()])
    })
    .await;
    let HostEvent::NameFilters(list) = event else {
        unreachable!();
    };
    assert_eq!(list, vec!["drop.tmp".to_owned()]);

    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Strict,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "过滤后的严格预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    let paths: Vec<String> = preview
        .items
        .iter()
        .map(|item| item.path.display().to_string())
        .collect();
    assert_eq!(paths, ["keep.txt"], "同名文件与仅含它的父目录都不进入计划");
    assert_eq!(preview.counts.trashes, 0);

    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    let event = wait_for(&mut b, "过滤后的严格执行", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.terminal, SyncTerminalView::Consistent);
    assert_eq!(fs::read(b_root.join("keep.txt")).unwrap(), b"keep");
    assert!(
        !b_root.join("nested").exists(),
        "只含被过滤文件的源端目录不应被创建"
    );
    assert_eq!(
        fs::read(b_root.join("local-only/drop.tmp")).unwrap(),
        b"local skip",
        "严格模式不得删除本机同名文件或其父目录"
    );

    // 删除过滤后恢复为正常差异；重启仍保留/清理由 store 测试覆盖。
    b.send(HostCommand::RemoveNameFilter {
        name: "drop.tmp".to_owned(),
    });
    wait_for(
        &mut b,
        "移除名称过滤",
        |event| matches!(event, HostEvent::NameFilters(list) if list.is_empty()),
    )
    .await;
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Strict,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "移除过滤后的预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    let paths: Vec<String> = preview
        .items
        .iter()
        .map(|item| item.path.display().to_string())
        .collect();
    assert!(
        paths.iter().any(|path| path == "nested/drop.tmp"),
        "移除过滤后源端同名文件应重新进入预演：{paths:?}"
    );
    assert!(
        paths.iter().any(|path| path == "local-only/drop.tmp"),
        "移除过滤后本机同名文件应重新进入预演：{paths:?}"
    );

    b.send(HostCommand::Disconnect);
    let _ = wait_for(&mut b, "B 断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn inbound_side_can_preview_and_execute_over_the_same_session() {
    let a_data = temp_dir("duplex-a");
    let b_data = temp_dir("duplex-b");
    let a_root = temp_dir("duplex-root-a");
    let b_root = temp_dir("duplex-root-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    // A 创建共享并授权给 B；随后由 A 拨号，B 是入站一侧。
    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    connect(&mut a, b.listen_addr()).await;
    wait_for(
        &mut b,
        "B 的入站会话",
        |event| matches!(event, HostEvent::Connected(connection) if !connection.outbound),
    )
    .await;

    // 入站一侧在会话中接受映射：此后它可以作为拉取方。
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;

    fs::write(a_root.join("from-a.txt"), b"from outbound source").unwrap();

    // 旧实现只允许主动拨号端同步；这里验证入站端也能在同一会话上预演并执行。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "B 的入站预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    assert_eq!(preview.mapping_id, mapping_id);
    assert_eq!(preview.counts.remote_only, 1);
    assert!(!b_root.join("from-a.txt").exists(), "预演不得写盘");

    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    let event = wait_for(&mut b, "B 的入站同步结束", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.mapping_id, mapping_id);
    assert_eq!(summary.terminal, SyncTerminalView::Consistent);
    assert_eq!(summary.pulled_files, 1);
    assert_eq!(
        fs::read(b_root.join("from-a.txt")).unwrap(),
        b"from outbound source"
    );

    b.send(HostCommand::Disconnect);
    wait_for(&mut b, "B 主动断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    wait_for(&mut a, "A 收到会话结束", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn local_mapping_commands_work_during_inbound_service() {
    let a_data = temp_dir("local-inbound-a");
    let b_data = temp_dir("local-inbound-b");
    let b_root = temp_dir("local-inbound-root-b");
    let b_root_new = temp_dir("local-inbound-root-b-new");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    // A 主动拨号，B 处于入站服务状态。
    connect(&mut a, b.listen_addr()).await;
    wait_for(
        &mut b,
        "B 的入站会话",
        |event| matches!(event, HostEvent::Connected(connection) if !connection.outbound),
    )
    .await;

    // 入站服务期间仍可创建映射：命令不应等到会话结束才处理。
    let a_id = a.device_id();
    b.send(HostCommand::CreateMapping {
        peer: a_id,
        root: b_root.clone(),
    });
    let event = wait_for(&mut b, "入站期间创建映射", |event| {
        mappings(event).is_some_and(|list| list.len() == 1)
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    // 修改本机目录、撤销授权、删除也都走同一命令通道。
    b.send(HostCommand::ChangeMappingRoot {
        mapping_id,
        root: b_root_new.clone(),
    });
    wait_for(&mut b, "入站期间修改本机目录", |event| {
        mappings(event).is_some_and(|list| {
            list.iter().any(|mapping| {
                mapping.mapping_id == mapping_id
                    && mapping.root.as_deref() == Some(b_root_new.as_path())
            })
        })
    })
    .await;

    b.send(HostCommand::RevokeGrant { mapping_id });
    wait_for(&mut b, "入站期间撤销授权", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.grant_revoked)
        })
    })
    .await;

    b.send(HostCommand::DeleteMapping { mapping_id });
    wait_for(&mut b, "入站期间删除映射", |event| {
        mappings(event).is_some_and(|list| list.is_empty())
    })
    .await;

    // 入站侧主动断开也要立即生效，而不是排队到对端结束会话。
    b.send(HostCommand::Disconnect);
    wait_for(
        &mut b,
        "B 断开入站会话",
        |event| matches!(event, HostEvent::Disconnected { detail, .. } if detail == "本机主动断开"),
    )
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&b_root);
    let _ = fs::remove_dir_all(&b_root_new);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn local_shares_exist_without_peers_and_follow_new_pairings() {
    let a_data = temp_dir("share-a");
    let b_data = temp_dir("share-b");
    let a_root = temp_dir("share-root-a");
    let a_root_new = temp_dir("share-root-a-new");
    let b_root = temp_dir("share-root-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    // 没有任何配对设备时，共享目录也只保存在本机。
    a.send(HostCommand::CreateShare {
        root: a_root.clone(),
        name: "共享文档".to_owned(),
    });
    let event = wait_for(&mut a, "A 的本地共享", |event| {
        matches!(event, HostEvent::Directories(list) if list.len() == 1 && list[0].peer_count == 0)
    })
    .await;
    let HostEvent::Directories(list) = event else {
        unreachable!();
    };
    let share_id = list[0].directory_id;

    // 配对后自动为这台设备物化映射。
    pair(&mut a, &mut b).await;
    wait_for(&mut a, "配对后共享可见", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|share| share.directory_id == share_id && share.peer_count == 1 && share.mapping_count == 1))
    })
    .await;

    // B 连接 A 后发现待接受映射：接收端只看到共享目录名称。
    connect(&mut b, a.listen_addr()).await;
    let event = wait_for(&mut b, "B 的待接受映射", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.peer == a.device_id() && !mapping.accepted))
    })
    .await;
    let HostEvent::Mappings(list) = event else {
        unreachable!();
    };
    let pending = list
        .iter()
        .find(|mapping| mapping.peer == a.device_id() && !mapping.accepted)
        .expect("B 应看到待接受映射");
    assert_eq!(pending.name, "共享文档");
    assert!(
        !pending
            .root
            .as_ref()
            .is_some_and(|root| root.to_string_lossy().contains("share-root-a"))
    );

    // 同步模式由接收端在此时选择，创建端不再下发模式。
    b.send(HostCommand::AcceptMapping {
        mapping_id: pending.mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Strict,
    });
    wait_for(&mut b, "B 按自己的模式接受", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.mapping_id == pending.mapping_id && mapping.accepted && mapping.mode == SyncMode::Strict))
    })
    .await;

    b.send(HostCommand::Disconnect);
    wait_for(&mut b, "B 断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;

    // 会话结束后仍可直接改共享目录，更新所有物化映射。
    a.send(HostCommand::UpdateShare {
        share_id,
        root: a_root_new.clone(),
        name: "共享文档新".to_owned(),
    });
    wait_for(&mut a, "修改后的映射根", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().all(|mapping| mapping.root.as_deref() == Some(a_root_new.as_path())))
    })
    .await;
    wait_for(&mut a, "修改共享目录", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|share| share.directory_id == share_id && share.root == a_root_new))
    })
    .await;

    a.send(HostCommand::DeleteShare { share_id });
    wait_for(
        &mut a,
        "删除后的映射",
        |event| matches!(event, HostEvent::Mappings(list) if list.is_empty()),
    )
    .await;
    wait_for(
        &mut a,
        "删除共享",
        |event| matches!(event, HostEvent::Directories(list) if list.is_empty()),
    )
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&a_root_new);
    let _ = fs::remove_dir_all(&b_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn untrusted_peer_is_rejected() {
    let a_data = temp_dir("reject-a");
    let b_data = temp_dir("reject-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    b.send(HostCommand::Connect {
        target: HostTarget::Direct(a.listen_addr()),
    });
    wait_for(
        &mut b,
        "未配对被拒绝",
        |event| matches!(event, HostEvent::Error { detail } if detail.contains("配对")),
    )
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn connecting_to_an_offline_peer_reports_timeout_before_idle_limit() {
    let b_data = temp_dir("offline-b");
    let mut b = host(&b_data, "b");
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    // 黑洞端口：占住一个 UDP 端口但永不回应，等价于对端已离线（发出去的报文
    // 有去无回），且不会因 ICMP 端口不可达让错误提前到达，结果稳定是超时。
    let black_hole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = black_hole.local_addr().unwrap();

    let started = std::time::Instant::now();
    b.send(HostCommand::Connect {
        target: HostTarget::Direct(addr),
    });
    let event = wait_for(&mut b, "连接超时", |event| {
        assert!(
            !matches!(event, HostEvent::Connected(_)),
            "对端不在线时不得报告已连接"
        );
        matches!(event, HostEvent::Error { .. })
    })
    .await;
    let HostEvent::Error { detail } = event else {
        unreachable!();
    };
    assert!(
        detail.contains("离线"),
        "错误文案要指出对端可能已离线：{detail}"
    );
    assert!(
        !detail.contains("timed out"),
        "不得把 QUIC 英文原因直接抛给用户：{detail}"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(30),
        "不能等到 QUIC 空闲上限（60 s）才给结论：{elapsed:?}"
    );

    drop(black_hole);
    drop(b);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn startup_reports_trash_counts_without_listing() {
    let data = temp_dir("trash-counts");
    let mut handle = host(&data, "counts");
    let event = wait_for(&mut handle, "启动回收站计数", |event| {
        matches!(event, HostEvent::TrashCounts { .. })
    })
    .await;
    let HostEvent::TrashCounts { pending } = event else {
        unreachable!();
    };
    assert_eq!(pending, 0, "空回收站启动时徽标计数为 0");
    handle.send(HostCommand::Shutdown);
    wait_for(&mut handle, "宿主停止", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    let _ = fs::remove_dir_all(&data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn strict_sync_trash_can_be_listed_and_restored_over_the_channel() {
    let a_data = temp_dir("trash-a");
    let b_data = temp_dir("trash-b");
    let a_root = temp_dir("trash-root-a");
    let b_root = temp_dir("trash-root-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    connect(&mut b, a.listen_addr()).await;
    wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;

    fs::write(a_root.join("remote.txt"), b"from source").unwrap();
    fs::write(b_root.join("local.txt"), b"local only").unwrap();
    fs::write(b_root.join("other.txt"), b"second local").unwrap();

    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Strict,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "B 的严格预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    let confirmation = preview.confirmation.expect("首次严格同步必须确认");
    assert!(confirmation.first_strict_sync);
    assert_eq!(confirmation.deletions.len(), 2);

    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    let event = wait_for(&mut b, "B 的严格同步结束", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.terminal, SyncTerminalView::Consistent);
    assert_eq!(summary.deleted_files, 2);
    assert!(!b_root.join("local.txt").exists());
    assert!(!b_root.join("other.txt").exists());

    b.send(HostCommand::TrashList {
        mapping_id: Some(mapping_id),
    });
    let event = wait_for(
        &mut b,
        "B 的回收站列表",
        |event| matches!(event, HostEvent::Trash { entries, .. } if !entries.is_empty()),
    )
    .await;
    let HostEvent::Trash { entries, .. } = event else {
        unreachable!();
    };
    assert_eq!(entries.len(), 2);
    let local = entries
        .iter()
        .find(|entry| entry.original == Path::new("local.txt"))
        .expect("local.txt 必须进入回收站");
    let other = entries
        .iter()
        .find(|entry| entry.original == Path::new("other.txt"))
        .expect("other.txt 必须进入回收站");
    assert!(
        entries
            .iter()
            .all(|entry| entry.state == TrashStateView::Unknown),
        "列表阶段不探测文件系统，状态按需校验"
    );
    let local_id = local.trash_id;
    let other_id = other.trash_id;
    let states = classify(&mut b, &[local_id, other_id]).await;
    assert_eq!(
        states.get(&local_id),
        Some(&TrashStateView::Restorable),
        "副本存在且原路径空闲时可恢复"
    );
    assert_eq!(states.get(&other_id), Some(&TrashStateView::Restorable));

    // 恢复目标重新出现后必须显示为不可恢复：界面据此禁用按钮并提示「目标已存在」。
    fs::write(b_root.join("local.txt"), b"blocker").unwrap();
    b.send(HostCommand::TrashList {
        mapping_id: Some(mapping_id),
    });
    let event = wait_for(
        &mut b,
        "B 的回收站列表（目标已存在）",
        |event| matches!(event, HostEvent::Trash { entries, .. } if !entries.is_empty()),
    )
    .await;
    let HostEvent::Trash { entries, .. } = event else {
        unreachable!();
    };
    assert_eq!(entries.len(), 2);
    let states = classify(&mut b, &[local_id, other_id]).await;
    assert_eq!(
        states.get(&local_id),
        Some(&TrashStateView::TargetOccupied),
        "恢复目标已存在时不得标记为可恢复"
    );
    assert_eq!(
        states.get(&other_id),
        Some(&TrashStateView::Restorable),
        "另一条未被占用的记录仍可恢复"
    );

    // 移走目标后恢复按钮必须重新可用。
    fs::remove_file(b_root.join("local.txt")).unwrap();
    b.send(HostCommand::TrashList {
        mapping_id: Some(mapping_id),
    });
    let event = wait_for(
        &mut b,
        "B 的回收站列表（目标已移走）",
        |event| matches!(event, HostEvent::Trash { entries, .. } if !entries.is_empty()),
    )
    .await;
    let HostEvent::Trash { entries, .. } = event else {
        unreachable!();
    };
    assert_eq!(entries.len(), 2);
    let states = classify(&mut b, &[local_id, other_id]).await;
    assert!(
        states
            .values()
            .all(|state| *state == TrashStateView::Restorable)
    );

    // 两条记录用同一条命令批量恢复。
    b.send(HostCommand::TrashRestore {
        trash_ids: vec![local_id, other_id],
    });
    let event = wait_for(
        &mut b,
        "B 的回收站撤销",
        |event| matches!(event, HostEvent::Trash { entries, .. } if entries.is_empty()),
    )
    .await;
    assert!(matches!(event, HostEvent::Trash { .. }));
    let event = wait_for(&mut b, "B 的回收站恢复结果", |event| {
        matches!(event, HostEvent::TrashRestored { .. })
    })
    .await;
    let HostEvent::TrashRestored {
        restored,
        failed,
        detail,
    } = event
    else {
        unreachable!();
    };
    assert_eq!((restored, failed), (2, 0));
    assert!(detail.is_none());
    assert_eq!(fs::read(b_root.join("local.txt")).unwrap(), b"local only");
    assert_eq!(fs::read(b_root.join("other.txt")).unwrap(), b"second local");

    // 一键清空：再制造一条回收站条目，用一条命令清空全部目录。
    fs::write(b_root.join("again.txt"), b"again").unwrap();
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Strict,
        compare: CompareMode::Hash,
    });
    wait_for(&mut b, "B 的二次严格预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    wait_for(&mut b, "B 的二次严格同步结束", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    assert!(!b_root.join("again.txt").exists());

    b.send(HostCommand::TrashEmpty { directory_id: None });
    let event = wait_for(&mut b, "B 的一键清空", |event| {
        matches!(event, HostEvent::TrashDeleted { .. })
    })
    .await;
    let HostEvent::TrashDeleted {
        deleted,
        failed,
        detail,
    } = event
    else {
        unreachable!();
    };
    assert_eq!((deleted, failed), (3, 0), "{detail:?}");
    b.send(HostCommand::TrashList { mapping_id: None });
    let event = wait_for(&mut b, "清空后的回收站列表", |event| {
        matches!(event, HostEvent::Trash { .. })
    })
    .await;
    let HostEvent::Trash { pending, entries } = event else {
        unreachable!();
    };
    assert!(entries.is_empty() && pending == 0, "清空后不得残留索引行");

    b.send(HostCommand::Disconnect);
    wait_for(&mut b, "B 断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn trusted_devices_are_reported_at_startup_and_after_pairing() {
    let a_data = temp_dir("trust-a");
    let b_data = temp_dir("trust-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");

    // 启动时信任列表为空，且不阻塞其他事件。
    let event = wait_for(&mut a, "A 的初始信任列表", |event| {
        matches!(event, HostEvent::Trusted(_))
    })
    .await;
    assert!(matches!(&event, HostEvent::Trusted(list) if list.is_empty()));
    let event = wait_for(&mut b, "B 的初始信任列表", |event| {
        matches!(event, HostEvent::Trusted(_))
    })
    .await;
    assert!(matches!(&event, HostEvent::Trusted(list) if list.is_empty()));

    pair(&mut a, &mut b).await;

    // 配对成功后双方都应收到含对端完整 ID 与展示名的信任列表（Paired 之后）。
    let event = wait_for(
        &mut a,
        "A 配对后的信任列表",
        |event| matches!(event, HostEvent::Trusted(list) if !list.is_empty()),
    )
    .await;
    let HostEvent::Trusted(list) = event else {
        unreachable!();
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].device_id, b.device_id());
    assert_eq!(list[0].name, "b");
    assert!(list[0].paired_at.is_some(), "配对时间必须入库");

    let event = wait_for(
        &mut b,
        "B 配对后的信任列表",
        |event| matches!(event, HostEvent::Trusted(list) if !list.is_empty()),
    )
    .await;
    let HostEvent::Trusted(list) = event else {
        unreachable!();
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].device_id, a.device_id());
    assert_eq!(list[0].name, "a");
    assert!(list[0].paired_at.is_some());

    // 建立一次会话后，信任列表应刷新最近连接时间与地址。
    connect(&mut b, a.listen_addr()).await;
    // 服务端收到的是入站会话；这里只验证信任列表的最近连接信息刷新。
    wait_for(
        &mut a,
        "A 的入站会话",
        |event| matches!(event, HostEvent::Connected(connection) if !connection.outbound),
    )
    .await;
    let event = wait_for(&mut b, "B 连接后的信任列表", |event| {
        matches!(event, HostEvent::Trusted(list) if list.iter().any(|device| device.last_seen_at.is_some()))
    })
    .await;
    let HostEvent::Trusted(list) = event else {
        unreachable!();
    };
    assert_eq!(list.len(), 1);
    assert!(list[0].last_addr.is_some());

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn device_name_change_reaches_the_peer_and_survives_restart() {
    let a_data = temp_dir("rename-a");
    let b_data = temp_dir("rename-b");
    let mut a = host(&a_data, "alpha");
    let mut b = host(&b_data, "beta");

    // 就绪事件带当前展示名：没有保存过时用配置里的默认值。
    let event = wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    let HostEvent::Ready { peer_name, .. } = event else {
        unreachable!();
    };
    assert_eq!(peer_name.as_str(), "alpha");

    pair(&mut a, &mut b).await;

    let renamed = PeerName::new("工作机").unwrap();
    a.send(HostCommand::SetDeviceName {
        name: renamed.clone(),
    });
    let event = wait_for(&mut a, "设备名更新", |event| {
        matches!(event, HostEvent::DeviceName(_))
    })
    .await;
    let HostEvent::DeviceName(name) = event else {
        unreachable!();
    };
    assert_eq!(name, renamed);

    // 对端在下一次握手（或连接已建立时的改名事件）里拿到新名字。
    b.send(HostCommand::Connect {
        target: HostTarget::Direct(a.listen_addr()),
    });
    let event = wait_for(
        &mut b,
        "B 连接",
        |event| matches!(event, HostEvent::Connected(connection) if connection.trusted),
    )
    .await;
    let HostEvent::Connected(connection) = event else {
        unreachable!();
    };
    assert_eq!(connection.name, "工作机");

    // 重启后优先用库里保存的名字，而不是配置默认值。
    a.shutdown();
    let mut restarted = host(&a_data, "alpha");
    let event = wait_for(&mut restarted, "重启就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    let HostEvent::Ready { peer_name, .. } = event else {
        unreachable!();
    };
    assert_eq!(peer_name.as_str(), "工作机");

    drop(restarted);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn conflict_choices_round_trip_through_the_channel() {
    let a_data = temp_dir("conflict-a");
    let b_data = temp_dir("conflict-b");
    let a_root = temp_dir("conflict-root-a");
    let b_root = temp_dir("conflict-root-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    connect(&mut b, a.listen_addr()).await;
    wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;

    fs::write(a_root.join("conflict.txt"), b"source version").unwrap();
    fs::write(a_root.join("remote.txt"), b"from source").unwrap();
    fs::write(b_root.join("conflict.txt"), b"local version").unwrap();

    // 按名称比较：同名同路径视为一致，冲突数为 0；该口径随命令透传到预演结果。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::NameOnly,
    });
    let event = wait_for(&mut b, "按名称预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    assert_eq!(preview.compare, CompareMode::NameOnly);
    assert_eq!(preview.counts.conflicts, 0);
    assert_eq!(preview.counts.same, 1);
    assert_eq!(preview.counts.pulls, 1);

    // 预演给出冲突项与可回传的归一化键。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "冲突预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    assert_eq!(preview.counts.conflicts, 1);
    let conflict = preview
        .items
        .iter()
        .find(|item| item.class == PreviewClass::DifferentBoth)
        .expect("预演应包含冲突项");
    assert!(!conflict.path_key.as_bytes().is_empty());

    // 逐路径选择保留对方；执行后该条目一致且冲突已解决。
    b.send(HostCommand::SyncExecute {
        choices: vec![(conflict.path_key.clone(), ConflictChoice::KeepRemote)],
        default_choice: None,
    });
    let event = wait_for(&mut b, "冲突同步结束", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.conflicts_resolved, 1);
    assert_eq!(summary.terminal, SyncTerminalView::Consistent);
    assert_eq!(
        fs::read(b_root.join("conflict.txt")).unwrap(),
        b"source version"
    );
    assert_eq!(fs::read(b_root.join("remote.txt")).unwrap(), b"from source");

    // 一致后再用按名称口径预演 / 执行：结果必须标注「未校验内容」。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::NameOnly,
    });
    wait_for(&mut b, "按名称复查", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    let event = wait_for(&mut b, "按名称同步结束", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.compare, CompareMode::NameOnly);
    assert_eq!(summary.terminal, SyncTerminalView::Consistent);

    b.send(HostCommand::Disconnect);
    wait_for(&mut b, "B 断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

async fn ready(handle: &mut HostHandle) {
    wait_for(handle, "就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
}

async fn start_request(requester: &mut HostHandle, target: &mut HostHandle) -> String {
    requester.send(HostCommand::Pair {
        target: HostTarget::Direct(target.listen_addr()),
    });
    let request = wait_for(target, "配对请求", |event| {
        matches!(event, HostEvent::PairRequest { .. })
    })
    .await;
    let HostEvent::PairRequest { code, .. } = request else {
        unreachable!();
    };
    let code_b = wait_for(requester, "发起方短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let HostEvent::PairCode { code: code_b, .. } = code_b else {
        unreachable!();
    };
    assert_eq!(code, code_b, "同一连接的短码必须一致");
    code
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declined_pair_request_closes_both_sides() {
    let a_data = temp_dir("decline-a");
    let b_data = temp_dir("decline-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    ready(&mut a).await;
    ready(&mut b).await;

    start_request(&mut b, &mut a).await;
    a.send(HostCommand::PairRespond { accept: false });

    let closed = wait_for(&mut a, "请求关闭", |event| {
        matches!(event, HostEvent::PairRequestClosed { .. })
    })
    .await;
    let HostEvent::PairRequestClosed { detail, .. } = closed else {
        unreachable!();
    };
    assert!(detail.contains("拒绝"), "详情应说明拒绝：{detail}");

    let failed = wait_for(&mut b, "配对失败", |event| {
        matches!(event, HostEvent::PairFailed { .. })
    })
    .await;
    let HostEvent::PairFailed { detail } = failed else {
        unreachable!();
    };
    assert!(detail.contains("拒绝"), "发起方应看到拒绝原因：{detail}");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_request_expires_and_notifies_both_sides() {
    let a_data = temp_dir("expire-a");
    let b_data = temp_dir("expire-b");
    let mut a = host_with_ttl(&a_data, "a", Duration::from_millis(500));
    let mut b = host(&b_data, "b");
    ready(&mut a).await;
    ready(&mut b).await;

    start_request(&mut b, &mut a).await;

    let closed = wait_for(&mut a, "请求超时", |event| {
        matches!(event, HostEvent::PairRequestClosed { .. })
    })
    .await;
    let HostEvent::PairRequestClosed { detail, .. } = closed else {
        unreachable!();
    };
    assert!(detail.contains("超时"), "详情应说明超时：{detail}");

    let failed = wait_for(&mut b, "配对失败", |event| {
        matches!(event, HostEvent::PairFailed { .. })
    })
    .await;
    let HostEvent::PairFailed { detail } = failed else {
        unreachable!();
    };
    assert!(detail.contains("超时"), "发起方应看到超时原因：{detail}");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn second_pair_request_is_busy_while_one_pending() {
    let a_data = temp_dir("busy-a");
    let b_data = temp_dir("busy-b");
    let c_data = temp_dir("busy-c");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    let mut c = host(&c_data, "c");
    ready(&mut a).await;
    ready(&mut b).await;
    ready(&mut c).await;

    start_request(&mut a, &mut b).await;

    c.send(HostCommand::Pair {
        target: HostTarget::Direct(b.listen_addr()),
    });
    let failed = wait_for(&mut c, "第二个请求被拒", |event| {
        matches!(event, HostEvent::PairFailed { .. })
    })
    .await;
    let HostEvent::PairFailed { detail } = failed else {
        unreachable!();
    };
    assert!(
        detail.contains("另一配对请求"),
        "应明确告知正在处理其他请求：{detail}"
    );

    drop(a);
    drop(b);
    drop(c);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&c_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_commands_work_while_pair_request_pending() {
    let a_data = temp_dir("pending-local-a");
    let b_data = temp_dir("pending-local-b");
    let root = temp_dir("pending-local-root");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    ready(&mut a).await;
    ready(&mut b).await;

    start_request(&mut a, &mut b).await;

    // 待处理请求不能阻塞本机命令。
    b.send(HostCommand::CreateShare {
        root: root.clone(),
        name: "pending-local".to_owned(),
    });
    let event = wait_for(
        &mut b,
        "待处理期间创建共享",
        |event| matches!(event, HostEvent::Directories(shares) if !shares.is_empty()),
    )
    .await;
    assert!(matches!(event, HostEvent::Directories(_)));

    b.send(HostCommand::PairRespond { accept: false });
    wait_for(&mut b, "请求关闭", |event| {
        matches!(event, HostEvent::PairRequestClosed { .. })
    })
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_request_closes_when_requester_cancels() {
    let a_data = temp_dir("cancel-a");
    let b_data = temp_dir("cancel-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    ready(&mut a).await;
    ready(&mut b).await;

    start_request(&mut b, &mut a).await;
    b.send(HostCommand::CancelPair);

    let failed = wait_for(&mut b, "配对取消", |event| {
        matches!(event, HostEvent::PairFailed { .. })
    })
    .await;
    let HostEvent::PairFailed { detail } = failed else {
        unreachable!();
    };
    assert!(detail.contains("取消"), "发起方应看到取消：{detail}");

    let closed = wait_for(&mut a, "请求关闭", |event| {
        matches!(event, HostEvent::PairRequestClosed { .. })
    })
    .await;
    let HostEvent::PairRequestClosed { detail, .. } = closed else {
        unreachable!();
    };
    assert!(
        detail.contains("取消") || detail.contains("断开"),
        "被动方应及时释放请求：{detail}"
    );

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passive_side_can_confirm_before_active_side() {
    let a_data = temp_dir("early-confirm-a");
    let b_data = temp_dir("early-confirm-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    ready(&mut a).await;
    ready(&mut b).await;

    start_request(&mut b, &mut a).await;

    // 被动端先确认并发送 PairConfirm；主动端此时还在等待本机确认。
    a.send(HostCommand::PairRespond { accept: true });
    tokio::time::sleep(Duration::from_millis(100)).await;
    b.send(HostCommand::PairRespond { accept: true });

    wait_for(&mut a, "A 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    wait_for(&mut b, "B 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn pairing_request_during_session_is_pending_and_can_be_accepted() {
    let a_data = temp_dir("busy-session-a");
    let b_data = temp_dir("busy-session-b");
    let c_data = temp_dir("busy-session-c");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    let mut c = host(&c_data, "c");
    ready(&mut a).await;
    ready(&mut b).await;
    ready(&mut c).await;

    pair(&mut a, &mut b).await;

    // B 主动连上 A，A 处于入站服务；此时 C 的配对请求仍登记为待处理，不打断会话。
    connect(&mut b, a.listen_addr()).await;
    wait_for(
        &mut a,
        "A 的入站会话",
        |event| matches!(event, HostEvent::Connected(connection) if !connection.outbound),
    )
    .await;

    c.send(HostCommand::Pair {
        target: HostTarget::Direct(a.listen_addr()),
    });
    let request = wait_for(&mut a, "会话期间的配对请求", |event| {
        matches!(event, HostEvent::PairRequest { .. })
    })
    .await;
    let HostEvent::PairRequest {
        peer, code: code_a, ..
    } = request
    else {
        unreachable!();
    };
    assert_eq!(peer, c.device_id());

    let code_c = wait_for(&mut c, "C 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let HostEvent::PairCode { code: code_c, .. } = code_c else {
        unreachable!();
    };
    assert_eq!(code_a, code_c, "会话中登记的配对请求短码必须一致");

    a.send(HostCommand::PairRespond { accept: true });
    c.send(HostCommand::PairRespond { accept: true });
    wait_for(&mut a, "A 与 C 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    wait_for(&mut c, "C 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;

    // 当前 A-B 会话不受影响：断开仍走正常的会话结束路径。
    a.send(HostCommand::Disconnect);
    let disconnected = wait_for(&mut a, "A 的会话断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    let HostEvent::Disconnected { detail, .. } = disconnected else {
        unreachable!();
    };
    assert!(detail.contains("本机主动断开"), "{detail}");

    drop(a);
    drop(b);
    drop(c);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&c_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_pair_attempts_converge_on_one_connection() {
    let a_data = temp_dir("simultaneous-a");
    let b_data = temp_dir("simultaneous-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    ready(&mut a).await;
    ready(&mut b).await;

    a.send(HostCommand::Pair {
        target: HostTarget::Direct(b.listen_addr()),
    });
    b.send(HostCommand::Pair {
        target: HostTarget::Direct(a.listen_addr()),
    });

    let code_a = wait_for(&mut a, "A 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let code_b = wait_for(&mut b, "B 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let (HostEvent::PairCode { code: code_a, .. }, HostEvent::PairCode { code: code_b, .. }) =
        (code_a, code_b)
    else {
        unreachable!();
    };
    assert_eq!(code_a, code_b, "同时发起时必须收敛到同一条连接");

    a.send(HostCommand::PairRespond { accept: true });
    b.send(HostCommand::PairRespond { accept: true });
    let paired_a = wait_for(&mut a, "A 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    let paired_b = wait_for(&mut b, "B 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    let (HostEvent::Paired { initiator: ia, .. }, HostEvent::Paired { initiator: ib, .. }) =
        (paired_a, paired_b)
    else {
        unreachable!();
    };
    assert!(ia ^ ib, "同一条连接上只有 client 一侧应标记为 initiator");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_pair_reuses_pending_request_from_same_peer() {
    let a_data = temp_dir("seed-pending-a");
    let b_data = temp_dir("seed-pending-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    ready(&mut a).await;
    ready(&mut b).await;

    // B 先发起，A 先收到请求（入站连接已建立）。
    b.send(HostCommand::Pair {
        target: HostTarget::Direct(a.listen_addr()),
    });
    wait_for(&mut a, "A 的配对请求", |event| {
        matches!(event, HostEvent::PairRequest { .. })
    })
    .await;
    let code_b = wait_for(&mut b, "B 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let HostEvent::PairCode { code: code_b, .. } = code_b else {
        unreachable!();
    };

    // A 随后也点同一设备：应复用待处理连接，而不是取消它。
    a.send(HostCommand::Pair {
        target: HostTarget::Direct(b.listen_addr()),
    });
    let code_a = wait_for(&mut a, "A 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let HostEvent::PairCode { code: code_a, .. } = code_a else {
        unreachable!();
    };
    assert_eq!(code_a, code_b, "复用待处理连接后短码必须一致");

    a.send(HostCommand::PairRespond { accept: true });
    b.send(HostCommand::PairRespond { accept: true });
    wait_for(&mut a, "A 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    wait_for(&mut b, "B 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn share_can_reuse_an_accepted_mirror_directory() {
    let a_data = temp_dir("reshare-a");
    let b_data = temp_dir("reshare-b");
    let a_root = temp_dir("reshare-root-a");
    let b_root = temp_dir("reshare-root-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    // A 先发布一个目录。
    a.send(HostCommand::CreateShare {
        root: a_root.clone(),
        name: "docs".to_owned(),
    });
    wait_for(
        &mut a,
        "A 的共享",
        |event| matches!(event, HostEvent::Directories(list) if list.len() == 1),
    )
    .await;

    pair(&mut a, &mut b).await;
    connect(&mut b, a.listen_addr()).await;
    let event = wait_for(&mut b, "B 的待接受映射", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| !mapping.accepted))
    })
    .await;
    let HostEvent::Mappings(list) = event else {
        unreachable!();
    };
    let mirror = list
        .iter()
        .find(|mapping| !mapping.accepted)
        .expect("B 应看到 A 的共享");

    // B 选择本机目录后，再把同一个目录作为自己的共享发布。
    b.send(HostCommand::AcceptMapping {
        mapping_id: mirror.mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.mapping_id == mirror.mapping_id && mapping.accepted))
    })
    .await;

    b.send(HostCommand::CreateShare {
        root: b_root.clone(),
        name: "再共享".to_owned(),
    });
    // emit 顺序是 Mappings → Shares，先等 Mappings 再等 Shares。
    let event = wait_for(&mut b, "B 的两条关系", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().filter(|mapping| mapping.root.as_deref() == Some(b_root.as_path())).count() == 2)
    })
    .await;
    let HostEvent::Mappings(list) = event else {
        unreachable!();
    };
    assert!(
        list.iter()
            .any(|mapping| mapping.mapping_id == mirror.mapping_id)
    );
    assert!(list.iter().any(|mapping| mapping.created_locally));

    let event = wait_for(&mut b, "B 在镜像目录上共享", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|share| share.root == b_root))
    })
    .await;
    let HostEvent::Directories(list) = event else {
        unreachable!();
    };
    let share = list.iter().find(|share| share.root == b_root).unwrap();
    assert_eq!(share.mapping_count, 1, "B 只需为 A 建一条出向关系");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

/// 对账卡在对端消息上时，本机点「断开」必须立即结束会话；
/// 会话已经结束后再次收到断开请求时也要补发终态，界面不能停在「正在断开」。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn disconnect_during_reconcile_ends_session_and_reports_terminal_state() {
    let a_data = temp_dir("reconcile-disconnect-a");
    let b_data = temp_dir("reconcile-disconnect-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    // 先建立并完成一次会话，保证 A 关闭时 B 确实处于已连接状态。
    connect(&mut b, a.listen_addr()).await;
    wait_for(
        &mut a,
        "A 的入站会话",
        |event| matches!(event, HostEvent::Connected(connection) if !connection.outbound),
    )
    .await;
    wait_for(&mut b, "B 的对账完成", |event| {
        matches!(event, HostEvent::Mappings(_))
    })
    .await;

    // 用 A 的真实身份重连 B，但不回复 B 的对账请求：B 会停在 reconcile 里。
    let a_identity = localsync_platform::IdentityStore::new(&a_data)
        .load_or_create()
        .unwrap();
    drop(a);
    wait_for(&mut b, "A 关闭后的断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;

    let fake_a = localsync_transport::PeerEndpoint::bind(
        a_identity,
        PeerName::new("a").unwrap(),
        localsync_proto::Capabilities::STREAMING_MANIFEST,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let b_id = b.device_id();
    let session = fake_a.dial(b.listen_addr(), Some(b_id)).await.unwrap();
    let info = session.establish(Some(b_id)).await.unwrap();
    assert_eq!(info.peer_device_id, b_id);

    wait_for(&mut b, "B 重新接受 A", |event| {
        matches!(event, HostEvent::Connected(_))
    })
    .await;

    // B 已发出 MappingsGet 并在等列表；只读不回复，保持对账未完成。
    let message = tokio::time::timeout(Duration::from_secs(5), session.recv_message())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(message, Msg::MappingsGet(_)));

    // 读到 Bye 后回一条 Bye，避免主动断开方等满 2 秒。
    let peer = tokio::spawn(async move {
        while let Ok(message) = session.recv_message().await {
            if matches!(message, Msg::Bye(_)) {
                let _ = session
                    .send_message(&Msg::Bye(Bye {
                        reason: ByeReason::SessionEnd,
                    }))
                    .await;
                break;
            }
        }
        session.close();
    });

    b.send(HostCommand::Disconnect);
    let event = wait_for(
        &mut b,
        "对账中主动断开",
        |event| matches!(event, HostEvent::Disconnected { detail, .. } if detail == "本机主动断开"),
    )
    .await;
    assert!(matches!(event, HostEvent::Disconnected { .. }));
    tokio::time::timeout(Duration::from_secs(5), peer)
        .await
        .unwrap()
        .unwrap();

    // 会话已结束，界面迟到地再发一次断开：必须再次收到终态而不是被忽略。
    b.send(HostCommand::Disconnect);
    let event = wait_for(
        &mut b,
        "空闲状态下的断开",
        |event| matches!(event, HostEvent::Disconnected { detail, .. } if detail == "本机主动断开"),
    )
    .await;
    assert!(matches!(event, HostEvent::Disconnected { .. }));

    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

/// 入站握手进行中宿主仍有其它唤醒（命令 / 旧配对关闭通知）时，握手不能被
/// `select!` 取消掉，否则对端会看到“握手中被对端中止”。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn inbound_handshake_survives_unrelated_wakeups() {
    let a_data = temp_dir("handshake-wake-a");
    let b_data = temp_dir("handshake-wake-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    let (proxy_addr, server_replied) =
        delaying_udp_proxy(a.listen_addr(), Duration::from_millis(150)).await;
    b.send(HostCommand::Connect {
        target: HostTarget::Direct(proxy_addr),
    });
    tokio::time::timeout(Duration::from_secs(5), server_replied)
        .await
        .expect("等待 A 发出握手响应超时")
        .unwrap();

    // 此时 A 已接受入站并在等握手完成；任何其它唤醒都不能丢掉这条连接。
    for _ in 0..2 {
        tokio::time::sleep(Duration::from_millis(15)).await;
        a.send(HostCommand::SetDetailPeer { peer: None });
    }
    wait_for(
        &mut b,
        "连接建立",
        |event| matches!(event, HostEvent::Connected(connection) if connection.trusted),
    )
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

/// 对账期间对端关闭连接：本机已发出 `Connected`，必须补发 `Disconnected`，
/// 不能留下永久「已连接」的界面状态。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn peer_loss_during_reconcile_reports_disconnected() {
    let a_data = temp_dir("reconcile-loss-a");
    let b_data = temp_dir("reconcile-loss-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    // 先建立并完成一次会话，保证 A 关闭时 B 确实处于已连接状态。
    connect(&mut b, a.listen_addr()).await;
    wait_for(
        &mut a,
        "A 的入站会话",
        |event| matches!(event, HostEvent::Connected(connection) if !connection.outbound),
    )
    .await;
    wait_for(&mut b, "B 的对账完成", |event| {
        matches!(event, HostEvent::Mappings(_))
    })
    .await;

    let a_identity = localsync_platform::IdentityStore::new(&a_data)
        .load_or_create()
        .unwrap();
    drop(a);
    wait_for(&mut b, "A 关闭后的断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;

    let fake_a = localsync_transport::PeerEndpoint::bind(
        a_identity,
        PeerName::new("a").unwrap(),
        localsync_proto::Capabilities::STREAMING_MANIFEST,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let b_id = b.device_id();
    let session = fake_a.dial(b.listen_addr(), Some(b_id)).await.unwrap();
    session.establish(Some(b_id)).await.unwrap();

    wait_for(&mut b, "B 重新接受 A", |event| {
        matches!(event, HostEvent::Connected(_))
    })
    .await;

    // 对账尚未完成就关闭连接：旧实现只发 Error，不发 Disconnected。
    session.close();
    let event = wait_for(&mut b, "对账中断后的终态", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    let HostEvent::Disconnected { detail, .. } = event else {
        unreachable!();
    };
    assert_eq!(detail, "连接断开");

    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

/// `Shutdown` 可能在会话、对账或配对等待中被消费；收尾必须补发一次终态事件。
#[tokio::test]
async fn shutdown_reports_terminal_event() {
    let data = temp_dir("shutdown");
    let mut handle = host(&data, "a");
    wait_for(&mut handle, "就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    assert!(handle.send(HostCommand::Shutdown));
    let event = wait_for(&mut handle, "宿主停止", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    assert_eq!(event, HostEvent::Shutdown);

    drop(handle);
    let _ = fs::remove_dir_all(&data);
}

/// 会话已建立、界面正看着对端详情：新增共享目录不重连也能到达对端。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn share_added_mid_session_reaches_peer_without_reconnect() {
    let a_data = temp_dir("live-share-a");
    let b_data = temp_dir("live-share-b");
    let a_root = temp_dir("live-share-root");
    fs::write(a_root.join("readme.txt"), b"hello").unwrap();

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    // B 拨号 A，并停在 A 的设备详情（对端列表变化时立即拉取）。
    connect(&mut b, a.listen_addr()).await;
    b.send(HostCommand::SetDetailPeer {
        peer: Some(a.device_id()),
    });
    wait_for(
        &mut b,
        "B 对账完成",
        |event| matches!(event, HostEvent::Mappings(list) if list.is_empty()),
    )
    .await;

    a.send(HostCommand::CreateShare {
        root: a_root.clone(),
        name: "现场共享".to_owned(),
    });

    let event = wait_for(&mut b, "B 收到会话内新增的共享", |event| {
        matches!(
            event,
            HostEvent::Mappings(list)
                if list.iter().any(|mapping| mapping.peer == a.device_id()
                    && !mapping.created_locally
                    && mapping.name == "现场共享")
        )
    })
    .await;
    let HostEvent::Mappings(list) = event else {
        unreachable!();
    };
    let mapping = list
        .iter()
        .find(|mapping| mapping.peer == a.device_id())
        .expect("B 应看到 A 新增的共享");
    assert!(!mapping.accepted, "首次看到时仍是待选择本机目录");

    drop(a);
    drop(b);
    for dir in [&a_data, &b_data, &a_root] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// 界面不在详情页时通知只置过期标记，不触发源端扫描；进入详情才拉取。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn listing_change_is_pulled_lazily_when_detail_opens() {
    let a_data = temp_dir("lazy-share-a");
    let b_data = temp_dir("lazy-share-b");
    let a_root = temp_dir("lazy-share-root");
    fs::write(a_root.join("note.txt"), b"lazy").unwrap();

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;
    connect(&mut b, a.listen_addr()).await;
    wait_for(&mut b, "B 对账完成", |event| {
        matches!(event, HostEvent::Mappings(_))
    })
    .await;

    // A 变更共享；B 不在详情页，只记过期，不应发出映射事件。
    a.send(HostCommand::CreateShare {
        root: a_root.clone(),
        name: "后台共享".to_owned(),
    });
    let unexpected = tokio::time::timeout(Duration::from_millis(1200), b.next_event()).await;
    assert!(
        unexpected.is_err(),
        "详情不可见时不应立即拉取对端列表，实际事件：{:?}",
        unexpected.ok().flatten()
    );

    // 进入详情：一次补拉把会话内的变更取回来。
    b.send(HostCommand::SetDetailPeer {
        peer: Some(a.device_id()),
    });
    wait_for(&mut b, "进入详情后的补拉", |event| {
        matches!(
            event,
            HostEvent::Mappings(list)
                if list.iter().any(|mapping| mapping.peer == a.device_id() && mapping.name == "后台共享")
        )
    })
    .await;

    drop(a);
    drop(b);
    for dir in [&a_data, &b_data, &a_root] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// 对端删除共享：同一会话内连续两轮完整列表确认缺失后镜像消失。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn share_deleted_mid_session_removes_mirror_without_reconnect() {
    let a_data = temp_dir("live-delete-a");
    let b_data = temp_dir("live-delete-b");
    let a_root = temp_dir("live-delete-root-a");
    let b_root = temp_dir("live-delete-root-b");
    fs::write(a_root.join("a.txt"), b"a").unwrap();

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    let a_id = a.device_id();
    a.send(HostCommand::CreateShare {
        root: a_root.clone(),
        name: "待删除共享".to_owned(),
    });
    let event = wait_for(
        &mut a,
        "A 的共享",
        |event| matches!(event, HostEvent::Directories(list) if list.len() == 1),
    )
    .await;
    let HostEvent::Directories(list) = event else {
        unreachable!();
    };
    let share_id = list[0].directory_id;

    connect(&mut b, a.listen_addr()).await;
    b.send(HostCommand::SetDetailPeer { peer: Some(a_id) });
    let event = wait_for(&mut b, "B 看到待接受镜像", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.peer == a_id && !mapping.accepted))
    })
    .await;
    let HostEvent::Mappings(list) = event else {
        unreachable!();
    };
    let mapping_id = list
        .iter()
        .find(|mapping| mapping.peer == a_id)
        .unwrap()
        .mapping_id;

    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受镜像", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted))
    })
    .await;

    // 会话中删除共享：B 通过两轮完整列表确认缺失后删除镜像。
    a.send(HostCommand::DeleteShare { share_id });
    wait_for(
        &mut a,
        "A 删除共享",
        |event| matches!(event, HostEvent::Directories(list) if list.is_empty()),
    )
    .await;
    wait_for(&mut b, "B 的镜像被删除", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().all(|mapping| mapping.mapping_id != mapping_id))
    })
    .await;

    drop(a);
    drop(b);
    for dir in [&a_data, &b_data, &a_root, &b_root] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// 对端未声明 `MAPPINGS_NOTIFY`：不发送通知，会话保持可用，下次对账仍能看到变更。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mappings_notice_is_gated_by_capability() {
    let a_data = temp_dir("notice-gate-a");
    let b_data = temp_dir("notice-gate-b");
    let b_root = temp_dir("notice-gate-root");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    // 先建一次会话，确保 A 关闭时 B 收到终态，再换成旧版本端点。
    connect(&mut b, a.listen_addr()).await;
    wait_for(&mut b, "B 对账完成", |event| {
        matches!(event, HostEvent::Mappings(_))
    })
    .await;

    // 用 A 的同一身份重建一个只声明 STREAMING_MANIFEST 的旧版本端点。
    let a_identity = localsync_platform::IdentityStore::new(&a_data)
        .load_or_create()
        .unwrap();
    drop(a);
    wait_for(&mut b, "A 关闭后的断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;

    let fake_a = localsync_transport::PeerEndpoint::bind(
        a_identity,
        PeerName::new("a").unwrap(),
        localsync_proto::Capabilities::STREAMING_MANIFEST,
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let b_id = b.device_id();
    let session = fake_a.dial(b.listen_addr(), Some(b_id)).await.unwrap();
    let info = session.establish(Some(b_id)).await.unwrap();
    assert!(
        !info
            .capabilities
            .contains(localsync_proto::Capabilities::MAPPINGS_NOTIFY),
        "协商结果不应包含旧对端未声明的能力位"
    );

    // 完成 B 发起的对称对账。
    let request = session.recv_message().await.unwrap();
    assert!(matches!(request, Msg::MappingsGet(_)));
    session
        .send_message(&Msg::MappingsListing(localsync_proto::MappingsListing {
            mappings: Vec::new(),
        }))
        .await
        .unwrap();
    session
        .send_message(&Msg::MappingsGet(localsync_proto::MappingsGet))
        .await
        .unwrap();
    let reply = session.recv_message().await.unwrap();
    assert!(matches!(reply, Msg::MappingsListing(_)));

    wait_for(&mut b, "B 对账完成", |event| {
        matches!(event, HostEvent::Mappings(_))
    })
    .await;

    // 本地新增共享：旧对端不应收到事件，但会话来去仍正常。
    b.send(HostCommand::CreateShare {
        root: b_root.clone(),
        name: "旧对端可见".to_owned(),
    });
    wait_for(
        &mut b,
        "B 的本地共享",
        |event| matches!(event, HostEvent::Directories(list) if list.len() == 1),
    )
    .await;

    let unexpected = tokio::time::timeout(Duration::from_millis(900), session.recv_message()).await;
    assert!(
        unexpected.is_err(),
        "对端未声明 MAPPINGS_NOTIFY 时不得发送 MappingsChanged"
    );

    // 会话仍可用：旧对端主动对账能看到这次变更。
    session
        .send_message(&Msg::MappingsGet(localsync_proto::MappingsGet))
        .await
        .unwrap();
    let listing = session.recv_message().await.unwrap();
    match listing {
        Msg::MappingsListing(listing) => {
            assert_eq!(listing.mappings.len(), 1, "下一次对账应包含新共享");
            assert_eq!(listing.mappings[0].name.as_str(), "旧对端可见");
        }
        other => panic!("期望 MappingsListing，实际 {}", other.kind()),
    }

    session.close();
    drop(b);
    for dir in [&a_data, &b_data, &b_root] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// M7ai：执行期取消走命令通道，停在写入之前；日志记 `Failed + 用户取消`。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cancelling_execution_stops_before_writes_and_logs_cancelled() {
    let a_data = temp_dir("cancel-data-a");
    let b_data = temp_dir("cancel-data-b");
    let a_root = temp_dir("cancel-root-a");
    let b_root = temp_dir("cancel-root-b");

    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;

    let a_addr = a.listen_addr();
    connect(&mut b, a_addr).await;
    wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;

    fs::write(a_root.join("remote.txt"), b"from source").unwrap();
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    wait_for(&mut b, "B 的预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;

    // 执行先入队、取消紧随其后：宿主在执行期轮询命令时先看到取消，
    // 因此取消发生在任何文件写入之前，结果确定。
    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    b.send(HostCommand::SyncCancel);
    let event = wait_for(&mut b, "取消后的终局", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.terminal, SyncTerminalView::Cancelled);
    assert_eq!(summary.pulled_files, 0);
    assert_eq!(summary.verify_diff, 0, "取消不做一致性校验");
    assert!(
        !b_root.join("remote.txt").exists(),
        "取消后目标目录不得出现新文件"
    );
    assert!(
        !b_root.join(".localsync").exists(),
        "取消发生在写入之前，不应创建排除区"
    );

    // 退出流程：执行中收到 `Shutdown` 也要先取消并退出，不能卡在 join 上。
    fs::write(a_root.join("remote2.txt"), b"from source again").unwrap();
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    wait_for(&mut b, "B 的第二次预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    b.send(HostCommand::Shutdown);
    wait_for(&mut b, "宿主停止", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    assert!(
        !b_root.join("remote2.txt").exists(),
        "关闭宿主也要先取消，不得先写入"
    );

    drop(b);
    drop(a);
    let store = Store::open(b_data.join("localsync.db")).unwrap();
    let log = store
        .latest_sync_log(mapping_id)
        .unwrap()
        .expect("取消也应留下同步日志");
    assert_eq!(log.status, SyncStatus::Failed);
    assert_eq!(log.abort_reason.as_deref(), Some("用户取消"));
    assert_eq!(log.pulled_files, 0);

    for dir in [&a_data, &b_data, &a_root, &b_root] {
        let _ = fs::remove_dir_all(dir);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn device_name_change_before_first_pair_reaches_the_peer() {
    let a_data = temp_dir("rename-first-a");
    let b_data = temp_dir("rename-first-b");
    let mut a = host(&a_data, "alpha");
    let mut b = host(&b_data, "beta");
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    let renamed = PeerName::new("工作机").unwrap();
    b.send(HostCommand::SetDeviceName {
        name: renamed.clone(),
    });
    wait_for(&mut b, "B 改名", |event| {
        matches!(event, HostEvent::DeviceName(_))
    })
    .await;

    a.send(HostCommand::Pair {
        target: HostTarget::Direct(b.listen_addr()),
    });
    let request = wait_for(&mut b, "B 收到配对请求", |event| {
        matches!(event, HostEvent::PairRequest { .. })
    })
    .await;
    let HostEvent::PairRequest { name, .. } = request else {
        unreachable!();
    };
    assert_eq!(name, "alpha", "配对请求显示的是发起方名称");
    let code = wait_for(&mut a, "A 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let HostEvent::PairCode { name, .. } = code else {
        unreachable!();
    };
    assert_eq!(name, "工作机", "首次配对必须显示修改后的名称");
    a.send(HostCommand::PairRespond { accept: true });
    b.send(HostCommand::PairRespond { accept: true });
    wait_for(&mut a, "A 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    wait_for(&mut b, "B 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    let trusted = wait_for(
        &mut a,
        "A 的信任列表",
        |event| matches!(event, HostEvent::Trusted(list) if !list.is_empty()),
    )
    .await;
    let HostEvent::Trusted(list) = trusted else {
        unreachable!();
    };
    assert_eq!(list[0].name, "工作机");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn device_name_change_while_connected_updates_peer_trusted_name() {
    let a_data = temp_dir("rename-live-a");
    let b_data = temp_dir("rename-live-b");
    let mut a = host(&a_data, "alpha");
    let mut b = host(&b_data, "beta");
    pair(&mut a, &mut b).await;
    wait_for(
        &mut a,
        "A 的信任列表",
        |event| matches!(event, HostEvent::Trusted(list) if !list.is_empty()),
    )
    .await;
    wait_for(
        &mut b,
        "B 的信任列表",
        |event| matches!(event, HostEvent::Trusted(list) if !list.is_empty()),
    )
    .await;

    connect(&mut b, a.listen_addr()).await;
    wait_for(
        &mut a,
        "A 的入站会话",
        |event| matches!(event, HostEvent::Connected(connection) if !connection.outbound),
    )
    .await;

    a.send(HostCommand::SetDeviceName {
        name: PeerName::new("工作机").unwrap(),
    });
    wait_for(&mut a, "A 改名", |event| {
        matches!(event, HostEvent::DeviceName(_))
    })
    .await;

    let trusted = wait_for(&mut b, "B 收到改名后的信任列表", |event| {
        matches!(event, HostEvent::Trusted(list)
            if list.iter().any(|device| device.name == "工作机"))
    })
    .await;
    let HostEvent::Trusted(list) = trusted else {
        unreachable!();
    };
    assert_eq!(list[0].name, "工作机");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn device_name_change_while_inbound_pair_pending_updates_requester() {
    let a_data = temp_dir("rename-pending-a");
    let b_data = temp_dir("rename-pending-b");
    let mut a = host(&a_data, "alpha");
    let mut b = host(&b_data, "beta");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    a.send(HostCommand::Pair {
        target: HostTarget::Direct(b.listen_addr()),
    });
    let request = wait_for(&mut b, "B 收到配对请求", |event| {
        matches!(event, HostEvent::PairRequest { .. })
    })
    .await;
    let HostEvent::PairRequest { code: code_b, .. } = request else {
        unreachable!();
    };
    let code_a = wait_for(&mut a, "A 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let HostEvent::PairCode { code: code_a, .. } = code_a else {
        unreachable!();
    };
    assert_eq!(code_a, code_b);

    // 被动方用户在请求等待期间改名，发起方浮层与最终信任库都要更新。
    b.send(HostCommand::SetDeviceName {
        name: PeerName::new("工作机").unwrap(),
    });
    wait_for(&mut b, "B 改名", |event| {
        matches!(event, HostEvent::DeviceName(_))
    })
    .await;
    let updated = wait_for(
        &mut a,
        "A 的配对标题更新",
        |event| matches!(event, HostEvent::PairCode { name, .. } if name == "工作机"),
    )
    .await;
    let HostEvent::PairCode { code, .. } = updated else {
        unreachable!();
    };
    assert_eq!(code, code_a);

    a.send(HostCommand::PairRespond { accept: true });
    b.send(HostCommand::PairRespond { accept: true });
    let paired = wait_for(&mut a, "A 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    let HostEvent::Paired { name, .. } = paired else {
        unreachable!();
    };
    assert_eq!(name, "工作机");
    wait_for(&mut b, "B 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    let trusted = wait_for(
        &mut a,
        "A 的信任列表",
        |event| matches!(event, HostEvent::Trusted(list) if !list.is_empty()),
    )
    .await;
    let HostEvent::Trusted(list) = trusted else {
        unreachable!();
    };
    assert_eq!(list[0].name, "工作机");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn device_name_change_while_outbound_pair_pending_updates_request_name() {
    let a_data = temp_dir("rename-outbound-a");
    let b_data = temp_dir("rename-outbound-b");
    let mut a = host(&a_data, "alpha");
    let mut b = host(&b_data, "beta");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;

    a.send(HostCommand::Pair {
        target: HostTarget::Direct(b.listen_addr()),
    });
    let request = wait_for(&mut b, "B 收到配对请求", |event| {
        matches!(event, HostEvent::PairRequest { .. })
    })
    .await;
    let HostEvent::PairRequest { code: code_b, .. } = request else {
        unreachable!();
    };
    let code_a = wait_for(&mut a, "A 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let HostEvent::PairCode { code: code_a, .. } = code_a else {
        unreachable!();
    };
    assert_eq!(code_a, code_b);

    // 发起方在等待被动方接受期间改名，被动方请求行与落库名称要更新。
    a.send(HostCommand::SetDeviceName {
        name: PeerName::new("工作机").unwrap(),
    });
    wait_for(&mut a, "A 改名", |event| {
        matches!(event, HostEvent::DeviceName(_))
    })
    .await;
    let updated = wait_for(
        &mut b,
        "B 的请求名称更新",
        |event| matches!(event, HostEvent::PairRequest { name, .. } if name == "工作机"),
    )
    .await;
    let HostEvent::PairRequest { code, .. } = updated else {
        unreachable!();
    };
    assert_eq!(code, code_b);

    a.send(HostCommand::PairRespond { accept: true });
    b.send(HostCommand::PairRespond { accept: true });
    let paired = wait_for(&mut b, "B 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    let HostEvent::Paired { name, .. } = paired else {
        unreachable!();
    };
    assert_eq!(name, "工作机");
    wait_for(&mut a, "A 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    let trusted = wait_for(
        &mut b,
        "B 的信任列表",
        |event| matches!(event, HostEvent::Trusted(list) if !list.is_empty()),
    )
    .await;
    let HostEvent::Trusted(list) = trusted else {
        unreachable!();
    };
    assert_eq!(list[0].name, "工作机");

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

/// 「我的目录」：添加不共享 -> 开启共享 -> 暂停 -> 恢复 -> 移除，映射身份保持不变。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn directory_sharing_toggle_resume_and_remove_keep_identity() {
    let a_data = temp_dir("mine-a");
    let b_data = temp_dir("mine-b");
    let a_root = temp_dir("mine-root-a");
    let b_root = temp_dir("mine-root-b");
    let mut a = host(&a_data, "a");
    let mut b = host(&b_data, "b");
    ready(&mut a).await;
    ready(&mut b).await;

    a.send(HostCommand::AddDirectory {
        root: a_root.clone(),
        name: "我的文档".to_owned(),
        shared: false,
    });
    let event = wait_for(
        &mut a,
        "添加目录",
        |event| matches!(event, HostEvent::Directories(list) if list.len() == 1),
    )
    .await;
    let HostEvent::Directories(list) = event else {
        unreachable!();
    };
    let directory_id = list[0].directory_id;
    assert!(!list[0].published, "添加后默认不共享");
    assert_eq!(list[0].mapping_count, 0);

    pair(&mut a, &mut b).await;
    connect(&mut b, a.listen_addr()).await;
    b.send(HostCommand::SetDetailPeer {
        peer: Some(a.device_id()),
    });
    wait_for(
        &mut b,
        "B 对账完成",
        |event| matches!(event, HostEvent::Mappings(list) if list.is_empty()),
    )
    .await;

    a.send(HostCommand::SetDirectoryShared {
        directory_id,
        shared: true,
    });
    wait_for(&mut a, "开启共享", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|directory| directory.directory_id == directory_id && directory.published && !directory.paused && directory.mapping_count == 1))
    })
    .await;
    let event = wait_for(&mut b, "B 看到共享目录", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.peer == a.device_id() && !mapping.created_locally && mapping.name == "我的文档"))
    })
    .await;
    let HostEvent::Mappings(list) = event else {
        unreachable!();
    };
    let mapping_id = list
        .iter()
        .find(|mapping| mapping.peer == a.device_id() && !mapping.created_locally)
        .unwrap()
        .mapping_id;

    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受镜像", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted))
    })
    .await;
    let event = wait_for(&mut b, "B 的我的目录包含镜像目录", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|directory| directory.root == b_root && directory.mirror_count == 1))
    })
    .await;
    let HostEvent::Directories(list) = event else {
        unreachable!();
    };
    let b_directory_id = list
        .iter()
        .find(|directory| directory.root == b_root)
        .unwrap()
        .directory_id;
    b.send(HostCommand::RemoveDirectory {
        directory_id: b_directory_id,
    });
    let event = wait_for(
        &mut b,
        "镜像目录不可移除",
        |event| matches!(event, HostEvent::Error { detail } if detail.contains("不能移除")),
    )
    .await;
    let HostEvent::Error { detail } = event else {
        unreachable!();
    };
    assert!(detail.contains("镜像"), "{detail}");

    // 关闭共享：映射保留、授权撤销；再次开启后恢复同一 mapping_id。
    a.send(HostCommand::SetDirectoryShared {
        directory_id,
        shared: false,
    });
    wait_for(&mut a, "暂停后映射保留但授权撤销", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.created_locally && mapping.root.as_deref() == Some(a_root.as_path()) && mapping.grant_revoked))
    })
    .await;
    wait_for(&mut a, "关闭共享", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|directory| directory.directory_id == directory_id && directory.published && directory.paused && directory.mapping_count == 1))
    })
    .await;
    a.send(HostCommand::SetDirectoryShared {
        directory_id,
        shared: true,
    });
    wait_for(&mut a, "恢复后授权生效", |event| {
        matches!(event, HostEvent::Mappings(list) if list.iter().any(|mapping| mapping.mapping_id == mapping_id && !mapping.grant_revoked))
    })
    .await;
    wait_for(&mut a, "恢复共享", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|directory| directory.directory_id == directory_id && directory.published && !directory.paused && directory.mapping_count == 1))
    })
    .await;

    a.send(HostCommand::RemoveDirectory { directory_id });
    let event = wait_for(
        &mut a,
        "共享中不可移除",
        |event| matches!(event, HostEvent::Error { detail } if detail.contains("不能移除")),
    )
    .await;
    let HostEvent::Error { detail } = event else {
        unreachable!();
    };
    assert!(detail.contains("仍在共享"), "{detail}");

    a.send(HostCommand::SetDirectoryShared {
        directory_id,
        shared: false,
    });
    wait_for(&mut a, "再次关闭共享", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|directory| directory.directory_id == directory_id && directory.paused))
    })
    .await;
    a.send(HostCommand::RemoveDirectory { directory_id });
    wait_for(
        &mut a,
        "移除目录",
        |event| matches!(event, HostEvent::Directories(list) if list.is_empty()),
    )
    .await;
    assert!(a_root.join(".").exists(), "移除只删记录，不删除磁盘目录");

    drop(a);
    drop(b);
    for dir in [&a_data, &b_data, &a_root, &b_root] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// 添加目录时可选择立即开启共享，也可保持未共享。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_directory_can_start_shared_or_unshared() {
    let data = temp_dir("add-shared-data");
    let shared_root = temp_dir("add-shared-root");
    let local_root = temp_dir("add-local-root");
    let mut host = host(&data, "a");
    ready(&mut host).await;

    host.send(HostCommand::AddDirectory {
        root: shared_root.clone(),
        name: "立即共享".to_owned(),
        shared: true,
    });
    let event = wait_for(
        &mut host,
        "添加并共享",
        |event| matches!(event, HostEvent::Directories(list) if list.len() == 1),
    )
    .await;
    let HostEvent::Directories(list) = event else {
        unreachable!();
    };
    assert!(list[0].published && !list[0].paused, "添加时应立即开启共享");

    host.send(HostCommand::AddDirectory {
        root: local_root.clone(),
        name: "仅本机".to_owned(),
        shared: false,
    });
    let event = wait_for(
        &mut host,
        "添加未共享",
        |event| matches!(event, HostEvent::Directories(list) if list.len() == 2),
    )
    .await;
    let HostEvent::Directories(list) = event else {
        unreachable!();
    };
    let local = list
        .iter()
        .find(|directory| directory.root == local_root)
        .unwrap();
    assert!(!local.published, "关闭立即共享时保持未共享");

    drop(host);
    for dir in [&data, &shared_root, &local_root] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// 递归判断目录下是否存在指定文件名（测试清理回收站副本用）。
fn contains_file_named(dir: &Path, name: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .is_some_and(|file_name| file_name.to_string_lossy() == name)
        {
            return true;
        }
        if path.is_dir() && contains_file_named(&path, name) {
            return true;
        }
    }
    false
}

/// 一键清理应用数据：清空设备、目录、映射、回收站与设置，保留设备身份与目录文件。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn clear_app_data_empties_state_but_keeps_directory_contents() {
    let a_data = temp_dir("clear-app-a");
    let b_data = temp_dir("clear-app-b");
    let a_root = temp_dir("clear-root-a");
    let b_root = temp_dir("clear-root-b");
    let mut a = host(&a_data, "alpha");
    let mut b = host(&b_data, "beta");
    ready(&mut a).await;
    ready(&mut b).await;
    pair(&mut a, &mut b).await;

    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;
    connect(&mut b, a.listen_addr()).await;
    wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;

    // 严格同步把本机独有文件移入回收站，同时保留目录里的另一份文件。
    fs::write(a_root.join("remote.txt"), b"from source").unwrap();
    fs::write(b_root.join("local.txt"), b"local only").unwrap();
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Strict,
        compare: CompareMode::Hash,
    });
    wait_for(&mut b, "B 的严格预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    let event = wait_for(&mut b, "B 的严格同步结束", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.deleted_files, 1);
    assert!(!b_root.join("local.txt").exists());
    fs::write(b_root.join("keep.txt"), b"keep me").unwrap();
    assert!(
        contains_file_named(&b_root.join(".localsync/trash"), "local.txt"),
        "测试准备：回收站副本应已落盘"
    );
    b.send(HostCommand::TrashList {
        mapping_id: Some(mapping_id),
    });
    wait_for(
        &mut b,
        "B 的回收站列表",
        |event| matches!(event, HostEvent::Trash { entries, .. } if !entries.is_empty()),
    )
    .await;

    // 改过设备名，清理后应恢复配置默认值。
    b.send(HostCommand::SetDeviceName {
        name: PeerName::new("工作机").unwrap(),
    });
    wait_for(
        &mut b,
        "B 改名",
        |event| matches!(event, HostEvent::DeviceName(name) if name.as_str() == "工作机"),
    )
    .await;

    let device_id = b.device_id();
    b.send(HostCommand::ClearAppData);
    wait_for(
        &mut b,
        "设备名重置",
        |event| matches!(event, HostEvent::DeviceName(name) if name.as_str() == "beta"),
    )
    .await;
    wait_for(
        &mut b,
        "信任库清空",
        |event| matches!(event, HostEvent::Trusted(list) if list.is_empty()),
    )
    .await;
    wait_for(
        &mut b,
        "映射清空",
        |event| matches!(event, HostEvent::Mappings(list) if list.is_empty()),
    )
    .await;
    wait_for(
        &mut b,
        "目录清空",
        |event| matches!(event, HostEvent::Directories(list) if list.is_empty()),
    )
    .await;
    wait_for(&mut b, "回收站计数清零", |event| {
        matches!(event, HostEvent::TrashCounts { pending: 0 })
    })
    .await;
    let event = wait_for(&mut b, "应用数据清理完成", |event| {
        matches!(event, HostEvent::AppDataCleared { .. })
    })
    .await;
    let HostEvent::AppDataCleared {
        peer_name,
        trash_failed,
        trash_error,
    } = event
    else {
        unreachable!();
    };
    assert_eq!(peer_name.as_str(), "beta");
    assert_eq!(trash_failed, 0);
    assert!(trash_error.is_none());
    assert_eq!(b.device_id(), device_id, "清理应用数据保留本机设备身份");
    assert_eq!(
        fs::read(b_root.join("keep.txt")).unwrap(),
        b"keep me",
        "目录内容不得被删除"
    );
    assert_eq!(fs::read(a_root.join("remote.txt")).unwrap(), b"from source");
    assert!(
        !contains_file_named(&b_root.join(".localsync/trash"), "local.txt"),
        "回收站副本应随回收站一起清理"
    );

    // 对端会收到会话结束；重启后清理结果仍保持（数据库与设置已落盘清空）。
    wait_for(&mut a, "A 感知会话断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    b.shutdown();
    let mut restarted = host(&b_data, "beta");
    let event = wait_for(&mut restarted, "重启就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    let HostEvent::Ready { peer_name, .. } = event else {
        unreachable!();
    };
    assert_eq!(peer_name.as_str(), "beta");
    wait_for(
        &mut restarted,
        "重启后信任库为空",
        |event| matches!(event, HostEvent::Trusted(list) if list.is_empty()),
    )
    .await;
    restarted.shutdown();

    drop(a);
    for dir in [&a_data, &b_data, &a_root, &b_root] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// 对端清空数据后仍保留本机信任：本机连接被当作配对请求，确认后应自动回
/// PairConfirm 完成双向信任并允许重新连接，而不是双方都报错。
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn trusted_peer_reconnects_after_clear_data_and_repairs_pairing() {
    let a_data = temp_dir("repair-a");
    let b_data = temp_dir("repair-b");
    let mut a = host(&a_data, "alpha");
    let mut b = host(&b_data, "beta");
    ready(&mut a).await;
    ready(&mut b).await;
    pair(&mut a, &mut b).await;

    // 模拟清空时处于会话中：B 清空后断开，A 仍保留对 B 的信任。
    connect(&mut b, a.listen_addr()).await;
    b.send(HostCommand::ClearAppData);
    let event = wait_for(&mut b, "B 清理完成", |event| {
        matches!(event, HostEvent::AppDataCleared { .. })
    })
    .await;
    assert!(matches!(event, HostEvent::AppDataCleared { .. }));
    wait_for(&mut a, "A 感知断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;

    // A 仍把 B 当已配对设备，发起普通连接；B 把它登记为配对请求。
    let a_id = a.device_id();
    a.send(HostCommand::Connect {
        target: HostTarget::Direct(b.listen_addr()),
    });
    let request = wait_for(
        &mut b,
        "B 收到重新配对请求",
        |event| matches!(event, HostEvent::PairRequest { peer, .. } if *peer == a_id),
    )
    .await;
    let HostEvent::PairRequest { code: code_b, .. } = request else {
        unreachable!();
    };
    // A 已信任 B，等待期间停在重连对齐；B 确认后 A 应自动回 PairConfirm。
    b.send(HostCommand::PairRespond { accept: true });
    let paired_a = wait_for(&mut a, "A 补全配对", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    let HostEvent::Paired { name, .. } = paired_a else {
        unreachable!();
    };
    assert_eq!(name, "beta");
    let paired_b = wait_for(&mut b, "B 配对成功", |event| {
        matches!(event, HostEvent::Paired { .. })
    })
    .await;
    assert!(matches!(paired_b, HostEvent::Paired { .. }));
    assert!(!code_b.is_empty());
    wait_for(&mut a, "A 配对后断开旧连接", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;

    // 双方都已恢复信任：再次连接应直接进入正常会话。
    connect(&mut a, b.listen_addr()).await;
    wait_for(
        &mut b,
        "B 接受已恢复信任的连接",
        |event| matches!(event, HostEvent::Connected(connection) if connection.peer == a_id),
    )
    .await;

    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn share_exclusions_filter_published_manifest_and_keep_local_files() {
    let a_data = temp_dir("scope-data-a");
    let b_data = temp_dir("scope-data-b");
    let a_root = temp_dir("scope-root-a");
    let b_root = temp_dir("scope-root-b");

    fs::create_dir_all(a_root.join("cache")).unwrap();
    fs::write(a_root.join("keep.txt"), b"keep").unwrap();
    fs::write(a_root.join("cache/secret.bin"), b"secret").unwrap();
    fs::write(a_root.join("cache2.txt"), b"prefix sibling").unwrap();

    let mut a = host(&a_data, "scope-a");
    let mut b = host(&b_data, "scope-b");
    wait_for(&mut a, "A 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    wait_for(&mut b, "B 就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
    pair(&mut a, &mut b).await;

    let b_id = b.device_id();
    a.send(HostCommand::CreateMapping {
        peer: b_id,
        root: a_root.clone(),
    });
    let event = wait_for(&mut a, "A 的映射与目录", |event| {
        mappings(event).is_some_and(|list| !list.is_empty())
    })
    .await;
    let mapping_id = mappings(&event).unwrap()[0].mapping_id;
    let event = wait_for(&mut a, "本机目录", |event| {
        matches!(event, HostEvent::Directories(list) if list.iter().any(|directory| directory.root == a_root))
    })
    .await;
    let HostEvent::Directories(list) = event else {
        unreachable!();
    };
    let directory_id = list
        .into_iter()
        .find(|directory| directory.root == a_root)
        .expect("应包含刚创建的目录")
        .directory_id;
    let initial = {
        a.send(HostCommand::BrowseShareScope { directory_id });
        let event = wait_for(&mut a, "共享范围目录树", |event| {
            matches!(event, HostEvent::ShareScope(_))
        })
        .await;
        let HostEvent::ShareScope(view) = event else {
            unreachable!();
        };
        assert!(view.error.is_none(), "读取目录失败：{:?}", view.error);
        assert!(
            view.entries
                .iter()
                .any(|entry| entry.path == Path::new("cache/secret.bin"))
        );
        assert!(view.rules.is_empty());
        view.entries.len()
    };

    a.send(HostCommand::SetShareExclusions {
        directory_id,
        paths: vec![PathBuf::from("cache")],
        excluded: true,
    });
    let event = wait_for(&mut a, "共享排除落库", |event| {
        matches!(event, HostEvent::ShareExclusions { .. })
    })
    .await;
    let HostEvent::ShareExclusions {
        directory_id: id,
        rules,
    } = event
    else {
        unreachable!();
    };
    assert_eq!(id, directory_id);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].path, Path::new("cache"));
    assert_eq!(rules[0].path_key.as_bytes(), b"cache");

    // B 接受映射并浏览：cache 整棵子树都不在对外清单里，但 A 本机文件仍在。
    connect(&mut b, a.listen_addr()).await;
    wait_for(&mut b, "B 的待接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.pending_accept)
        })
    })
    .await;
    b.send(HostCommand::AcceptMapping {
        mapping_id,
        root: b_root.clone(),
        mode: SyncMode::Loose,
    });
    wait_for(&mut b, "B 接受映射", |event| {
        mappings(event).is_some_and(|list| {
            list.iter()
                .any(|mapping| mapping.mapping_id == mapping_id && mapping.accepted)
        })
    })
    .await;
    b.send(HostCommand::BrowseMapping { mapping_id });
    let event = wait_for(
        &mut b,
        "浏览排除后的清单",
        |event| matches!(event, HostEvent::RemoteFiles(view) if view.mapping_id == mapping_id),
    )
    .await;
    let HostEvent::RemoteFiles(view) = event else {
        unreachable!();
    };
    assert!(view.error.is_none());
    assert!(
        view.entries
            .iter()
            .any(|entry| entry.path == Path::new("keep.txt"))
    );
    assert!(
        view.entries
            .iter()
            .any(|entry| entry.path == Path::new("cache2.txt"))
    );
    assert!(
        view.entries
            .iter()
            .all(|entry| entry.path != Path::new("cache") && !entry.path.starts_with("cache")),
        "排除目录不得出现在对外清单：{:?}",
        view.entries
    );
    assert!(
        a_root.join("cache/secret.bin").exists(),
        "排除不删除本机文件"
    );

    // 排除项排在前时，服务端按发布清单下标取 FileOpen 条目，不能发错文件。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
        compare: CompareMode::Hash,
    });
    let event = wait_for(&mut b, "B 的排除清单预演", |event| {
        matches!(event, HostEvent::Preview(_))
    })
    .await;
    let HostEvent::Preview(preview) = event else {
        unreachable!();
    };
    assert_eq!(preview.counts.remote_only, 2);
    b.send(HostCommand::SyncExecute {
        choices: Vec::new(),
        default_choice: None,
    });
    let event = wait_for(&mut b, "B 的排除清单同步", |event| {
        matches!(event, HostEvent::Finished(_))
    })
    .await;
    let HostEvent::Finished(summary) = event else {
        unreachable!();
    };
    assert_eq!(summary.terminal, SyncTerminalView::Consistent);
    assert_eq!(summary.pulled_files, 2);
    assert_eq!(fs::read(b_root.join("keep.txt")).unwrap(), b"keep");
    assert_eq!(
        fs::read(b_root.join("cache2.txt")).unwrap(),
        b"prefix sibling"
    );
    assert!(!b_root.join("cache").exists(), "排除子树不得下发");

    // 移除排除后清单恢复包含子树。
    a.send(HostCommand::SetShareExclusions {
        directory_id,
        paths: vec![PathBuf::from("cache")],
        excluded: false,
    });
    wait_for(
        &mut a,
        "共享排除移除",
        |event| matches!(event, HostEvent::ShareExclusions { rules, .. } if rules.is_empty()),
    )
    .await;
    b.send(HostCommand::BrowseMapping { mapping_id });
    let event = wait_for(
        &mut b,
        "浏览恢复后的清单",
        |event| matches!(event, HostEvent::RemoteFiles(view) if view.mapping_id == mapping_id),
    )
    .await;
    let HostEvent::RemoteFiles(view) = event else {
        unreachable!();
    };
    assert!(
        view.entries
            .iter()
            .any(|entry| entry.path == Path::new("cache/secret.bin")),
        "移除排除后子树应重新发布"
    );
    let after = {
        a.send(HostCommand::BrowseShareScope { directory_id });
        let event = wait_for(&mut a, "再次读取共享范围", |event| {
            matches!(event, HostEvent::ShareScope(_))
        })
        .await;
        let HostEvent::ShareScope(view) = event else {
            unreachable!();
        };
        view.entries.len()
    };
    assert_eq!(after, initial);

    b.send(HostCommand::Disconnect);
    wait_for(&mut b, "B 断开", |event| {
        matches!(event, HostEvent::Disconnected { .. })
    })
    .await;
    drop(a);
    drop(b);
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui_locale_setting_round_trips_through_host() {
    let data = temp_dir("ui-locale");
    let mut host_a = host(&data, "locale");
    ready(&mut host_a).await;
    let initial = wait_for(&mut host_a, "初始语言设置", |event| {
        matches!(event, HostEvent::UiLocale { .. })
    })
    .await;
    assert!(
        matches!(initial, HostEvent::UiLocale { locale: None }),
        "首次启动没有保存语言偏好"
    );

    host_a.send(HostCommand::SetUiLocale {
        locale: "zh-CN".to_owned(),
    });
    let saved = wait_for(&mut host_a, "保存语言设置", |event| {
        matches!(event, HostEvent::UiLocale { .. })
    })
    .await;
    assert!(matches!(
        saved,
        HostEvent::UiLocale { locale: Some(ref value) } if value == "zh-CN"
    ));
    host_a.send(HostCommand::Shutdown);
    wait_for(&mut host_a, "宿主关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    drop(host_a);

    let mut host_b = host(&data, "locale");
    ready(&mut host_b).await;
    let restored = wait_for(&mut host_b, "恢复语言设置", |event| {
        matches!(event, HostEvent::UiLocale { .. })
    })
    .await;
    assert!(matches!(
        restored,
        HostEvent::UiLocale { locale: Some(ref value) } if value == "zh-CN"
    ));
    host_b.send(HostCommand::Shutdown);
    let _ = wait_for(&mut host_b, "宿主关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    drop(host_b);
    let _ = fs::remove_dir_all(&data);
}
