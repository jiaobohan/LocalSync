//! M11 临时直传：不依赖共享目录，接收端确认后逐文件校验原子落盘。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, UNIX_EPOCH},
};

use localsync_engine::{HostCommand, HostConfig, HostEvent, HostHandle, HostTarget};
use localsync_proto::PeerName;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "localsync-m11-{label}-{}-{}-{}",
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
        pair_request_ttl: Duration::from_secs(60),
    })
    .unwrap()
}

async fn wait_for(
    handle: &mut HostHandle,
    label: &str,
    predicate: impl Fn(&HostEvent) -> bool,
) -> HostEvent {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(20), handle.next_event())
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

async fn ready(handle: &mut HostHandle) {
    wait_for(handle, "就绪", |event| {
        matches!(event, HostEvent::Ready { .. })
    })
    .await;
}

async fn pair(a: &mut HostHandle, b: &mut HostHandle) {
    let a_addr = a.listen_addr();
    b.send(HostCommand::Pair {
        target: HostTarget::Direct(a_addr),
    });
    wait_for(a, "A 配对请求", |event| {
        matches!(event, HostEvent::PairRequest { .. })
    })
    .await;
    wait_for(b, "B 短码", |event| {
        matches!(event, HostEvent::PairCode { .. })
    })
    .await;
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
    wait_for(
        handle,
        "连接建立",
        |event| matches!(event, HostEvent::Connected(connection) if connection.trusted),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn direct_transfer_without_any_shared_folder_saves_into_chosen_directory() {
    let a_data = temp_dir("a-data");
    let b_data = temp_dir("b-data");
    let source_dir = temp_dir("source");
    let download_dir = temp_dir("download");

    let mut a = host(&a_data, "sender");
    let mut b = host(&b_data, "receiver");
    ready(&mut a).await;
    ready(&mut b).await;
    pair(&mut a, &mut b).await;
    let a_addr = a.listen_addr();
    connect(&mut b, a_addr).await;

    let first = source_dir.join("report.txt");
    let second = source_dir.join("数据.bin");
    fs::write(&first, b"hello direct").unwrap();
    fs::write(&second, vec![7_u8; 300_000]).unwrap();
    // 目标目录已有同名文件：接收端不得覆盖，应自动避让。
    fs::write(download_dir.join("report.txt"), b"keep me").unwrap();

    a.send(HostCommand::SendFiles {
        paths: vec![first.clone(), second.clone()],
    });

    let offered = wait_for(&mut b, "接收端收到直传请求", |event| {
        matches!(event, HostEvent::TransferOffered { .. })
    })
    .await;
    let HostEvent::TransferOffered {
        transfer_id,
        files,
        default_dir,
        default_error,
    } = offered
    else {
        unreachable!();
    };
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].name, "report.txt");
    assert_eq!(files[1].size, 300_000);
    assert!(default_dir.is_none(), "未设置默认下载目录时必须为空");
    assert!(default_error.is_none());

    b.send(HostCommand::AcceptTransfer {
        directory: Some(download_dir.clone()),
    });
    wait_for(&mut b, "接收端直传结束", |event| {
        matches!(event, HostEvent::TransferFinished { transfer_id: id, outgoing: false, detail: None, .. } if *id == transfer_id)
    })
    .await;
    wait_for(&mut a, "发送端直传结束", |event| {
        matches!(event, HostEvent::TransferFinished { transfer_id: id, outgoing: true, detail: None, .. } if *id == transfer_id)
    })
    .await;

    assert_eq!(
        fs::read(download_dir.join("report.txt (1)")).unwrap(),
        b"hello direct"
    );
    assert_eq!(
        fs::read(download_dir.join("report.txt")).unwrap(),
        b"keep me"
    );
    assert_eq!(
        fs::read(download_dir.join("数据.bin")).unwrap(),
        vec![7_u8; 300_000]
    );
    // 临时文件不残留。
    let leftovers: Vec<_> = fs::read_dir(&download_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("localsync-transfer"))
        .collect();
    assert!(leftovers.is_empty(), "临时文件应清理：{leftovers:?}");

    a.send(HostCommand::Shutdown);
    b.send(HostCommand::Shutdown);
    let _ = wait_for(&mut a, "A 关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    let _ = wait_for(&mut b, "B 关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&source_dir);
    let _ = fs::remove_dir_all(&download_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn default_download_dir_setting_is_used_and_cleared_with_app_data() {
    let data = temp_dir("download-setting");
    let download = temp_dir("default-download");
    let mut handle = host(&data, "device");
    ready(&mut handle).await;
    let initial = wait_for(&mut handle, "默认下载目录", |event| {
        matches!(event, HostEvent::DownloadDir { .. })
    })
    .await;
    assert!(matches!(initial, HostEvent::DownloadDir { path: None }));

    handle.send(HostCommand::SetDownloadDir {
        path: Some(download.clone()),
    });
    let saved = wait_for(&mut handle, "保存默认下载目录", |event| {
        matches!(event, HostEvent::DownloadDir { path: Some(_) })
    })
    .await;
    let HostEvent::DownloadDir { path: Some(path) } = saved else {
        unreachable!();
    };
    assert_eq!(path, fs::canonicalize(&download).unwrap());

    handle.send(HostCommand::ClearAppData);
    let cleared = wait_for(&mut handle, "清理后默认下载目录", |event| {
        matches!(event, HostEvent::DownloadDir { path: None })
    })
    .await;
    assert!(matches!(cleared, HostEvent::DownloadDir { path: None }));

    handle.send(HostCommand::Shutdown);
    let _ = wait_for(&mut handle, "关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    let _ = fs::remove_dir_all(&data);
    let _ = fs::remove_dir_all(&download);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn incoming_offer_can_be_rejected_without_writing_files() {
    let a_data = temp_dir("reject-a");
    let b_data = temp_dir("reject-b");
    let source = temp_dir("reject-source");
    let download = temp_dir("reject-download");
    let mut a = host(&a_data, "sender");
    let mut b = host(&b_data, "receiver");
    ready(&mut a).await;
    ready(&mut b).await;
    pair(&mut a, &mut b).await;
    let a_addr = a.listen_addr();
    connect(&mut b, a_addr).await;
    let file = source.join("no.txt");
    fs::write(&file, b"nope").unwrap();
    a.send(HostCommand::SendFiles { paths: vec![file] });
    wait_for(&mut b, "收到请求", |event| {
        matches!(event, HostEvent::TransferOffered { .. })
    })
    .await;
    b.send(HostCommand::RejectTransfer);
    let finished = wait_for(&mut a, "发送端被拒绝", |event| {
        matches!(
            event,
            HostEvent::TransferFinished {
                outgoing: true,
                cancelled: true,
                ..
            }
        )
    })
    .await;
    let HostEvent::TransferFinished {
        detail,
        outgoing,
        cancelled,
        ..
    } = finished
    else {
        unreachable!();
    };
    assert!(outgoing);
    assert!(cancelled);
    assert!(detail.is_some());
    let entries: Vec<_> = fs::read_dir(&download).unwrap().collect();
    assert!(entries.is_empty());

    a.send(HostCommand::Shutdown);
    b.send(HostCommand::Shutdown);
    let _ = wait_for(&mut a, "A 关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    let _ = wait_for(&mut b, "B 关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&source);
    let _ = fs::remove_dir_all(&download);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn configured_default_download_dir_is_used_when_accepting_without_override() {
    let a_data = temp_dir("default-a");
    let b_data = temp_dir("default-b");
    let source = temp_dir("default-source");
    let download = temp_dir("default-target");
    let mut a = host(&a_data, "sender");
    let mut b = host(&b_data, "receiver");
    ready(&mut a).await;
    ready(&mut b).await;
    b.send(HostCommand::SetDownloadDir {
        path: Some(download.clone()),
    });
    wait_for(&mut b, "默认下载目录保存", |event| {
        matches!(event, HostEvent::DownloadDir { path: Some(_) })
    })
    .await;
    pair(&mut a, &mut b).await;
    let a_addr = a.listen_addr();
    connect(&mut b, a_addr).await;
    let file = source.join("default.txt");
    fs::write(&file, b"from default dir").unwrap();
    a.send(HostCommand::SendFiles { paths: vec![file] });
    let offered = wait_for(&mut b, "收到直传请求", |event| {
        matches!(event, HostEvent::TransferOffered { .. })
    })
    .await;
    let HostEvent::TransferOffered {
        default_dir,
        default_error,
        ..
    } = offered
    else {
        unreachable!();
    };
    assert_eq!(default_dir, Some(fs::canonicalize(&download).unwrap()));
    assert!(default_error.is_none());
    b.send(HostCommand::AcceptTransfer { directory: None });
    wait_for(&mut b, "接收完成", |event| {
        matches!(
            event,
            HostEvent::TransferFinished {
                outgoing: false,
                detail: None,
                ..
            }
        )
    })
    .await;
    wait_for(&mut a, "发送完成", |event| {
        matches!(
            event,
            HostEvent::TransferFinished {
                outgoing: true,
                detail: None,
                ..
            }
        )
    })
    .await;
    assert_eq!(
        fs::read(download.join("default.txt")).unwrap(),
        b"from default dir"
    );
    a.send(HostCommand::Shutdown);
    b.send(HostCommand::Shutdown);
    let _ = wait_for(&mut a, "A 关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    let _ = wait_for(&mut b, "B 关闭", |event| {
        matches!(event, HostEvent::Shutdown)
    })
    .await;
    let _ = fs::remove_dir_all(&a_data);
    let _ = fs::remove_dir_all(&b_data);
    let _ = fs::remove_dir_all(&source);
    let _ = fs::remove_dir_all(&download);
}
