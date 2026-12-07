//! M7 用户面宿主：命令 / 事件通道驱动的双端配对、映射对账与宽松同步。
//!
//! 不依赖 mDNS（`HostConfig.discovery = false`），两端用 `127.0.0.1` 直连，
//! 与 UI 使用同一条命令 / 事件通道。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, UNIX_EPOCH},
};

use localsync_engine::{
    ConflictChoice, HostCommand, HostConfig, HostEvent, HostHandle, HostTarget, MappingView,
    PreviewClass, SyncTerminalView,
};
use localsync_proto::{PeerName, SyncMode};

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
    HostHandle::spawn(HostConfig {
        data_dir: data_dir.to_path_buf(),
        peer_name: PeerName::new(name).unwrap(),
        listen: "127.0.0.1:0".parse().unwrap(),
        discovery: false,
    })
    .unwrap()
}

async fn next(handle: &mut HostHandle) -> HostEvent {
    tokio::time::timeout(Duration::from_secs(15), handle.next_event())
        .await
        .expect("等待宿主事件超时")
        .expect("宿主已停止")
}

async fn wait_for(
    handle: &mut HostHandle,
    label: &str,
    predicate: impl Fn(&HostEvent) -> bool,
) -> HostEvent {
    loop {
        let event = next(handle).await;
        if predicate(&event) {
            return event;
        }
        if let HostEvent::Error { detail } = &event {
            panic!("等待 {label} 时宿主报错：{detail}");
        }
    }
}

fn mappings(event: &HostEvent) -> Option<&[MappingView]> {
    match event {
        HostEvent::Mappings(mappings) => Some(mappings),
        _ => None,
    }
}

async fn pair(a: &mut HostHandle, b: &mut HostHandle) {
    let a_addr = a.listen_addr();
    a.send(HostCommand::Pair { target: None });
    b.send(HostCommand::Pair {
        target: Some(HostTarget::Direct(a_addr)),
    });

    let code_a = wait_for(a, "A 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let code_b = wait_for(b, "B 的短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
    let (HostEvent::PairCode { code: code_a, .. }, HostEvent::PairCode { code: code_b, .. }) =
        (code_a, code_b)
    else {
        panic!("两端都应收到短码");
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
        matches!(event, HostEvent::Shares(list) if list.len() == 1 && list[0].peer_count == 0)
    })
    .await;
    let HostEvent::Shares(list) = event else {
        unreachable!();
    };
    let share_id = list[0].share_id;

    // 配对后自动为这台设备物化映射。
    pair(&mut a, &mut b).await;
    wait_for(&mut a, "配对后共享可见", |event| {
        matches!(event, HostEvent::Shares(list) if list.iter().any(|share| share.share_id == share_id && share.peer_count == 1 && share.mapping_count == 1))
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
        matches!(event, HostEvent::Shares(list) if list.iter().any(|share| share.share_id == share_id && share.root == a_root_new))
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
        |event| matches!(event, HostEvent::Shares(list) if list.is_empty()),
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

    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Strict,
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
    assert_eq!(confirmation.deletions.len(), 1);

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
    assert_eq!(summary.deleted_files, 1);
    assert!(!b_root.join("local.txt").exists());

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
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].original, PathBuf::from("local.txt"));
    assert!(entries[0].restorable);
    let trash_id = entries[0].trash_id;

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
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].restorable, "恢复目标已存在时不得标记为可恢复");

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
    assert_eq!(entries.len(), 1);
    assert!(entries[0].restorable);

    b.send(HostCommand::TrashRestore { trash_id });
    let event = wait_for(
        &mut b,
        "B 的回收站撤销",
        |event| matches!(event, HostEvent::Trash { entries, .. } if entries.is_empty()),
    )
    .await;
    assert!(matches!(event, HostEvent::Trash { .. }));
    assert_eq!(fs::read(b_root.join("local.txt")).unwrap(), b"local only");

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

    // 预演给出冲突项与可回传的归一化键。
    b.send(HostCommand::SyncPreview {
        mapping_id,
        mode: SyncMode::Loose,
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
