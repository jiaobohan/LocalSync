//! T2 恶意清单线缆语料：解码层必须在进入引擎前拒绝结构非法输入。
//!
//! 语料由 `localsync_testkit::corpus` 生成；变异 fuzz 是确定性的单字节翻转，
//! 不依赖 libfuzzer，随常规测试门禁运行。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use localsync_proto::{MappingId, decode_frame};
use localsync_testkit::corpus;

#[test]
fn structure_invalid_frames_are_rejected_by_decoder() {
    let cases = corpus::wire_reject_cases();
    assert!(cases.len() >= 10, "语料数量不应缩水");
    for case in cases {
        assert!(
            decode_frame(&case.frame).is_err(),
            "解码层必须拒绝语料 `{}`",
            case.name
        );
    }
}

#[test]
fn deterministic_mutation_never_panics() {
    let mapping = MappingId::from_bytes([3; 16]);
    let seeds = corpus::valid_seed_frames(mapping);
    assert!(!seeds.is_empty());

    let mut decoded = 0_u64;
    for seed in &seeds {
        for index in 0..seed.len() {
            let Some(mutated) = corpus::flip_byte(seed, index) else {
                continue;
            };
            if decode_frame(&mutated).is_ok() {
                decoded += 1;
            }
            // 截断也是常见的恶意输入。
            let cut = &mutated[..index];
            let _ = decode_frame(cut);
        }
    }
    // 帧头被破坏时几乎全部失败；至少允许极少数变异仍是合法消息。
    assert!(
        decoded < seeds.iter().map(Vec::len).sum::<usize>() as u64,
        "变异语料不应全部被接受"
    );
}
