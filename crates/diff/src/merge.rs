//! 把两侧条目合并成一份可执行计划：折叠碰撞、逐条判定、稳定排序。
//!
//! 规格：`doc/StateMachine.md` 第二、三节。
//!
//! 折叠碰撞的判定是**单点**的：同一归一化键下出现两条及以上**不可视为同一个文件**的条目
//! （不论来自本机还是源端）即整键标记 `PathCollision`，跳过本轮回合并上报 `Fault`，
//! 绝不按“先到先得”合并。
//!
//! 例外：同一键下**跨侧各只有一条**且判等时（`Hash` 口径：内容完全一致；`NameOnly` 口径：类型相同），
//! 它们只是同一个文件的路径写法变体（大小写、尾随点等），按 `Same` 处理，
//! 不产生冲突、不拉取、不覆盖。

use std::collections::{BTreeMap, BTreeSet};

use localsync_proto::{EntryKind, ManifestEntry, PathBytes, PathKey, PathStyle, SyncMode};

use crate::{
    Action, Baseline, CompareMode, ConflictChoice, DiffClass, IgnoreRules, IgnoreScope,
    classify_with, plan as decide, same_content,
};

/// 一处折叠碰撞：同一归一化键下的所有原始路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collision {
    /// 冲突的归一化键。
    pub key: PathKey,
    /// 落在同一键下的路径，按字节序去重后排列。
    pub paths: Vec<PathBytes>,
}

/// 计划中的一条。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedItem {
    /// 归一化键（排序与去重的唯一依据）。
    pub key: PathKey,
    /// 差异类。
    pub class: DiffClass,
    /// 要执行的动作。
    pub action: Action,
    /// 本机条目（碰撞时为 `None`，避免调用方按单条误判）。
    pub local: Option<ManifestEntry>,
    /// 源端条目（碰撞时为 `None`）。
    pub remote: Option<ManifestEntry>,
}

/// 计划统计。计数口径与 `sync_log` 的列对应。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanSummary {
    /// 全部条目数（含 `Skip` 与碰撞）。
    pub total: usize,
    /// 一致条目数。
    pub same: usize,
    /// 仅源端有的条目数。
    pub remote_only: usize,
    /// 仅本机有的条目数。
    pub local_only: usize,
    /// 双方均有但不同的条目数（含冲突）。
    pub different: usize,
    /// 折叠碰撞键数。
    pub collisions: usize,
    /// 需要拉取（含覆盖）的条目数。
    pub pulls: usize,
    /// 覆盖前需要入回收站的条目数。
    pub overwrites: usize,
    /// 严格模式下需要删除的本机条目数。
    pub trashes: usize,
    /// 宽松模式下保留的本机条目数。
    pub retains: usize,
    /// 未决策的冲突数。
    pub conflicts: usize,
    /// 待定条目数（未决策冲突 + `KeepLocal`）。
    pub pending: usize,
}

/// 一份映射的完整计划。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MappingPlan {
    /// 按"动作阶段 → 归一化键"排序的条目。
    pub items: Vec<PlannedItem>,
    /// 折叠碰撞，按归一化键排序。
    pub collisions: Vec<Collision>,
    /// 统计。
    pub summary: PlanSummary,
}

impl MappingPlan {
    /// 需要访问文件系统的条目，已按执行顺序排列。
    pub fn effects(&self) -> impl Iterator<Item = &PlannedItem> {
        self.items.iter().filter(|item| item.action.is_effect())
    }

    /// 是否存在需要用户决策的冲突。
    #[must_use]
    pub fn has_unresolved_conflicts(&self) -> bool {
        self.summary.conflicts > 0
    }
}

/// 合并、分类并生成计划（默认 [`CompareMode::Hash`] 口径）。
///
/// - `baseline` / `choices` 按归一化键查询，缺失即"无基线" / "未决策"；
/// - `style` 决定归一化键，调用方从 `platform::path_style()` 取得；
/// - 目录动作排在最前（创建目录 → 拉取 → 删除 → 清理），同阶段内按 `path_key` 升序。
pub fn plan_mapping(
    local: &[ManifestEntry],
    remote: &[ManifestEntry],
    baseline: impl Fn(&PathKey) -> Option<Baseline>,
    style: PathStyle,
    mode: SyncMode,
    choices: impl Fn(&PathKey) -> Option<ConflictChoice>,
) -> MappingPlan {
    plan_mapping_with(
        local,
        remote,
        baseline,
        style,
        mode,
        CompareMode::Hash,
        choices,
    )
}

/// 与 [`plan_mapping`] 相同，但由 `compare` 决定"双方都有"条目的判等口径。
///
/// `NameOnly` 下同键跨侧各一条且类型相同的条目按 `Same` 处理（不比较大小 / 哈希），
/// 同侧重复与其它键冲突仍按碰撞跳过。
pub fn plan_mapping_with(
    local: &[ManifestEntry],
    remote: &[ManifestEntry],
    baseline: impl Fn(&PathKey) -> Option<Baseline>,
    style: PathStyle,
    mode: SyncMode,
    compare: CompareMode,
    choices: impl Fn(&PathKey) -> Option<ConflictChoice>,
) -> MappingPlan {
    plan_mapping_with_ignores(
        local,
        remote,
        baseline,
        style,
        mode,
        compare,
        &IgnoreRules::default(),
        choices,
    )
}

/// 与 [`plan_mapping_with`] 相同，并先应用关系级忽略规则。
///
/// - 规则自身或子树内的键整条跳过：不拉取、不删除、不参与一致性校验；
/// - 仅作为规则**祖先**的目录键也跳过：否则严格模式移走父目录会连带删掉被忽略的
///   内容，而宽松模式留下的空目录又永远无法收敛；
/// - 规则不进入清单：被忽略的本机条目仍发布给对端，避免对端严格模式把"清单里没有"
///   误当成"源端不存在"而删除自己的副本。
#[allow(clippy::too_many_arguments)]
pub fn plan_mapping_with_ignores(
    local: &[ManifestEntry],
    remote: &[ManifestEntry],
    baseline: impl Fn(&PathKey) -> Option<Baseline>,
    style: PathStyle,
    mode: SyncMode,
    compare: CompareMode,
    ignores: &IgnoreRules,
    choices: impl Fn(&PathKey) -> Option<ConflictChoice>,
) -> MappingPlan {
    let local_index = group_by_key(local, style);
    let remote_index = group_by_key(remote, style);

    let mut keys = BTreeSet::new();
    keys.extend(local_index.keys().cloned());
    keys.extend(remote_index.keys().cloned());
    let scopes = ignores.scopes(keys.iter());

    let mut mapping_plan = MappingPlan::default();
    for key in keys {
        let locals = local_index.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let remotes = remote_index.get(&key).map(Vec::as_slice).unwrap_or(&[]);

        // 忽略规则先于碰撞与分类：被忽略的子树既不产生动作，也不产生冲突。
        // 祖先键只在它确实是目录时跳过——文件路径不可能包含被忽略的子项，
        // 若对端给出 "a" 为文件、规则为 "a/b"，仍应按正常类型冲突处理。
        let contains_dir = locals
            .iter()
            .chain(remotes.iter())
            .any(|entry| entry.kind == EntryKind::Dir);
        match scopes.get(&key).copied().unwrap_or(IgnoreScope::None) {
            IgnoreScope::Ignored => continue,
            IgnoreScope::AncestorOfIgnored if contains_dir => continue,
            IgnoreScope::AncestorOfIgnored | IgnoreScope::None => {}
        }

        let mut paths: BTreeMap<Vec<u8>, PathBytes> = BTreeMap::new();
        for entry in locals.iter().chain(remotes.iter()) {
            paths
                .entry(entry.path.as_bytes().to_vec())
                .or_insert_with(|| entry.path.clone());
        }
        // 碰撞条件：同一键下出现两条及以上条目。跨侧各一条且判等时（`Hash`：内容完全
        // 一致；`NameOnly`：类型相同），只是同一个文件的路径写法不同（大小写、尾随点等），
        // 按 Same 处理，不拉取、不覆盖、不显示冲突。其余情况（内容不同、同一侧重复出现）
        // 保持碰撞：宁可跳过，也不按“先到先得”合并。
        let cross_side_same = locals.len() == 1
            && remotes.len() == 1
            && match compare {
                CompareMode::Hash => same_content(locals[0], remotes[0]),
                CompareMode::NameOnly => locals[0].kind == remotes[0].kind,
            };
        if (paths.len() > 1 || locals.len() > 1 || remotes.len() > 1) && !cross_side_same {
            let collision = Collision {
                key: key.clone(),
                paths: paths.into_values().collect(),
            };
            mapping_plan.collisions.push(collision);
            mapping_plan.items.push(PlannedItem {
                key,
                class: DiffClass::PathCollision,
                action: Action::SkipCollision,
                local: None,
                remote: None,
            });
            mapping_plan.summary.total += 1;
            mapping_plan.summary.collisions += 1;
            continue;
        }

        let local_entry = locals.first().map(|entry| (*entry).clone());
        let remote_entry = remotes.first().map(|entry| (*entry).clone());
        let class = classify_with(
            local_entry.as_ref(),
            remote_entry.as_ref(),
            baseline(&key).as_ref(),
            compare,
        );
        let action = decide(class, mode, choices(&key));
        mapping_plan.summary.total += 1;
        match class {
            DiffClass::Same => mapping_plan.summary.same += 1,
            DiffClass::RemoteOnly => mapping_plan.summary.remote_only += 1,
            DiffClass::LocalOnly => mapping_plan.summary.local_only += 1,
            DiffClass::Different(_) => mapping_plan.summary.different += 1,
            DiffClass::PathCollision => mapping_plan.summary.collisions += 1,
        }
        match action {
            Action::Pull => mapping_plan.summary.pulls += 1,
            Action::PullOverwrite => {
                mapping_plan.summary.pulls += 1;
                mapping_plan.summary.overwrites += 1;
            }
            Action::PullAfterArchivingLocal => {
                mapping_plan.summary.pulls += 1;
                mapping_plan.summary.overwrites += 1;
            }
            Action::TrashLocal => mapping_plan.summary.trashes += 1,
            Action::KeepLocal => mapping_plan.summary.retains += 1,
            Action::Conflict => {
                mapping_plan.summary.conflicts += 1;
                mapping_plan.summary.pending += 1;
            }
            Action::MarkPending => mapping_plan.summary.pending += 1,
            Action::Skip | Action::SkipCollision => {}
        }

        mapping_plan.items.push(PlannedItem {
            key,
            class,
            action,
            local: local_entry,
            remote: remote_entry,
        });
    }

    mapping_plan.items.sort_by(|a, b| {
        phase(a)
            .cmp(&phase(b))
            // 删除目录必须从深到浅，否则先移走父目录会让子目录条目直接消失。
            .then_with(|| match phase(a) {
                PHASE_TRASH_DIR => depth(&b.key).cmp(&depth(&a.key)),
                _ => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.key.cmp(&b.key))
    });
    mapping_plan.collisions.sort_by(|a, b| a.key.cmp(&b.key));
    mapping_plan
}

/// 创建目录。
pub const PHASE_CREATE_DIR: u8 = 0;
/// 拉取文件。
pub const PHASE_PULL_FILE: u8 = 1;
/// 严格模式删除本机文件。
pub const PHASE_TRASH_FILE: u8 = 2;
/// 严格模式删除本机目录（按深度倒序）。
pub const PHASE_TRASH_DIR: u8 = 3;
/// 无副作用。
pub const PHASE_NONE: u8 = 4;

/// 执行阶段：创建目录 → 拉取文件 → 删除文件 → 清理目录 → 无副作用。
fn phase(item: &PlannedItem) -> u8 {
    let remote_is_dir = item.remote.as_ref().is_some_and(ManifestEntry::is_dir);
    match item.action {
        // 类型变化（本机文件 → 源端目录）必须在子项拉取前腾出位置。
        Action::Pull | Action::PullOverwrite | Action::PullAfterArchivingLocal if remote_is_dir => {
            PHASE_CREATE_DIR
        }
        Action::Pull | Action::PullOverwrite | Action::PullAfterArchivingLocal => PHASE_PULL_FILE,
        Action::TrashLocal => {
            if item.local.as_ref().is_some_and(ManifestEntry::is_dir) {
                PHASE_TRASH_DIR
            } else {
                PHASE_TRASH_FILE
            }
        }
        Action::Skip
        | Action::KeepLocal
        | Action::Conflict
        | Action::MarkPending
        | Action::SkipCollision => PHASE_NONE,
    }
}

fn depth(key: &PathKey) -> usize {
    key.as_bytes().iter().filter(|byte| **byte == b'/').count() + 1
}

fn group_by_key(
    entries: &[ManifestEntry],
    style: PathStyle,
) -> BTreeMap<PathKey, Vec<&ManifestEntry>> {
    let mut index: BTreeMap<PathKey, Vec<&ManifestEntry>> = BTreeMap::new();
    for entry in entries {
        index.entry(entry.path.key(style)).or_default().push(entry);
    }
    index
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use localsync_proto::Digest;

    fn file(name: &str, size: u64, seed: u8) -> ManifestEntry {
        ManifestEntry::file(
            PathBytes::from_utf8(name).unwrap(),
            size,
            0,
            Digest::from_bytes([seed; 32]),
        )
    }

    fn dir(name: &str) -> ManifestEntry {
        ManifestEntry::dir(PathBytes::from_utf8(name).unwrap(), 0)
    }

    fn plan_for(local: &[ManifestEntry], remote: &[ManifestEntry]) -> MappingPlan {
        plan_mapping(
            local,
            remote,
            |_| None,
            PathStyle::Sensitive,
            SyncMode::Loose,
            |_| None,
        )
    }

    #[test]
    fn same_key_with_identical_content_is_same_not_a_collision() {
        // 大小写不同但内容一致（同一文件在大小写不敏感平台上的两种写法）：
        // 不应显示冲突，也不应触发覆盖。
        let plan = plan_mapping(
            &[file("A.txt", 1, 1)],
            &[file("a.txt", 1, 1)],
            |_| None,
            PathStyle::Insensitive,
            SyncMode::Strict,
            |_| None,
        );
        assert!(plan.collisions.is_empty());
        assert_eq!(plan.summary.same, 1);
        assert_eq!(plan.summary.different, 0);
        assert_eq!(plan.summary.pulls, 0);
        let item = &plan.items[0];
        assert_eq!(item.class, DiffClass::Same);
        assert_eq!(item.action, Action::Skip);
        assert_eq!(
            item.local.as_ref().map(|entry| entry.path.display_lossy()),
            Some("A.txt".to_owned())
        );
    }

    #[test]
    fn same_key_with_different_content_stays_a_collision() {
        let plan = plan_mapping(
            &[file("A.txt", 1, 1)],
            &[file("a.txt", 2, 2)],
            |_| None,
            PathStyle::Insensitive,
            SyncMode::Loose,
            |_| None,
        );
        assert_eq!(plan.collisions.len(), 1);
        assert_eq!(plan.summary.collisions, 1);
        assert_eq!(plan.summary.same, 0);
        let item = plan
            .items
            .iter()
            .find(|item| item.class == DiffClass::PathCollision)
            .unwrap();
        assert_eq!(item.action, Action::SkipCollision);
        assert!(item.local.is_none());
        assert!(item.remote.is_none());
    }

    #[test]
    fn collision_is_detected_and_never_merged() {
        let plan = plan_mapping(
            &[file("A.txt", 1, 1), file("a.txt", 2, 2)],
            &[file("other", 3, 3)],
            |_| None,
            PathStyle::Insensitive,
            SyncMode::Loose,
            |_| None,
        );
        assert_eq!(plan.collisions.len(), 1);
        assert_eq!(plan.collisions[0].paths.len(), 2);
        let item = plan
            .items
            .iter()
            .find(|item| item.class == DiffClass::PathCollision)
            .unwrap();
        assert_eq!(item.action, Action::SkipCollision);
        assert!(item.local.is_none());
    }

    #[test]
    fn same_key_with_kind_change_stays_a_collision() {
        let plan = plan_mapping(
            &[file("A.txt", 1, 1)],
            &[dir("a.txt")],
            |_| None,
            PathStyle::Insensitive,
            SyncMode::Loose,
            |_| None,
        );
        assert_eq!(plan.collisions.len(), 1);
    }

    #[test]
    fn collision_does_not_happen_when_case_sensitive() {
        let plan = plan_for(&[file("A.txt", 1, 1), file("a.txt", 2, 2)], &[]);
        assert!(plan.collisions.is_empty());
        assert_eq!(plan.summary.local_only, 2);
    }

    #[test]
    fn collision_happens_when_insensitive() {
        let plan = plan_mapping(
            &[file("A.txt", 1, 1), file("a.txt", 2, 2)],
            &[],
            |_| None,
            PathStyle::Insensitive,
            SyncMode::Loose,
            |_| None,
        );
        assert_eq!(plan.collisions.len(), 1);
    }

    #[test]
    fn directory_pulls_come_before_file_pulls() {
        let plan = plan_for(&[], &[file("a/b.txt", 1, 1), dir("a"), file("z.txt", 2, 2)]);
        let order: Vec<_> = plan
            .effects()
            .map(|item| item.remote.as_ref().unwrap().path.display_lossy())
            .collect();
        assert_eq!(order, ["a", "a/b.txt", "z.txt"]);
    }

    #[test]
    fn strict_delete_order_comes_after_pulls() {
        let plan = plan_mapping(
            &[file("old.txt", 1, 1)],
            &[file("new.txt", 2, 2)],
            |_| None,
            PathStyle::Sensitive,
            SyncMode::Strict,
            |_| None,
        );
        let actions: Vec<_> = plan.effects().map(|item| item.action).collect();
        assert_eq!(actions, [Action::Pull, Action::TrashLocal]);
    }

    #[test]
    fn type_change_to_directory_is_created_before_child_pulls() {
        let plan = plan_mapping(
            &[file("node", 8, 1)],
            &[dir("node"), file("node/child.txt", 5, 2)],
            |_| None,
            PathStyle::Sensitive,
            SyncMode::Strict,
            |_| Some(ConflictChoice::KeepRemote),
        );
        let order: Vec<String> = plan
            .effects()
            .map(|item| {
                item.remote
                    .as_ref()
                    .map(|entry| entry.path.display_lossy())
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(order, ["node", "node/child.txt"]);
    }

    #[test]
    fn duplicate_identical_path_is_a_collision() {
        // 同一侧重复出现属于损坏输入：不按先到先得合并。
        let plan = plan_for(&[file("a", 1, 1), file("a", 1, 1)], &[]);
        assert_eq!(plan.collisions.len(), 1);
        assert_eq!(plan.collisions[0].paths.len(), 1);
    }

    #[test]
    fn duplicate_path_with_different_content_is_a_collision() {
        let plan = plan_for(&[file("a", 1, 1), file("a", 2, 2)], &[]);
        assert_eq!(plan.collisions.len(), 1);
        assert_eq!(plan.collisions[0].paths.len(), 1);
    }

    #[test]
    fn name_only_treats_path_variants_as_the_same_file() {
        // 大小写不同、内容也不同：哈希口径是碰撞，按名称口径是一致（不拉取、不覆盖）。
        let plan = plan_mapping_with(
            &[file("A.txt", 1, 1)],
            &[file("a.txt", 2, 2)],
            |_| None,
            PathStyle::Insensitive,
            SyncMode::Strict,
            CompareMode::NameOnly,
            |_| None,
        );
        assert!(plan.collisions.is_empty());
        assert_eq!(plan.summary.same, 1);
        assert_eq!(plan.summary.different, 0);
        assert_eq!(plan.summary.pulls, 0);
        assert_eq!(plan.summary.trashes, 0);
        assert_eq!(plan.items[0].class, DiffClass::Same);
        assert_eq!(plan.items[0].action, Action::Skip);
        assert_eq!(
            plan.items[0]
                .local
                .as_ref()
                .map(|entry| entry.path.display_lossy()),
            Some("A.txt".to_owned()),
            "本机路径写法保持不变"
        );
    }

    #[test]
    fn name_only_keeps_type_change_and_one_side_rules() {
        // 类型变化仍是冲突，不会被按名称视为一致。
        let plan = plan_mapping_with(
            &[file("node", 1, 1)],
            &[dir("node")],
            |_| None,
            PathStyle::Sensitive,
            SyncMode::Loose,
            CompareMode::NameOnly,
            |_| None,
        );
        assert_eq!(plan.summary.conflicts, 1);
        assert_eq!(plan.summary.same, 0);

        // 只有一侧存在：严格模式仍删除，按名称比较不保护“仅本机存在”的文件。
        let plan = plan_mapping_with(
            &[file("local.txt", 1, 1)],
            &[],
            |_| None,
            PathStyle::Sensitive,
            SyncMode::Strict,
            CompareMode::NameOnly,
            |_| None,
        );
        assert_eq!(plan.summary.local_only, 1);
        assert_eq!(plan.summary.trashes, 1);
    }

    #[test]
    fn ignored_subtree_is_excluded_from_both_sides() {
        let local = [
            dir("cache"),
            file("cache/a.bin", 2, 1),
            file("keep.txt", 1, 2),
        ];
        let remote = [
            dir("cache"),
            file("cache/b.bin", 3, 3),
            file("keep.txt", 1, 2),
        ];
        let ignores = IgnoreRules::new([PathBytes::from_utf8("cache")
            .unwrap()
            .key(PathStyle::Sensitive)]);
        let plan = plan_mapping_with_ignores(
            &local,
            &remote,
            |_| None,
            PathStyle::Sensitive,
            SyncMode::Strict,
            CompareMode::Hash,
            &ignores,
            |_| None,
        );
        assert!(
            plan.items
                .iter()
                .all(|item| !item.key.as_bytes().starts_with(b"cache")),
            "忽略目录及其子项都不应进入计划"
        );
        assert_eq!(plan.summary.total, 1, "只保留同级未忽略条目");
        assert_eq!(plan.summary.same, 1);
    }

    #[test]
    fn ancestor_of_an_ignored_path_is_not_deleted() {
        // 严格模式 + 本机独有目录：规则在子路径上时不能把父目录整棵移入回收站，
        // 否则会连带删掉被忽略的内容。父目录跳过，未忽略的兄弟文件照常删除。
        let local = [
            dir("build"),
            file("build/keep.txt", 1, 1),
            file("build/tmp/scratch.bin", 2, 2),
        ];
        let ignores = IgnoreRules::new([PathBytes::from_utf8("build/tmp")
            .unwrap()
            .key(PathStyle::Sensitive)]);
        let plan = plan_mapping_with_ignores(
            &local,
            &[],
            |_| None,
            PathStyle::Sensitive,
            SyncMode::Strict,
            CompareMode::Hash,
            &ignores,
            |_| None,
        );
        let trashed: Vec<String> = plan
            .effects()
            .map(|item| item.local.as_ref().unwrap().path.display_lossy())
            .collect();
        assert_eq!(trashed, ["build/keep.txt"], "只删未忽略的兄弟文件");
        assert!(
            plan.items
                .iter()
                .all(|item| !item.key.as_bytes().starts_with(b"build/tmp")),
            "被忽略的子树不进入计划"
        );
        assert!(
            plan.items
                .iter()
                .all(|item| item.key.as_bytes() != b"build"),
            "包含被忽略内容的父目录不得整体删除"
        );
    }

    #[test]
    fn ignored_folder_does_not_match_a_sibling_with_the_same_prefix() {
        let ignores = IgnoreRules::new([PathBytes::from_utf8("cache")
            .unwrap()
            .key(PathStyle::Sensitive)]);
        let plan = plan_mapping_with_ignores(
            &[],
            &[file("cache2.bin", 1, 1)],
            |_| None,
            PathStyle::Sensitive,
            SyncMode::Loose,
            CompareMode::Hash,
            &ignores,
            |_| None,
        );
        assert_eq!(plan.summary.pulls, 1);
        assert_eq!(
            plan.items[0].remote.as_ref().unwrap().path.display_lossy(),
            "cache2.bin"
        );
    }

    #[test]
    fn global_name_filter_skips_matching_entries_and_keeps_parent_dirs() {
        let local = [
            dir("docs"),
            file("docs/Thumbs.db", 1, 1),
            file("docs/keep.txt", 2, 2),
            file("local-only/Thumbs.db", 3, 3),
        ];
        let remote = [
            dir("docs"),
            file("docs/Thumbs.db", 9, 9),
            file("docs/keep.txt", 2, 2),
            file("other/Thumbs.db", 8, 8),
            file("keep.txt", 4, 4),
        ];
        let ignores = IgnoreRules::with_names(
            [],
            [PathBytes::from_utf8("Thumbs.db")
                .unwrap()
                .key(PathStyle::Insensitive)],
        );
        let plan = plan_mapping_with_ignores(
            &local,
            &remote,
            |_| None,
            PathStyle::Insensitive,
            SyncMode::Strict,
            CompareMode::Hash,
            &ignores,
            |_| None,
        );
        let keys: Vec<String> = plan
            .items
            .iter()
            .map(|item| String::from_utf8_lossy(item.key.as_bytes()).into_owned())
            .collect();
        assert!(
            keys.iter().all(|key| !key.ends_with("thumbs.db")),
            "同名文件不得进入计划：{keys:?}"
        );
        assert!(
            keys.iter()
                .all(|key| key != "docs" && key != "local-only" && key != "other"),
            "包含忽略内容的目录不得整体进入计划：{keys:?}"
        );
        assert!(keys.contains(&"docs/keep.txt".to_owned()));
        assert!(keys.contains(&"keep.txt".to_owned()));

        let effects: Vec<String> = plan
            .effects()
            .map(|item| {
                let entry = item.local.as_ref().or(item.remote.as_ref()).unwrap();
                entry.path.display_lossy()
            })
            .collect();
        assert_eq!(effects, ["keep.txt"], "只拉取未过滤的源端文件");
    }

    #[test]
    fn name_only_keeps_duplicates_on_one_side_as_collisions() {
        // 同一侧出现两条同键路径（损坏输入 / 无法确定舍取）仍按碰撞跳过。
        let plan = plan_mapping_with(
            &[file("A.txt", 1, 1), file("a.txt", 2, 2)],
            &[file("A.txt", 3, 3)],
            |_| None,
            PathStyle::Insensitive,
            SyncMode::Loose,
            CompareMode::NameOnly,
            |_| None,
        );
        assert_eq!(plan.collisions.len(), 1);
        assert_eq!(plan.summary.conflicts, 0);
    }
}
