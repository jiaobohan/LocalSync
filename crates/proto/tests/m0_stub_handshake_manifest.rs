//! M0 退出标准：两个空实现按规格完成一次握手与清单交换。
//!
//! 这里的"空实现"是内存桩：只按 `doc/Protocol.md` 收发消息，**不** 扫描目录、
//! 不计算真实哈希、不传输文件字节。目的是在没有 transport / fs / engine 的情况下，
//! 把手握协商、映射列表、清单流式分块与代数跳过四条契约钉死。
//!
//! 生产实现里这些逻辑分散在 `transport`（M1）与 `engine`（M3），本文件不产出生产代码。

#![allow(clippy::unwrap_used, clippy::expect_used)]

use localsync_proto::{
    Bye, ByeReason, Capabilities, ChunkLimits, DeviceId, Digest, Fault, FaultCode, FrameBuffer,
    Hello, HelloAck, ManifestBegin, ManifestChunk, ManifestEnd, ManifestEntry, ManifestNotModified,
    ManifestOpen, MappingId, MappingInfo, MappingState, MappingsGet, MappingsListing, Msg,
    PROTO_VERSION, PathBytes, PeerName, ShareName, decode_frame, encode_frame, negotiate,
    verify_agreement,
};

// ---------------------------------------------------------------------------
// 内存桩
// ---------------------------------------------------------------------------

/// 一端的内存桩：一个出站字节缓冲 + 一个入站帧缓冲。
struct StubPeer {
    name: PeerName,
    device_id: DeviceId,
    version: u16,
    capabilities: Capabilities,
    generation: u64,
    manifest: Vec<ManifestEntry>,
    mappings: Vec<MappingInfo>,
    outbox: Vec<u8>,
    inbox: FrameBuffer,
}

impl StubPeer {
    fn new(
        seed: u8,
        name: &str,
        version: u16,
        capabilities: Capabilities,
        generation: u64,
        manifest: Vec<ManifestEntry>,
    ) -> Self {
        Self {
            name: PeerName::new(name).unwrap(),
            device_id: DeviceId::from_bytes([seed; 32]),
            version,
            capabilities,
            generation,
            manifest,
            mappings: Vec::new(),
            outbox: Vec::new(),
            inbox: FrameBuffer::new(),
        }
    }

    fn with_mappings(mut self, mappings: Vec<MappingInfo>) -> Self {
        self.mappings = mappings;
        self
    }

    fn hello(&self) -> Hello {
        Hello {
            protocol_version: self.version,
            capabilities: self.capabilities,
            device_id: self.device_id,
            device_name: self.name.clone(),
        }
    }

    fn hello_ack(&self, agreed: Capabilities) -> HelloAck {
        HelloAck {
            protocol_version: self.version,
            capabilities: agreed,
            device_id: self.device_id,
            device_name: self.name.clone(),
        }
    }

    fn send(&mut self, msg: Msg) {
        self.outbox.extend_from_slice(&encode_frame(&msg).unwrap());
    }

    /// 按规格回清单：代数与摘要都相同时只回 `ManifestNotModified`。
    fn answer_manifest(&mut self, mapping_id: MappingId, request: &ManifestOpen) {
        let digest = stub_manifest_digest(&self.manifest);
        if request.known_generation == Some(self.generation) && request.known_digest == Some(digest)
        {
            self.send(Msg::ManifestNotModified(ManifestNotModified {
                mapping_id,
                generation: self.generation,
            }));
            return;
        }

        self.send(Msg::ManifestBegin(ManifestBegin {
            mapping_id,
            generation: self.generation,
            entry_count: self.manifest.len() as u64,
            total_bytes: self.manifest.iter().map(|entry| entry.size).sum(),
            digest,
        }));

        let manifest = self.manifest.clone();
        let mut chunker = localsync_proto::ManifestChunker::new(ChunkLimits::default()).unwrap();
        let mut seq = 0_u32;
        for entry in &manifest {
            if let Some(entries) = chunker.push(entry.clone()).unwrap() {
                self.send(Msg::ManifestChunk(ManifestChunk { seq, entries }));
                seq += 1;
            }
        }
        if let Some(entries) = chunker.finish() {
            self.send(Msg::ManifestChunk(ManifestChunk { seq, entries }));
            seq += 1;
        }

        self.send(Msg::ManifestEnd(ManifestEnd {
            mapping_id,
            generation: self.generation,
            digest,
            chunk_count: seq,
        }));
    }
}

/// 把 `from` 的出站字节一次性搬到 `to` 的入站缓冲，并解出全部完整帧。
fn pump(from: &mut StubPeer, to: &mut StubPeer) -> Vec<Msg> {
    pump_fragmented(from, to, usize::MAX)
}

/// 同 [`pump`]，但按 `fragment` 字节切分喂入，用来验证分帧与背压边界。
fn pump_fragmented(from: &mut StubPeer, to: &mut StubPeer, fragment: usize) -> Vec<Msg> {
    let bytes = std::mem::take(&mut from.outbox);
    for chunk in bytes.chunks(fragment.max(1)) {
        to.inbox.feed(chunk).unwrap();
    }

    let mut messages = Vec::new();
    while let Some(msg) = to.inbox.next_frame().unwrap() {
        messages.push(msg);
    }
    messages
}

fn kinds(messages: &[Msg]) -> Vec<&'static str> {
    messages.iter().map(Msg::kind).collect()
}

fn expect_hello(messages: &[Msg]) -> &Hello {
    match messages {
        [Msg::Hello(hello)] => hello,
        other => panic!("期望单个 Hello，实际 {:?}", kinds(other)),
    }
}

fn expect_ack(messages: &[Msg]) -> &HelloAck {
    match messages {
        [Msg::HelloAck(ack)] => ack,
        other => panic!("期望单个 HelloAck，实际 {:?}", kinds(other)),
    }
}

// ---------------------------------------------------------------------------
// 测试专用参考实现
// ---------------------------------------------------------------------------

/// **仅测试用** 的清单摘要参考实现，不是生产哈希。
///
/// 生产摘要由 `fs` 用 BLAKE3 计算（M4），`proto` 只承载 32 字节结果。
/// 这里只需要一个确定性值来验证"传输前后摘要一致"与"代数 + 摘要可跳过交换"，
/// 因此故意不复用任何生产类型，也不追求密码学强度（AGENTS.md 第 5 节）。
fn stub_manifest_digest(entries: &[ManifestEntry]) -> Digest {
    let mut acc: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |byte: u8| {
        acc ^= u64::from(byte);
        acc = acc.wrapping_mul(0x0000_0100_0000_01b3);
    };

    for entry in entries {
        for byte in entry.path.as_bytes() {
            mix(*byte);
        }
        mix(entry.kind as u8);
        for byte in entry.size.to_le_bytes() {
            mix(byte);
        }
        for byte in entry.mtime_ns.to_le_bytes() {
            mix(byte);
        }
        if let Some(hash) = entry.hash {
            for byte in hash.as_bytes() {
                mix(*byte);
            }
        }
    }

    let mut out = [0_u8; 32];
    for (index, chunk) in out.chunks_mut(8).enumerate() {
        let value = acc ^ (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    Digest::from_bytes(out)
}

fn path(text: &str) -> PathBytes {
    PathBytes::from_utf8(text).unwrap()
}

fn stub_manifest(file_count: usize) -> Vec<ManifestEntry> {
    let mut entries = vec![ManifestEntry::dir(path("docs"), 1_700_000_000_000_000_000)];
    for index in 0..file_count {
        entries.push(ManifestEntry::file(
            path(&format!("docs/file-{index:05}.bin")),
            index as u64 * 1024 + 1,
            1_700_000_000_000_000_000 + index as i64 * 1_000_000,
            Digest::from_bytes([(index % 251) as u8; 32]),
        ));
    }
    entries
}

fn stub_caps() -> Capabilities {
    Capabilities::STREAMING_MANIFEST
        .union(Capabilities::MANIFEST_SKIP)
        .union(Capabilities::DIRTY_HINTS)
}

fn mapping_for(peer: &StubPeer, mapping_id: MappingId) -> MappingInfo {
    MappingInfo {
        mapping_id,
        name: ShareName::new("docs").unwrap(),
        generation: peer.generation,
        digest: Some(stub_manifest_digest(&peer.manifest)),
        state: MappingState::Active,
    }
}

// ---------------------------------------------------------------------------
// 握手
// ---------------------------------------------------------------------------

/// 按规格执行一次对称握手，返回协商出的能力位。
fn handshake(a: &mut StubPeer, b: &mut StubPeer) -> Capabilities {
    let a_hello = a.hello();
    let b_hello = b.hello();
    a.send(Msg::Hello(a_hello.clone()));
    b.send(Msg::Hello(b_hello.clone()));

    let a_received = pump(b, a);
    let b_received = pump(a, b);
    assert_eq!(a_received.len(), 1, "握手阶段一次只允许一条消息");
    assert_eq!(b_received.len(), 1);

    let b_hello = expect_hello(&a_received);
    let a_hello_from_wire = expect_hello(&b_received);

    let a_agreed = negotiate(
        a.version,
        a.capabilities,
        b_hello.protocol_version,
        b_hello.capabilities,
    )
    .unwrap();
    let b_agreed = negotiate(
        b.version,
        b.capabilities,
        a_hello_from_wire.protocol_version,
        a_hello_from_wire.capabilities,
    )
    .unwrap();
    assert_eq!(a_agreed, b_agreed, "两端必须算出同一交集");

    a.send(Msg::HelloAck(a.hello_ack(a_agreed)));
    b.send(Msg::HelloAck(b.hello_ack(b_agreed)));

    let a_ack = pump(b, a);
    let b_ack = pump(a, b);
    verify_agreement(a_agreed, expect_ack(&a_ack).capabilities).unwrap();
    verify_agreement(b_agreed, expect_ack(&b_ack).capabilities).unwrap();

    a_agreed
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[test]
fn m0_stub_handshake_and_manifest_exchange() {
    let mapping_id = MappingId::from_bytes([0x42; 16]);

    // B 是源端：持有 1200 个文件 + 1 个目录，代数 7。
    let mut b = StubPeer::new(
        2,
        "phone",
        PROTO_VERSION,
        stub_caps(),
        7,
        stub_manifest(1200),
    );
    let b_mappings = vec![mapping_for(&b, mapping_id)];
    b = b.with_mappings(b_mappings);

    // A 是拉取方：能力更全，但协商结果应是交集。
    let mut a = StubPeer::new(
        1,
        "desktop",
        PROTO_VERSION,
        Capabilities::STREAMING_MANIFEST.union(Capabilities::RESUME_OFFSET),
        0,
        Vec::new(),
    );

    // 1. 握手：交集、回显校验。
    let agreed = handshake(&mut a, &mut b);
    assert_eq!(agreed, Capabilities::STREAMING_MANIFEST);
    assert!(!agreed.contains(Capabilities::RESUME_OFFSET));
    assert!(!agreed.contains(Capabilities::MANIFEST_SKIP));

    // 2. 映射列表：A 问，B 答。
    a.send(Msg::MappingsGet(MappingsGet));
    let request = pump(&mut a, &mut b);
    assert_eq!(kinds(&request), vec!["MappingsGet"]);

    let listing = b.mappings.clone();
    b.send(Msg::MappingsListing(MappingsListing { mappings: listing }));
    let response = pump(&mut b, &mut a);
    let mapping = match response.as_slice() {
        [Msg::MappingsListing(listing)] => {
            assert_eq!(listing.mappings.len(), 1);
            listing.mappings[0].clone()
        }
        other => panic!("期望 MappingsListing，实际 {:?}", kinds(other)),
    };
    assert_eq!(mapping.mapping_id, mapping_id);
    assert_eq!(mapping.generation, 7);
    assert_eq!(mapping.name.as_str(), "docs");
    assert_eq!(mapping.state, MappingState::Active);
    assert_eq!(mapping.digest, Some(stub_manifest_digest(&b.manifest)));

    // 3. 清单交换：首次不知道代数与摘要，必须走完整流。
    let open = ManifestOpen {
        mapping_id,
        known_generation: None,
        known_digest: None,
    };
    a.send(Msg::ManifestOpen(open.clone()));
    let _ = pump(&mut a, &mut b);
    b.answer_manifest(mapping_id, &open);

    // 逐字节投递，验证长度前缀切分在任意分片下都成立。
    let stream = pump_fragmented(&mut b, &mut a, 1);
    assert_eq!(
        stream.first().map(Msg::kind),
        Some("ManifestBegin"),
        "清单流必须以 ManifestBegin 起始"
    );
    assert_eq!(stream.last().map(Msg::kind), Some("ManifestEnd"));

    let begin = match &stream[0] {
        Msg::ManifestBegin(begin) => *begin,
        other => panic!("期望 ManifestBegin，实际 {}", other.kind()),
    };
    let end = match stream.last() {
        Some(Msg::ManifestEnd(end)) => *end,
        _ => unreachable!(),
    };
    assert_eq!(begin.mapping_id, mapping_id);
    assert_eq!(begin.generation, 7);
    assert_eq!(begin.entry_count, 1201);
    assert_eq!(begin.total_bytes, b.manifest.iter().map(|e| e.size).sum());
    assert_eq!(begin.digest, stub_manifest_digest(&b.manifest));
    assert_eq!(end.digest, begin.digest);
    assert_eq!(end.generation, begin.generation);
    assert_eq!(
        end.chunk_count as usize,
        stream.len() - 2,
        "chunk_count 必须等于实际块数"
    );

    // 4. 逐块校验：seq 连续、条数与字节上限、重组后与源端清单一致。
    let mut reassembled = Vec::new();
    let mut expected_seq = 0_u32;
    for msg in &stream[1..stream.len() - 1] {
        let chunk = match msg {
            Msg::ManifestChunk(chunk) => chunk,
            other => panic!("清单流中只允许 ManifestChunk，实际 {}", other.kind()),
        };
        assert_eq!(chunk.seq, expected_seq, "seq 必须从 0 连续递增");
        expected_seq += 1;
        assert!(
            chunk.entries.len() <= localsync_proto::MAX_ENTRIES_PER_CHUNK,
            "单块条目数超限"
        );
        assert!(
            encode_frame(msg).unwrap().len() <= localsync_proto::MAX_CONTROL_FRAME_BYTES,
            "单块内容超过控制帧上限"
        );
        for entry in &chunk.entries {
            entry.validate().unwrap();
        }
        reassembled.extend(chunk.entries.iter().cloned());
    }
    assert_eq!(expected_seq, end.chunk_count);
    assert_eq!(reassembled, b.manifest, "重组后的清单必须与源端逐条一致");
    assert_eq!(reassembled.len() as u64, begin.entry_count);
    assert_eq!(stub_manifest_digest(&reassembled), begin.digest);

    // 5. 第二轮：代数与摘要都未变 → 只回 ManifestNotModified，不发任何块。
    let second = ManifestOpen {
        mapping_id,
        known_generation: Some(begin.generation),
        known_digest: Some(begin.digest),
    };
    a.send(Msg::ManifestOpen(second.clone()));
    let _ = pump(&mut a, &mut b);
    b.answer_manifest(mapping_id, &second);

    let skipped = pump(&mut b, &mut a);
    assert_eq!(skipped.len(), 1, "代数未变时不得交换清单");
    match &skipped[0] {
        Msg::ManifestNotModified(not_modified) => {
            assert_eq!(not_modified.generation, begin.generation);
            assert_eq!(not_modified.mapping_id, mapping_id);
        }
        other => panic!("期望 ManifestNotModified，实际 {}", other.kind()),
    }
}

#[test]
fn m0_stub_rejects_incompatible_version() {
    let mut a = StubPeer::new(1, "desktop", PROTO_VERSION, stub_caps(), 0, Vec::new());
    let mut b = StubPeer::new(2, "tablet", PROTO_VERSION + 1, stub_caps(), 0, Vec::new());

    a.send(Msg::Hello(a.hello()));
    b.send(Msg::Hello(b.hello()));

    let received = pump(&mut b, &mut a);
    let _ = pump(&mut a, &mut b);
    let hello = expect_hello(&received);
    let error = negotiate(
        a.version,
        a.capabilities,
        hello.protocol_version,
        hello.capabilities,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        localsync_proto::ProtoError::VersionMismatch { .. }
    ));

    // 规格要求：不兼容时明确提示升级，而不是静默断开。
    a.send(Msg::Fault(Fault {
        code: FaultCode::UpgradeRequired,
        detail: "对端协议版本 3，本端 2，请升级".to_owned(),
    }));
    a.send(Msg::Bye(Bye {
        reason: ByeReason::ProtocolFault,
    }));

    let reply = pump(&mut a, &mut b);
    assert_eq!(kinds(&reply), vec!["Fault", "Bye"]);
    match &reply[0] {
        Msg::Fault(fault) => assert_eq!(fault.code, FaultCode::UpgradeRequired),
        other => panic!("期望 Fault，实际 {}", other.kind()),
    }
}

#[test]
fn m0_stub_rejects_missing_required_capability() {
    let mut a = StubPeer::new(1, "desktop", PROTO_VERSION, stub_caps(), 0, Vec::new());
    let mut b = StubPeer::new(
        2,
        "old-client",
        PROTO_VERSION,
        Capabilities::NONE,
        0,
        Vec::new(),
    );

    a.send(Msg::Hello(a.hello()));
    b.send(Msg::Hello(b.hello()));

    let received = pump(&mut b, &mut a);
    let hello = expect_hello(&received);
    let error = negotiate(
        a.version,
        a.capabilities,
        hello.protocol_version,
        hello.capabilities,
    )
    .unwrap_err();
    match error {
        localsync_proto::ProtoError::MissingCapability { missing } => {
            assert_eq!(missing, Capabilities::STREAMING_MANIFEST);
        }
        other => panic!("期望 MissingCapability，实际 {other:?}"),
    }

    // 空清单也必须能正确编码（0 块 → ManifestEnd.chunk_count = 0）。
    let mapping_id = MappingId::from_bytes([3; 16]);
    b.send(Msg::ManifestBegin(ManifestBegin {
        mapping_id,
        generation: 0,
        entry_count: 0,
        total_bytes: 0,
        digest: stub_manifest_digest(&[]),
    }));
    b.send(Msg::ManifestEnd(ManifestEnd {
        mapping_id,
        generation: 0,
        digest: stub_manifest_digest(&[]),
        chunk_count: 0,
    }));

    let stream = pump(&mut b, &mut a);
    let frame = encode_frame(&stream[0]).unwrap();
    assert_eq!(decode_frame(&frame).unwrap(), stream[0]);
}
