//! M5 数据面：每文件一条双向流、`u32` 大端帧头、背压与干净收尾。
//!
//! 全部走 127.0.0.1 的真实 QUIC。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{net::SocketAddr, sync::Arc};

use localsync_identity::Identity;
use localsync_proto::{Capabilities, MAX_FILE_CHUNK_BYTES, PeerName};
use localsync_transport::{PeerEndpoint, TransportError};

fn peer(name: &str) -> PeerEndpoint {
    PeerEndpoint::bind(
        Identity::generate().unwrap(),
        PeerName::new(name).unwrap(),
        Capabilities::STREAMING_MANIFEST.union(Capabilities::RESUME_OFFSET),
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
    let a_session = Arc::new(dialed.unwrap());
    let b_session = Arc::new(accepted.unwrap());
    let (info_a, info_b) = tokio::join!(
        a_session.establish(Some(b.device_id())),
        b_session.establish(Some(a.device_id()))
    );
    info_a.unwrap();
    info_b.unwrap();
    (a_session, b_session)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn framed_file_bytes_stream_in_order_and_finish_cleanly() {
    let a = peer("a");
    let b = peer("b");
    let (a_session, b_session) = connect(&a, &b).await;

    let payloads: Vec<Vec<u8>> = vec![
        b"hello ".to_vec(),
        vec![0xab; 4096],
        vec![0xcd; MAX_FILE_CHUNK_BYTES],
        b"bye".to_vec(),
    ];
    let expected = payloads.clone();

    let mut sender = a_session.open_data_stream().await.unwrap();
    let receive_session = Arc::clone(&b_session);
    let send = async move {
        for payload in &payloads {
            sender.send_frame(payload).await.unwrap();
        }
        sender.finish().unwrap();
    };
    let receive = async move {
        // 接受与发送并发：quinn 的流在首次写入前不会触发对端 accept。
        let mut receiver = receive_session.accept_data_stream().await.unwrap();
        let mut received = Vec::new();
        while let Some(frame) = receiver.recv_frame().await.unwrap() {
            received.push(frame);
        }
        received
    };
    let ((), received) = tokio::join!(send, receive);
    assert_eq!(received, expected);

    a_session.close();
    b_session.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn empty_and_oversize_frames_are_rejected_before_write() {
    let a = peer("a");
    let b = peer("b");
    let (a_session, b_session) = connect(&a, &b).await;

    // 错误在本地发现，不需要对端接受流。
    let mut stream = a_session.open_data_stream().await.unwrap();

    assert!(matches!(
        stream.send_frame(&[]).await,
        Err(TransportError::Proto(
            localsync_proto::ProtoError::EmptyFileFrame
        ))
    ));
    let oversize = vec![0_u8; MAX_FILE_CHUNK_BYTES + 1];
    assert!(matches!(
        stream.send_frame(&oversize).await,
        Err(TransportError::Proto(
            localsync_proto::ProtoError::FrameTooLarge { .. }
        ))
    ));

    stream.reset();
    a_session.close();
    b_session.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn recv_frame_into_reuses_one_buffer_across_sizes() {
    let a = peer("a");
    let b = peer("b");
    let (a_session, b_session) = connect(&a, &b).await;

    // 大小交替：复用缓冲区时最容易把上一帧的尾巴当成本帧内容。
    let payloads: Vec<Vec<u8>> = vec![
        vec![0x11; 1024],
        vec![0x22; MAX_FILE_CHUNK_BYTES],
        vec![0x33; 3],
    ];
    let expected = payloads.clone();

    let mut sender = a_session.open_data_stream().await.unwrap();
    let send = async move {
        for payload in &payloads {
            sender.send_frame(payload).await.unwrap();
        }
        sender.finish().unwrap();
    };
    let receive_session = Arc::clone(&b_session);
    let receive = async move {
        let mut receiver = receive_session.accept_data_stream().await.unwrap();
        let mut buffer = Vec::new();
        let mut lengths = Vec::new();
        while let Some(len) = receiver.recv_frame_into(&mut buffer).await.unwrap() {
            assert_eq!(&buffer[..len], expected[lengths.len()].as_slice());
            lengths.push(len);
        }
        let capacity = buffer.capacity();
        (lengths, capacity)
    };
    let ((), (lengths, capacity)) = tokio::join!(send, receive);

    assert_eq!(lengths, vec![1024, MAX_FILE_CHUNK_BYTES, 3]);
    assert!(
        capacity >= MAX_FILE_CHUNK_BYTES,
        "缓冲区应保留最大帧容量，实际 {capacity}"
    );

    a_session.close();
    b_session.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn peer_reset_surfaces_as_stream_aborted_and_spares_the_session() {
    let a = peer("a");
    let b = peer("b");
    let (a_session, b_session) = connect(&a, &b).await;

    // 发送方持续写，接收方收下第一帧就放弃：写窗口被 reset 打断后必须能区分
    // “这一件被取消”和“连接坏了”——流水线拉取中止本轮时会走这条路径。
    let mut sender = a_session.open_data_stream().await.unwrap();
    let frame = vec![0x7f_u8; MAX_FILE_CHUNK_BYTES];
    let send = async move {
        let mut abort_error = None;
        for _ in 0..64 {
            match sender.send_frame(&frame).await {
                Ok(()) => {}
                Err(error) => {
                    abort_error = Some(error);
                    break;
                }
            }
        }
        sender.reset();
        abort_error
    };
    let receive_session = Arc::clone(&b_session);
    let receive = async move {
        let mut receiver = receive_session.accept_data_stream().await.unwrap();
        let mut buffer = Vec::new();
        assert!(
            receiver
                .recv_frame_into(&mut buffer)
                .await
                .unwrap()
                .is_some()
        );
        receiver.reset();
    };
    let (abort_error, ()) = tokio::join!(send, receive);

    assert!(
        matches!(abort_error, Some(TransportError::StreamAborted)),
        "对端 reset 必须映射成 StreamAborted，实际 {abort_error:?}"
    );

    // 会话仍然可用：控制流照常收发。
    b_session
        .send_message(&localsync_proto::Msg::Bye(localsync_proto::Bye {
            reason: localsync_proto::ByeReason::SessionEnd,
        }))
        .await
        .unwrap();
    let received = a_session.recv_message().await.unwrap();
    assert_eq!(received.kind(), "Bye");

    a_session.close();
    b_session.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn each_file_gets_an_independent_stream() {
    let a = peer("a");
    let b = peer("b");
    let (a_session, b_session) = connect(&a, &b).await;

    // 同时开两条文件流，各自收尾；用于证明“每文件一条流”与多路复用。
    let (first, second) = tokio::join!(a_session.open_data_stream(), a_session.open_data_stream());
    let mut first = first.unwrap();
    let mut second = second.unwrap();

    first.send_frame(b"first").await.unwrap();
    second.send_frame(b"second").await.unwrap();
    first.finish().unwrap();
    second.finish().unwrap();

    let mut received = Vec::new();
    for _ in 0..2 {
        let mut stream = b_session.accept_data_stream().await.unwrap();
        let mut file = Vec::new();
        while let Some(frame) = stream.recv_frame().await.unwrap() {
            file.extend_from_slice(&frame);
        }
        received.push(file);
    }
    assert_eq!(received.len(), 2);
    assert!(received.contains(&b"first".to_vec()));
    assert!(received.contains(&b"second".to_vec()));

    a_session.close();
    b_session.close();
}
