//! 四类差异判定与变更归属。
//!
//! 规格：`doc/StateMachine.md` 第二节。比较纪律：
//!
//! - **默认口径下内容是否相同只由 `hash` 裁决**，`size` 参与分类但不参与"内容相同"的最终裁决
//!   （`size` 不同必然 `hash` 不同，所以先比 `size` 只是等价的快速路径）；
//! - `mtime_ns` **不参与** 分类，也不参与本地缓存命中（`fs` 要求 size + mtime 完全一致）；
//! - 目录没有 `hash`：目录之间只要 `kind` / `size` 相同即视为一致，内容差异由子项驱动；
//! - [`CompareMode::NameOnly`] 是界面上"按名称判断变化"的低成本口径：同路径且同类型即一致，
//!   不比较大小 / 哈希；它不写基线，也不用于同步后内容级校验。

use localsync_proto::{Digest, ManifestEntry};

/// 基线快照：上一次两侧一致时的本机条目。
///
/// 来源是 `sync_state`（`doc/Database.md` 第 5 表）。基线是"单方修改 / 双方修改"的
/// 唯一依据，缺失即无基线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Baseline {
    /// 一致时的大小。
    pub size: u64,
    /// 一致时的修改时间（纳秒），只用于展示，不参与判定。
    pub mtime_ns: i64,
    /// 一致时的内容哈希。
    pub hash: Digest,
    /// 是否为 `KeepLocal` 留下的待定基线。
    ///
    /// 待定条目在用户重新选择前一律按 `Different(Both)` 处理，避免把
    /// "保留本地"误判成单方修改而在下一轮静默覆盖。
    pub pending: bool,
}

/// 差异归属：双方均有且不同时，是谁改的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeSide {
    /// 只有源端改过。
    RemoteChanged,
    /// 只有本机改过。
    LocalChanged,
    /// 双方都改过，或无法判定（无基线、类型不同、基线自相矛盾）。
    Both,
}

/// 四类差异。`PathCollision` 不是内容差异，而是扫描结果的键冲突，
/// 单独占一类以保证"绝不静默覆盖"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffClass {
    /// 一致。
    Same,
    /// 仅源端有。
    RemoteOnly,
    /// 仅本机有。
    LocalOnly,
    /// 双方均有但不同，携带归属。
    Different(ChangeSide),
    /// 同一归一化键下有多条不同路径。
    PathCollision,
}

/// 判等口径。
///
/// `Hash` 是默认口径，也是唯一允许写基线的口径：[`DiffClass::Same`] 意味着内容已核对。
/// `NameOnly` 是界面上「按名称判断变化」的按次开关：同路径且同类型即视为一致，
/// 不比较大小与哈希；它不产生基线，因此不会把未经核对的内容当成下一轮的"一致版本"。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CompareMode {
    /// 类型、大小、哈希都要相同（默认）。
    #[default]
    Hash,
    /// 同路径且同类型即相同，不校验内容。
    NameOnly,
}

/// 判定一条路径的差异类（默认 [`CompareMode::Hash`] 口径）。
///
/// `(None, None)` 按规格返回 [`DiffClass::Same`]：两侧都没有条目，不参与动作。
#[must_use]
pub fn classify(
    local: Option<&ManifestEntry>,
    remote: Option<&ManifestEntry>,
    baseline: Option<&Baseline>,
) -> DiffClass {
    classify_with(local, remote, baseline, CompareMode::Hash)
}

/// 按指定口径判定差异类。
///
/// `NameOnly` 只把"两侧都存在且类型相同"归为 [`DiffClass::Same`]；只有一侧存在与类型变化
/// 仍走原规则（新增 / 删除 / 类型冲突），基线也只在需要归属时读取。
#[must_use]
pub fn classify_with(
    local: Option<&ManifestEntry>,
    remote: Option<&ManifestEntry>,
    baseline: Option<&Baseline>,
    compare: CompareMode,
) -> DiffClass {
    let (local, remote) = match (local, remote) {
        (None, None) => return DiffClass::Same,
        (None, Some(_)) => return DiffClass::RemoteOnly,
        (Some(_), None) => return DiffClass::LocalOnly,
        (Some(local), Some(remote)) => (local, remote),
    };

    let same = match compare {
        CompareMode::Hash => same_content(local, remote),
        // 类型不同（文件 ↔ 目录）不静默视为一致，交给 `attribute` 落冲突。
        CompareMode::NameOnly => local.kind == remote.kind,
    };
    if same {
        return DiffClass::Same;
    }

    DiffClass::Different(attribute(local, remote, baseline))
}

/// 两条条目的内容是否相同。
///
/// 逐字对应 `doc/StateMachine.md` 的判定式：类型、大小、哈希都要相同。
/// `hash.is_some() == hash.is_some()` 在 `Option` 相等时恒真，保留是为了与规格
/// 一一对照（文件缺哈希属于损坏输入，不能因为比较式被简化而放过）。
///
/// 折叠键下的路径变体（`A.txt` / `a.txt`）也要用同一判定：内容相同的条目
/// 是同一个文件，不得因为原始路径写法不同被判成碰撞或触发覆盖。
#[must_use]
pub fn same_content(left: &ManifestEntry, right: &ManifestEntry) -> bool {
    left.kind == right.kind
        && left.size == right.size
        && left.hash == right.hash
        && left.hash.is_some() == right.hash.is_some()
}

/// 差异归属。只在 [`DiffClass::Different`] 时使用。
///
/// 判定顺序与规格一致：无基线 → 类型不同 → 单方修改 → 其余按双方修改。
#[must_use]
pub fn attribute(
    local: &ManifestEntry,
    remote: &ManifestEntry,
    baseline: Option<&Baseline>,
) -> ChangeSide {
    let Some(baseline) = baseline else {
        return ChangeSide::Both;
    };
    if baseline.pending || local.kind != remote.kind {
        return ChangeSide::Both;
    }

    let local_same = local.hash == Some(baseline.hash);
    let remote_same = remote.hash == Some(baseline.hash);
    match (local_same, remote_same) {
        (true, false) => ChangeSide::RemoteChanged,
        (false, true) => ChangeSide::LocalChanged,
        // 双方都改过，或"双方都和基线相同却仍被判为不同"（基线自相矛盾，
        // 例如大小 / 类型变了但哈希没变）：按更保守的一侧处理。
        _ => ChangeSide::Both,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::{EntryKind, PathBytes};

    fn file(name: &str, size: u64, seed: u8) -> ManifestEntry {
        ManifestEntry::file(
            PathBytes::from_utf8(name).unwrap(),
            size,
            0,
            Digest::from_bytes([seed; 32]),
        )
    }

    fn baseline(seed: u8, size: u64) -> Baseline {
        Baseline {
            size,
            mtime_ns: 0,
            hash: Digest::from_bytes([seed; 32]),
            pending: false,
        }
    }

    #[test]
    fn missing_on_both_sides_is_same() {
        assert_eq!(classify(None, None, None), DiffClass::Same);
    }

    #[test]
    fn one_side_only() {
        let entry = file("a", 1, 1);
        assert_eq!(classify(None, Some(&entry), None), DiffClass::RemoteOnly);
        assert_eq!(classify(Some(&entry), None, None), DiffClass::LocalOnly);
    }

    #[test]
    fn equal_content_is_same_even_without_baseline() {
        let local = file("a", 3, 7);
        let remote = file("a", 3, 7);
        assert_eq!(classify(Some(&local), Some(&remote), None), DiffClass::Same);
    }

    #[test]
    fn equal_content_wins_over_mtime() {
        let local = file("a", 3, 7);
        let mut remote = file("a", 3, 7);
        remote.mtime_ns = 123_456_789;
        assert_eq!(classify(Some(&local), Some(&remote), None), DiffClass::Same);
    }

    #[test]
    fn without_baseline_different_content_is_both() {
        let local = file("a", 3, 1);
        let remote = file("a", 3, 2);
        assert_eq!(
            classify(Some(&local), Some(&remote), None),
            DiffClass::Different(ChangeSide::Both)
        );
    }

    #[test]
    fn baseline_attributes_single_side_changes() {
        let local = file("a", 3, 1);
        let remote = file("a", 3, 2);
        let base = Baseline {
            size: 3,
            mtime_ns: 0,
            hash: Digest::from_bytes([1; 32]),
            pending: false,
        };
        assert_eq!(
            classify(Some(&local), Some(&remote), Some(&base)),
            DiffClass::Different(ChangeSide::RemoteChanged)
        );

        let base = Baseline {
            size: 3,
            mtime_ns: 0,
            hash: Digest::from_bytes([2; 32]),
            pending: false,
        };
        assert_eq!(
            classify(Some(&local), Some(&remote), Some(&base)),
            DiffClass::Different(ChangeSide::LocalChanged)
        );

        let base = baseline(9, 3);
        assert_eq!(
            classify(Some(&local), Some(&remote), Some(&base)),
            DiffClass::Different(ChangeSide::Both)
        );
    }

    #[test]
    fn kind_change_is_always_both() {
        let local = file("a", 0, 1);
        let remote = ManifestEntry::dir(PathBytes::from_utf8("a").unwrap(), 0);
        let base = baseline(1, 0);
        assert_eq!(
            classify(Some(&local), Some(&remote), Some(&base)),
            DiffClass::Different(ChangeSide::Both)
        );
        assert_eq!(local.kind, EntryKind::File);
    }

    #[test]
    fn contradictory_baseline_is_both() {
        // 大小变了但两端哈希都等于基线：基线不可能同时匹配两侧，按保守处理。
        let local = file("a", 5, 1);
        let remote = file("a", 6, 1);
        let base = baseline(1, 5);
        assert_eq!(
            classify(Some(&local), Some(&remote), Some(&base)),
            DiffClass::Different(ChangeSide::Both)
        );
    }

    #[test]
    fn directories_compare_without_hash() {
        let local = ManifestEntry::dir(PathBytes::from_utf8("d").unwrap(), 0);
        let mut remote = ManifestEntry::dir(PathBytes::from_utf8("d").unwrap(), 0);
        assert_eq!(classify(Some(&local), Some(&remote), None), DiffClass::Same);
        remote.mtime_ns = 42;
        assert_eq!(classify(Some(&local), Some(&remote), None), DiffClass::Same);
    }

    #[test]
    fn name_only_treats_same_path_and_kind_as_same() {
        // 同大小不同内容、无基线：默认口径是冲突，按名称口径是一致。
        let local = file("a", 3, 1);
        let remote = file("a", 3, 2);
        assert_eq!(
            classify(Some(&local), Some(&remote), None),
            DiffClass::Different(ChangeSide::Both)
        );
        assert_eq!(
            classify_with(Some(&local), Some(&remote), None, CompareMode::NameOnly),
            DiffClass::Same
        );
    }

    #[test]
    fn name_only_ignores_size_and_pending_baseline() {
        let local = file("a", 3, 1);
        let remote = file("a", 99, 2);
        let mut base = baseline(1, 3);
        base.pending = true;
        assert_eq!(
            classify_with(
                Some(&local),
                Some(&remote),
                Some(&base),
                CompareMode::NameOnly
            ),
            DiffClass::Same
        );
    }

    #[test]
    fn name_only_keeps_one_side_and_kind_change_rules() {
        let local = file("a", 3, 1);
        let remote = file("a", 3, 2);
        assert_eq!(
            classify_with(None, Some(&remote), None, CompareMode::NameOnly),
            DiffClass::RemoteOnly
        );
        assert_eq!(
            classify_with(Some(&local), None, None, CompareMode::NameOnly),
            DiffClass::LocalOnly
        );
        let dir = ManifestEntry::dir(PathBytes::from_utf8("a").unwrap(), 0);
        assert_eq!(
            classify_with(Some(&local), Some(&dir), None, CompareMode::NameOnly),
            DiffClass::Different(ChangeSide::Both),
            "文件 ↔ 目录不可按名称视为一致"
        );
    }
}
