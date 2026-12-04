//! M1 传输层验收：回环建连、SPKI 固定、双向握手、连接仲裁。
//!
//! 全部走 127.0.0.1 的真实 QUIC 连接，不依赖外网、不依赖发现（mDNS 在后续切片）。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{net::SocketAddr, sync::Arc, time::Duration};

use localsync_identity::Identity;
use localsync_proto::{Bye, ByeReason, Capabilities, DeviceId, Digest, Msg, PairConfirm, PeerName};
use localsync_transport::{PeerEndpoint, Side, TransportError, keep_connection};

fn capabilities() -> Capabilities {
    Capabilities::STREAMING_MANIFEST.union(Capabilities::MANIFEST_SKIP)
}

fn peer(name: &str) -> PeerEndpoint {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_peers_complete_handshake() {
    let a = Arc::new(peer("desktop"));
    let b = Arc::new(peer("phone"));
    let (a_id, b_id) = (a.device_id(), b.device_id());

    let (dialed, accepted) = tokio::join!(a.dial(loopback(&b), Some(b_id)), b.accept());
    let (a_session, b_session) = (dialed.unwrap(), accepted.unwrap());

    // 设备 ID 由证书 SPKI 得出，不是对端自称。
    assert_eq!(a_session.peer_device_id(), b_id);
    assert_eq!(b_session.peer_device_id(), a_id);
    assert_eq!(a_session.local_side(), Side::Client);
    assert_eq!(b_session.local_side(), Side::Server);

    let (info_a, info_b) = tokio::join!(
        a_session.establish(Some(b_id)),
        b_session.establish(Some(a_id))
    );
    let (info_a, info_b) = (info_a.unwrap(), info_b.unwrap());

    assert_eq!(info_a.peer_device_id, b_id);
    assert_eq!(info_b.peer_device_id, a_id);
    assert_eq!(info_a.peer_name.as_str(), "phone");
    assert_eq!(info_b.peer_name.as_str(), "desktop");
    assert_eq!(info_a.capabilities, capabilities());
    assert_eq!(info_a.capabilities, info_b.capabilities);
    assert_eq!(info_a.local_side, Side::Client);
    assert_eq!(info_b.local_side, Side::Server);

    a_session.close();
    b_session.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dial_rejects_unexpected_peer_identity() {
    let a = peer("a");
    let b = Arc::new(peer("b"));
    let bogus = DeviceId::from_bytes([0xab; 32]);

    // 服务端必须同时 accept：quinn 的入站连接在 accept 之前不会回证书，
    // 否则客户端只能等到 idle timeout 才失败（30s），测试会变成慢用例。
    let (dialed, _accepted) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), a.dial(loopback(&b), Some(bogus))),
        b.accept()
    );

    let error = dialed
        .expect("SPKI 固定不匹配时必须快速失败，而不是等到 idle timeout")
        .expect_err("SPKI 固定不匹配时必须拒绝建连");
    assert!(
        !matches!(error, TransportError::EndpointClosed),
        "应当是 TLS 校验失败，而不是端点问题：{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_dial_keeps_exactly_one_connection() {
    let a = Arc::new(peer("a"));
    let b = Arc::new(peer("b"));
    let (a_id, b_id) = (a.device_id(), b.device_id());

    // 两端同时发起、同时接受：各自会看到一条出站 + 一条入站。
    let (a_out, b_out, a_in, b_in) = tokio::join!(
        a.dial(loopback(&b), Some(b_id)),
        b.dial(loopback(&a), Some(a_id)),
        a.accept(),
        b.accept(),
    );
    let (a_out, b_out, a_in, b_in) = (a_out.unwrap(), b_out.unwrap(), a_in.unwrap(), b_in.unwrap());

    let a_kept: Vec<_> = [a_out, a_in]
        .into_iter()
        .filter(|session| !session.is_redundant())
        .collect();
    let b_kept: Vec<_> = [b_out, b_in]
        .into_iter()
        .filter(|session| !session.is_redundant())
        .collect();

    assert_eq!(a_kept.len(), 1, "A 端必须只保留一条连接");
    assert_eq!(b_kept.len(), 1, "B 端必须只保留一条连接");

    // 保留的是同一条物理连接：角色互补，且远端地址对得上。
    assert_ne!(
        a_kept[0].local_side(),
        b_kept[0].local_side(),
        "两端对同一条连接的 QUIC 角色必须互补"
    );
    assert_eq!(a_kept[0].remote_address(), loopback(&b));
    assert_eq!(b_kept[0].remote_address(), loopback(&a));

    // 与被丢弃的连接对比：丢弃的那条恰好是"大 ID 作为 client"的那条。
    let (small_side, large_side) = if a_id < b_id {
        (Side::Client, Side::Server)
    } else {
        (Side::Server, Side::Client)
    };
    if a_id < b_id {
        assert_eq!(a_kept[0].local_side(), small_side);
        assert_eq!(b_kept[0].local_side(), large_side);
    }
    assert!(keep_connection(a_id, b_id, a_kept[0].local_side()));

    a_kept[0].close();
    b_kept[0].close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn establish_rejects_wrong_expected_peer() {
    let a = Arc::new(peer("a"));
    let b = Arc::new(peer("b"));
    let (a_id, b_id) = (a.device_id(), b.device_id());

    let (dialed, accepted) = tokio::join!(a.dial(loopback(&b), Some(b_id)), b.accept());
    let (a_session, b_session) = (dialed.unwrap(), accepted.unwrap());

    let bogus = DeviceId::from_bytes([0xcd; 32]);
    let (result_a, _) = tokio::join!(a_session.establish(Some(bogus)), async {
        // 对端只等一小会儿：本端在写任何字节前就拒绝了。
        tokio::time::timeout(Duration::from_millis(300), b_session.establish(Some(a_id))).await
    });

    assert!(matches!(
        result_a,
        Err(TransportError::DeviceIdMismatch { .. })
    ));
    assert!(result_a.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_fails_on_capability_echo_mismatch() {
    // 能力位不一致无法用公开 API 伪造；这里验证协商本身是严格相等判定：
    // 本端要求 STREAMING_MANIFEST，对端没有该位时 negotiate 直接失败（见 proto 单元测试）。
    // 本用例确认 transport 把该失败原样透出，而不是吞掉。
    let a = Arc::new(peer("a"));
    let b = Arc::new(
        PeerEndpoint::bind(
            Identity::generate().unwrap(),
            PeerName::new("no-streaming").unwrap(),
            Capabilities::NONE,
            "0.0.0.0:0".parse().unwrap(),
        )
        .unwrap(),
    );

    let (dialed, accepted) = tokio::join!(a.dial(loopback(&b), Some(b.device_id())), b.accept());
    let (a_session, b_session) = (dialed.unwrap(), accepted.unwrap());

    let (result_a, _) = tokio::join!(a_session.establish(Some(b.device_id())), async {
        tokio::time::timeout(
            Duration::from_millis(300),
            b_session.establish(Some(a.device_id())),
        )
        .await
    });

    assert!(matches!(
        result_a,
        Err(TransportError::Proto(
            localsync_proto::ProtoError::MissingCapability { .. }
        ))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_stream_survives_handshake_and_exporter_matches() {
    let a = Arc::new(peer("a"));
    let b = Arc::new(peer("b"));
    let (a_id, b_id) = (a.device_id(), b.device_id());

    let (dialed, accepted) = tokio::join!(a.dial(loopback(&b), Some(b_id)), b.accept());
    let (a_session, b_session) = (dialed.unwrap(), accepted.unwrap());

    // 握手前不能使用控制流。
    assert!(matches!(
        a_session
            .send_message(&Msg::Bye(Bye {
                reason: ByeReason::SessionEnd
            }))
            .await,
        Err(TransportError::ControlChannelUnavailable)
    ));

    let (info_a, info_b) = tokio::join!(
        a_session.establish(Some(b_id)),
        b_session.establish(Some(a_id))
    );
    let (info_a, info_b) = (info_a.unwrap(), info_b.unwrap());
    assert_eq!(info_a.peer_public_key, b_session.local_public_key());
    assert_eq!(info_b.peer_public_key, a_session.local_public_key());
    assert_eq!(a_session.peer_public_key(), b_session.local_public_key());

    // 重复握手必须被拒绝，而不是在已有控制流上再开一条。
    assert!(matches!(
        a_session.establish(Some(b_id)).await,
        Err(TransportError::AlreadyEstablished)
    ));

    // TLS exporter：两端同 label / context / 长度必须得到相同字节。
    let mut exporter_a = [0_u8; 32];
    let mut exporter_b = [0_u8; 32];
    a_session
        .export_keying_material(b"localsync pairing v1", b"", &mut exporter_a)
        .unwrap();
    b_session
        .export_keying_material(b"localsync pairing v1", b"", &mut exporter_b)
        .unwrap();
    assert_eq!(exporter_a, exporter_b);
    assert_ne!(exporter_a, [0_u8; 32]);

    // 两端先各写后各读：握手后控制流保持打开，不会因 finish 而读到 EOF。
    let from_a = Msg::PairConfirm(PairConfirm {
        code_hash: Digest::from_bytes([0x11; 32]),
    });
    let from_b = Msg::PairConfirm(PairConfirm {
        code_hash: Digest::from_bytes([0x22; 32]),
    });
    let (sent_a, sent_b) = tokio::join!(
        a_session.send_message(&from_a),
        b_session.send_message(&from_b)
    );
    sent_a.unwrap();
    sent_b.unwrap();

    let (recv_a, recv_b) = tokio::join!(a_session.recv_message(), b_session.recv_message());
    assert_eq!(recv_a.unwrap(), from_b);
    assert_eq!(recv_b.unwrap(), from_a);

    a_session.close();
    b_session.close();
}
