//! `doc/StateMachine.md` 第八节的判定用例矩阵（14 行）。
//!
//! 这里逐行断言"分类 + 动作"，严格 / 宽松两列都覆盖；冲突行同时断言
//! 三个选项的终局。任何一行改动都意味着规格变化，必须先改文档。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use localsync_diff::{Action, Baseline, ChangeSide, ConflictChoice, DiffClass, plan, plan_mapping};
use localsync_proto::{Digest, ManifestEntry, PathBytes, PathStyle, SyncMode};

fn file(name: &str, size: u64, seed: u8) -> ManifestEntry {
    ManifestEntry::file(
        PathBytes::from_utf8(name).unwrap(),
        size,
        1_700_000_000_000_000_000,
        Digest::from_bytes([seed; 32]),
    )
}

fn dir(name: &str) -> ManifestEntry {
    ManifestEntry::dir(PathBytes::from_utf8(name).unwrap(), 0)
}

fn baseline(seed: u8, size: u64) -> Baseline {
    Baseline {
        size,
        mtime_ns: 0,
        hash: Digest::from_bytes([seed; 32]),
        pending: false,
    }
}

fn actions(class: DiffClass) -> (Action, Action) {
    (
        plan(class, SyncMode::Strict, None),
        plan(class, SyncMode::Loose, None),
    )
}

#[test]
fn row_1_neither_side() {
    let class = localsync_diff::classify(None, None, None);
    assert_eq!(class, DiffClass::Same);
    assert_eq!(actions(class), (Action::Skip, Action::Skip));
}

#[test]
fn row_2_remote_only() {
    let remote = file("a", 10, 1);
    let class = localsync_diff::classify(None, Some(&remote), None);
    assert_eq!(class, DiffClass::RemoteOnly);
    assert_eq!(actions(class), (Action::Pull, Action::Pull));
}

#[test]
fn row_3_local_only_without_baseline() {
    let local = file("a", 10, 1);
    let class = localsync_diff::classify(Some(&local), None, None);
    assert_eq!(class, DiffClass::LocalOnly);
    assert_eq!(actions(class), (Action::TrashLocal, Action::KeepLocal));
}

#[test]
fn row_4_local_only_with_baseline() {
    let local = file("a", 10, 1);
    let base = baseline(1, 10);
    let class = localsync_diff::classify(Some(&local), None, Some(&base));
    assert_eq!(class, DiffClass::LocalOnly);
    assert_eq!(actions(class), (Action::TrashLocal, Action::KeepLocal));
}

#[test]
fn row_5_equal_content_without_baseline() {
    let local = file("a", 10, 1);
    let remote = file("a", 10, 1);
    let class = localsync_diff::classify(Some(&local), Some(&remote), None);
    assert_eq!(class, DiffClass::Same);
    assert_eq!(actions(class), (Action::Skip, Action::Skip));
}

#[test]
fn row_6_different_without_baseline_is_conflict() {
    let local = file("a", 10, 1);
    let remote = file("a", 10, 2);
    let class = localsync_diff::classify(Some(&local), Some(&remote), None);
    assert_eq!(class, DiffClass::Different(ChangeSide::Both));
    assert_eq!(actions(class), (Action::Conflict, Action::Conflict));
}

#[test]
fn row_7_remote_changed() {
    let local = file("a", 10, 1);
    let remote = file("a", 10, 2);
    let base = baseline(1, 10);
    let class = localsync_diff::classify(Some(&local), Some(&remote), Some(&base));
    assert_eq!(class, DiffClass::Different(ChangeSide::RemoteChanged));
    assert_eq!(
        actions(class),
        (Action::PullOverwrite, Action::PullOverwrite)
    );
}

#[test]
fn row_8_local_changed() {
    let local = file("a", 10, 1);
    let remote = file("a", 10, 2);
    let base = baseline(2, 10);
    let class = localsync_diff::classify(Some(&local), Some(&remote), Some(&base));
    assert_eq!(class, DiffClass::Different(ChangeSide::LocalChanged));
    assert_eq!(
        actions(class),
        (Action::PullOverwrite, Action::PullOverwrite)
    );
}

#[test]
fn row_9_both_changed() {
    let local = file("a", 10, 1);
    let remote = file("a", 10, 2);
    let base = baseline(3, 10);
    let class = localsync_diff::classify(Some(&local), Some(&remote), Some(&base));
    assert_eq!(class, DiffClass::Different(ChangeSide::Both));
    assert_eq!(actions(class), (Action::Conflict, Action::Conflict));
}

#[test]
fn row_10_equal_to_baseline() {
    let local = file("a", 10, 1);
    let remote = file("a", 10, 1);
    let base = baseline(1, 10);
    let class = localsync_diff::classify(Some(&local), Some(&remote), Some(&base));
    assert_eq!(class, DiffClass::Same);
    assert_eq!(actions(class), (Action::Skip, Action::Skip));
}

#[test]
fn row_11_equal_content_without_baseline_row() {
    let local = file("a", 10, 5);
    let remote = file("a", 10, 5);
    assert_eq!(
        localsync_diff::classify(Some(&local), Some(&remote), None),
        DiffClass::Same
    );
}

#[test]
fn row_12_kind_mismatch_is_conflict() {
    let local = file("a", 0, 1);
    let remote = dir("a");
    let base = baseline(1, 0);
    let class = localsync_diff::classify(Some(&local), Some(&remote), Some(&base));
    assert_eq!(class, DiffClass::Different(ChangeSide::Both));
    assert_eq!(actions(class), (Action::Conflict, Action::Conflict));
}

#[test]
fn row_13_contradictory_baseline_is_conflict() {
    // 两端哈希都等于基线，但大小不同：基线自相矛盾（现实中不可能同时成立）。
    let local = file("a", 10, 1);
    let remote = file("a", 11, 1);
    let base = baseline(1, 10);
    let class = localsync_diff::classify(Some(&local), Some(&remote), Some(&base));
    assert_eq!(class, DiffClass::Different(ChangeSide::Both));
}

#[test]
fn row_14_collision_skips_and_is_reported() {
    let plan = plan_mapping(
        &[file("A.txt", 1, 1), file("a.txt", 2, 2)],
        &[file("b.txt", 3, 3)],
        |_| None,
        PathStyle::Insensitive,
        SyncMode::Strict,
        |_| None,
    );
    assert_eq!(plan.collisions.len(), 1);
    assert_eq!(plan.summary.collisions, 1);
    let item = plan
        .items
        .iter()
        .find(|item| item.class == DiffClass::PathCollision)
        .unwrap();
    assert_eq!(item.action, Action::SkipCollision);
    // 同一轮里其他条目照常判定。
    assert_eq!(plan.summary.remote_only, 1);
}

#[test]
fn conflict_choices_produce_their_final_actions() {
    let class = DiffClass::Different(ChangeSide::Both);
    assert_eq!(
        plan(class, SyncMode::Strict, Some(ConflictChoice::KeepRemote)),
        Action::PullOverwrite
    );
    assert_eq!(
        plan(class, SyncMode::Loose, Some(ConflictChoice::KeepBoth)),
        Action::PullAfterArchivingLocal
    );
    assert_eq!(
        plan(class, SyncMode::Loose, Some(ConflictChoice::KeepLocal)),
        Action::MarkPending
    );
    // 未决策不得产生覆盖动作。
    assert!(!plan(class, SyncMode::Strict, None).is_effect());
}

#[test]
fn only_keep_local_leaves_the_session_inconsistent() {
    let class = DiffClass::Different(ChangeSide::Both);
    assert!(plan(class, SyncMode::Loose, Some(ConflictChoice::KeepLocal)).is_pending());
    assert!(!plan(class, SyncMode::Loose, Some(ConflictChoice::KeepRemote)).is_pending());
    assert!(!plan(class, SyncMode::Loose, Some(ConflictChoice::KeepBoth)).is_pending());
}
