//! 恶意清单语料。
//!
//! 两类语料：
//!
//! - **语义语料**（可公开构造的 `Msg`）：结构合法但内容有害，用于驱动真实引擎；
//! - **线缆语料**（绕过 `Msg::validate` 直接 bincode 编码）：结构非法，用于验证
//!   解码层在进入引擎前就拒绝。
//!
//! 所有用例都只作用于临时目录；语料本身是确定性数据，可重复运行。
//! 新增语料请同步 `doc/Testing.md`「恶意清单语料」。

use localsync_proto::{
    Bye, ByeReason, Digest, EntryKind, FileId, ManifestBegin, ManifestChunk, ManifestEnd,
    ManifestEntry, MappingId, Msg, PathBytes, PathEncoding, encode_frame,
};
use serde::Serialize;

use localsync_fs::digest_entries;

/// 引擎级语料：对端发来的消息序列。
#[derive(Debug, Clone)]
pub struct ManifestCase {
    /// 用例名。
    pub name: &'static str,
    /// 发送顺序。
    pub messages: Vec<Msg>,
}

/// 构造一个文件条目。
#[must_use]
pub fn file(name: &str, size: u64, seed: u8) -> ManifestEntry {
    ManifestEntry::file(
        PathBytes::from_utf8(name).expect("语料路径合法"),
        size,
        1_700_000_000_000_000_000,
        Digest::from_bytes([seed; 32]),
    )
}

/// 按规范顺序生成一份完整清单流（Begin + 单块 + End）。
#[must_use]
pub fn manifest_flow(
    mapping: MappingId,
    generation: u64,
    mut entries: Vec<ManifestEntry>,
) -> Vec<Msg> {
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    let digest = digest_entries(&entries);
    let total_bytes = entries
        .iter()
        .filter(|entry| !entry.is_dir())
        .map(|entry| entry.size)
        .sum();
    let entry_count = entries.len() as u64;
    let chunk_count = u32::from(!entries.is_empty());
    let mut messages = vec![Msg::ManifestBegin(ManifestBegin {
        mapping_id: mapping,
        generation,
        entry_count,
        total_bytes,
        digest,
    })];
    if !entries.is_empty() {
        messages.push(Msg::ManifestChunk(ManifestChunk { seq: 0, entries }));
    }
    messages.push(Msg::ManifestEnd(ManifestEnd {
        mapping_id: mapping,
        generation,
        digest,
        chunk_count,
    }));
    messages
}

/// 接收侧应当整轮作废的语义语料。
#[must_use]
pub fn fetch_reject_cases(mapping: MappingId) -> Vec<ManifestCase> {
    let entry = file("ok.txt", 4, 7);
    let digest = digest_entries([&entry]);
    let empty = Digest::from_bytes([0; 32]);

    vec![
        ManifestCase {
            name: "entry-count-mismatch",
            messages: vec![
                Msg::ManifestBegin(ManifestBegin {
                    mapping_id: mapping,
                    generation: 3,
                    entry_count: 2,
                    total_bytes: 4,
                    digest,
                }),
                Msg::ManifestChunk(ManifestChunk {
                    seq: 0,
                    entries: vec![entry.clone()],
                }),
                Msg::ManifestEnd(ManifestEnd {
                    mapping_id: mapping,
                    generation: 3,
                    digest,
                    chunk_count: 1,
                }),
            ],
        },
        ManifestCase {
            name: "total-bytes-overflow",
            messages: vec![
                Msg::ManifestBegin(ManifestBegin {
                    mapping_id: mapping,
                    generation: 3,
                    entry_count: 1,
                    total_bytes: 3,
                    digest,
                }),
                Msg::ManifestChunk(ManifestChunk {
                    seq: 0,
                    entries: vec![entry.clone()],
                }),
                Msg::ManifestEnd(ManifestEnd {
                    mapping_id: mapping,
                    generation: 3,
                    digest,
                    chunk_count: 1,
                }),
            ],
        },
        ManifestCase {
            name: "sequence-gap",
            messages: vec![
                Msg::ManifestBegin(ManifestBegin {
                    mapping_id: mapping,
                    generation: 3,
                    entry_count: 1,
                    total_bytes: 4,
                    digest,
                }),
                Msg::ManifestChunk(ManifestChunk {
                    seq: 7,
                    entries: vec![entry.clone()],
                }),
                Msg::ManifestEnd(ManifestEnd {
                    mapping_id: mapping,
                    generation: 3,
                    digest,
                    chunk_count: 1,
                }),
            ],
        },
        ManifestCase {
            name: "digest-mismatch",
            messages: vec![
                Msg::ManifestBegin(ManifestBegin {
                    mapping_id: mapping,
                    generation: 3,
                    entry_count: 1,
                    total_bytes: 4,
                    digest: empty,
                }),
                Msg::ManifestChunk(ManifestChunk {
                    seq: 0,
                    entries: vec![entry.clone()],
                }),
                Msg::ManifestEnd(ManifestEnd {
                    mapping_id: mapping,
                    generation: 3,
                    digest: empty,
                    chunk_count: 1,
                }),
            ],
        },
        ManifestCase {
            name: "chunk-count-mismatch",
            messages: vec![
                Msg::ManifestBegin(ManifestBegin {
                    mapping_id: mapping,
                    generation: 3,
                    entry_count: 1,
                    total_bytes: 4,
                    digest,
                }),
                Msg::ManifestChunk(ManifestChunk {
                    seq: 0,
                    entries: vec![entry],
                }),
                Msg::ManifestEnd(ManifestEnd {
                    mapping_id: mapping,
                    generation: 3,
                    digest,
                    chunk_count: 2,
                }),
            ],
        },
    ]
}

/// 结构合法但会触发本机写入护栏的清单。
#[must_use]
pub fn semantic_cases(mapping: MappingId) -> Vec<ManifestCase> {
    vec![
        ManifestCase {
            name: "reserved-localsync-prefix",
            messages: manifest_flow(mapping, 11, vec![file(".localsync/evil.txt", 1, 1)]),
        },
        ManifestCase {
            name: "case-fold-collision",
            messages: manifest_flow(mapping, 12, vec![file("A.txt", 1, 2), file("a.txt", 2, 3)]),
        },
        ManifestCase {
            name: "windows-reserved-name",
            messages: manifest_flow(mapping, 13, vec![file("CON.txt", 1, 4)]),
        },
    ]
}

/// 解码层应当拒绝的线缆帧。
#[derive(Debug, Clone)]
pub struct WireCase {
    /// 用例名。
    pub name: &'static str,
    /// 完整帧（含 `u32` 长度前缀）。
    pub frame: Vec<u8>,
}

/// 生成合法的清单流帧，供变异 fuzz 当种子。
#[must_use]
pub fn valid_seed_frames(mapping: MappingId) -> Vec<Vec<u8>> {
    manifest_flow(
        mapping,
        21,
        vec![file("a.txt", 1, 5), file("b/c.txt", 2, 6)],
    )
    .iter()
    .filter_map(|msg| encode_frame(msg).ok())
    .collect()
}

#[derive(Debug, Serialize)]
struct RawPath {
    encoding: PathEncoding,
    bytes: Vec<u8>,
}

#[derive(Debug, Serialize)]
struct RawEntry {
    path: RawPath,
    kind: EntryKind,
    size: u64,
    mtime_ns: i64,
    hash: Option<Digest>,
    file_id: Option<FileId>,
}

#[derive(Debug, Serialize)]
struct RawChunk {
    seq: u32,
    entries: Vec<RawEntry>,
}

/// 与 `Msg` 前 10 个变体布局一致，用于绕过 `Msg::validate` 编码 tag 9。
/// 前 9 个占位变体只为让 `ManifestChunk` 落在 tag 9，故不构造。
#[derive(Debug, Serialize)]
#[allow(dead_code)]
enum RawMsg {
    Hello,
    HelloAck,
    Fault,
    Bye,
    MappingsGet,
    MappingsListing,
    ManifestOpen,
    ManifestNotModified,
    ManifestBegin,
    ManifestChunk(RawChunk),
}

fn raw_entry(path: RawPath, kind: EntryKind, size: u64, hash: Option<Digest>) -> RawEntry {
    RawEntry {
        path,
        kind,
        size,
        mtime_ns: 0,
        hash,
        file_id: None,
    }
}

fn raw_chunk_frame(seq: u32, entries: Vec<RawEntry>) -> Vec<u8> {
    let payload = bincode::serde::encode_to_vec(
        RawMsg::ManifestChunk(RawChunk { seq, entries }),
        bincode::config::standard(),
    )
    .expect("线缆语料编码");
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    frame
}

fn path_bytes(bytes: &[u8], encoding: PathEncoding) -> RawPath {
    RawPath {
        encoding,
        bytes: bytes.to_vec(),
    }
}

/// 结构非法、必须在解码阶段被拒绝的帧。
#[must_use]
pub fn wire_reject_cases() -> Vec<WireCase> {
    let digest = Some(Digest::from_bytes([9; 32]));
    let mut cases = Vec::new();

    for (name, bytes) in [
        ("path-traversal", b"../escape".as_slice()),
        ("path-absolute", b"/etc/passwd".as_slice()),
        ("path-empty-segment", b"a//b".as_slice()),
        ("path-dot-segment", b"a/./b".as_slice()),
        ("path-backslash", b"a\\b".as_slice()),
        ("path-trailing-slash", b"a/".as_slice()),
        ("path-control", b"a\x01b".as_slice()),
        ("path-nul", b"a\0b".as_slice()),
    ] {
        let entry = raw_entry(
            path_bytes(bytes, PathEncoding::Raw),
            EntryKind::File,
            1,
            digest,
        );
        cases.push(WireCase {
            name,
            frame: raw_chunk_frame(0, vec![entry]),
        });
    }

    cases.push(WireCase {
        name: "file-without-hash",
        frame: raw_chunk_frame(
            0,
            vec![raw_entry(
                path_bytes(b"no-hash", PathEncoding::Utf8),
                EntryKind::File,
                1,
                None,
            )],
        ),
    });
    cases.push(WireCase {
        name: "dir-with-size",
        frame: raw_chunk_frame(
            0,
            vec![raw_entry(
                path_bytes(b"dir", PathEncoding::Utf8),
                EntryKind::Dir,
                1,
                None,
            )],
        ),
    });
    cases.push(WireCase {
        name: "chunk-over-entry-limit",
        frame: raw_chunk_frame(
            0,
            (0..513)
                .map(|index| {
                    raw_entry(
                        path_bytes(format!("f{index}").as_bytes(), PathEncoding::Utf8),
                        EntryKind::File,
                        1,
                        digest,
                    )
                })
                .collect(),
        ),
    });

    let valid = encode_frame(&Msg::Bye(Bye {
        reason: ByeReason::SessionEnd,
    }))
    .expect("编码 Bye");
    let mut trailing = valid.clone();
    trailing.push(0);
    cases.push(WireCase {
        name: "trailing-bytes",
        frame: trailing,
    });
    let mut truncated = valid.clone();
    truncated.pop();
    cases.push(WireCase {
        name: "truncated-frame",
        frame: truncated,
    });
    let declared = 8 * 1024 * 1024_u32 + 1;
    let mut oversized = Vec::from(declared.to_be_bytes());
    oversized.push(0);
    cases.push(WireCase {
        name: "declared-length-over-limit",
        frame: oversized,
    });

    cases
}

/// 确定性变异：只翻转一个字节。返回 `None` 表示越界。
#[must_use]
pub fn flip_byte(bytes: &[u8], index: usize) -> Option<Vec<u8>> {
    let mut mutated = bytes.to_vec();
    let byte = mutated.get_mut(index)?;
    *byte ^= 0x5a;
    Some(mutated)
}
