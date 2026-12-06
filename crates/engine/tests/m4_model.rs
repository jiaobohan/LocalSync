//! M4 模型对照与幂等 / 收敛测试。
//!
//! 参考模型是**独立的最小实现**（AGENTS.md 第 5 节允许测试里的参考实现）：
//! 用内存里的路径 → 内容映射回答"这条路径应该被判成什么"，再与 `diff` 的输出
//! 逐项比对。测试里的"执行器"用 `std::fs` 直接拷贝 / 删除，只用于证明计划可收敛，
//! 不是生产传输路径（M5/M6 才有真正的原子写、回收站与校验）。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::PathBuf,
};

use localsync_diff::{Action, Baseline, ConflictChoice, DiffClass, MappingPlan, plan_mapping};
use localsync_platform as platform;
use localsync_proto::{Digest, ManifestEntry, PathKey, PathStyle, SyncMode};
use localsync_testkit::{
    TempDir,
    model::{Model, ModelEntry, random_bytes, read_tree, reference_class},
};

struct Harness {
    // 持有临时目录，`Drop` 时清理。
    _local_temp: TempDir,
    _remote_temp: TempDir,
    local_root: PathBuf,
    remote_root: PathBuf,
    local: Model,
    remote: Model,
    baselines: BTreeMap<String, ModelEntry>,
    style: PathStyle,
}

impl Harness {
    fn new(label: &str) -> Self {
        let local_temp = TempDir::new(&format!("{label}-local"));
        let remote_temp = TempDir::new(&format!("{label}-remote"));
        Self {
            local_root: local_temp.path().to_path_buf(),
            remote_root: remote_temp.path().to_path_buf(),
            _local_temp: local_temp,
            _remote_temp: remote_temp,
            local: Model::default(),
            remote: Model::default(),
            baselines: BTreeMap::new(),
            style: platform::path_style(),
        }
    }

    fn write_local(&mut self, path: &str, contents: Vec<u8>) {
        let root = self.local_root.clone();
        self.local.write(path, contents, &root);
    }

    fn write_remote(&mut self, path: &str, contents: Vec<u8>) {
        let root = self.remote_root.clone();
        self.remote.write(path, contents, &root);
    }

    fn scan(&self) -> (Vec<ManifestEntry>, Vec<ManifestEntry>) {
        let options = localsync_fs::ScanOptions::new(self.style);
        let local = localsync_fs::scan(&self.local_root, &options, None).unwrap();
        let remote = localsync_fs::scan(&self.remote_root, &options, None).unwrap();
        assert!(local.complete && remote.complete);
        (local.entries, remote.entries)
    }

    fn plan(
        &self,
        local: &[ManifestEntry],
        remote: &[ManifestEntry],
        mode: SyncMode,
        choices: &HashMap<PathKey, ConflictChoice>,
    ) -> MappingPlan {
        let baselines: HashMap<PathKey, Baseline> = self
            .baselines
            .iter()
            .filter_map(|(path, entry)| {
                let ModelEntry::File(bytes) = entry else {
                    return None;
                };
                let key = localsync_proto::PathBytes::from_utf8(path)
                    .ok()?
                    .key(self.style);
                Some((
                    key,
                    Baseline {
                        size: bytes.len() as u64,
                        mtime_ns: 0,
                        hash: Digest::from_bytes(*blake3::hash(bytes).as_bytes()),
                        pending: false,
                    },
                ))
            })
            .collect();
        plan_mapping(
            local,
            remote,
            |key| baselines.get(key).copied(),
            self.style,
            mode,
            |key| choices.get(key).copied(),
        )
    }

    /// 逐条核对分类与参考模型一致。
    fn assert_matches_reference(&self, plan: &MappingPlan) {
        let mut paths: BTreeSet<&str> = BTreeSet::new();
        paths.extend(self.local.entries.keys().map(String::as_str));
        paths.extend(self.remote.entries.keys().map(String::as_str));

        let by_key: HashMap<PathKey, DiffClass> = plan
            .items
            .iter()
            .map(|item| (item.key.clone(), item.class))
            .collect();

        for path in paths {
            let key = localsync_proto::PathBytes::from_utf8(path)
                .unwrap()
                .key(self.style);
            let actual = by_key.get(&key).copied().unwrap_or(DiffClass::Same);
            let expected = reference_class(
                self.local.entries.get(path),
                self.remote.entries.get(path),
                self.baselines.get(path),
            );
            assert_eq!(actual, expected, "路径 {path} 的分类与参考模型不一致");
        }
    }

    /// 测试执行器：把计划作用到本机目录与模型（生产执行器在 M5/M6）。
    fn apply(&mut self, plan: &MappingPlan) {
        let local_root = self.local_root.clone();
        for item in plan.effects() {
            match item.action {
                Action::Pull | Action::PullOverwrite | Action::PullAfterArchivingLocal => {
                    let remote = item.remote.clone().expect("拉取条目必须有源端条目");
                    let path = remote.path.display_lossy();
                    // 类型变化（文件 ↔ 目录）在冲突里选"保留对方"时，执行器必须先移除
                    // 本机旧类型；生产路径由 M6 的回收站执行器负责，这里用测试执行器模拟。
                    let type_changes = self
                        .local
                        .entries
                        .get(&path)
                        .is_some_and(|existing| existing.is_dir() != remote.is_dir());
                    if type_changes {
                        self.remove_local(&path);
                    }
                    if remote.is_dir() {
                        self.local.entries.entry(path).or_insert(ModelEntry::Dir);
                        let relative = platform::decode_relative_path(&remote.path).unwrap();
                        fs::create_dir_all(local_root.join(relative)).unwrap();
                    } else {
                        let contents = self.remote.contents(&path).cloned().unwrap_or_default();
                        self.local.write(&path, contents, &local_root);
                    }
                }
                Action::TrashLocal => {
                    let local = item.local.clone().expect("删除条目必须有本机条目");
                    self.remove_local(&local.path.display_lossy());
                }
                Action::Skip
                | Action::KeepLocal
                | Action::Conflict
                | Action::MarkPending
                | Action::SkipCollision => {}
            }
        }
    }

    /// 测试执行器：无条件移除本机条目（文件或整个目录树）。
    fn remove_local(&mut self, path: &str) {
        let Some(entry) = self.local.entries.remove(path) else {
            return;
        };
        let target = self.local_root.join(path);
        match entry {
            ModelEntry::Dir => {
                let _ = fs::remove_dir_all(&target);
            }
            ModelEntry::File(_) => {
                let _ = fs::remove_file(&target);
            }
        }
    }

    /// 同步一次：扫描 → 计划 → 核对参考模型 → 执行 → 更新基线。
    fn sync(&mut self, mode: SyncMode) -> MappingPlan {
        let (local, remote) = self.scan();
        let choices: HashMap<PathKey, ConflictChoice> = local
            .iter()
            .map(|entry| (entry.path.key(self.style), ConflictChoice::KeepRemote))
            .collect();
        let plan = self.plan(&local, &remote, mode, &choices);
        self.assert_matches_reference(&plan);
        self.apply(&plan);
        self.update_baselines();
        self.assert_fs_matches_model();
        plan
    }

    /// 基线：两侧内容一致的路径写入当前快照；本机已删除的路径丢弃。
    fn update_baselines(&mut self) {
        let mut next = BTreeMap::new();
        for (path, entry) in &self.local.entries {
            if self.local.entries.get(path) == self.remote.entries.get(path) {
                next.insert(path.clone(), entry.clone());
            } else if self.baselines.contains_key(path) {
                next.insert(path.clone(), self.baselines[path].clone());
            }
        }
        self.baselines = next;
    }

    fn assert_fs_matches_model(&self) {
        assert_eq!(read_tree(&self.local_root), self.local.entries);
        assert_eq!(read_tree(&self.remote_root), self.remote.entries);
    }

    fn assert_strict_consistent(&self) {
        for path in self.local.entries.keys().chain(self.remote.entries.keys()) {
            assert_eq!(
                self.local.entries.get(path),
                self.remote.entries.get(path),
                "严格同步后 {path} 必须两侧一致"
            );
        }
    }

    fn assert_loose_covered(&self) {
        for (path, entry) in &self.remote.entries {
            assert_eq!(
                self.local.entries.get(path),
                Some(entry),
                "宽松同步后源端条目 {path} 必须在本机一致存在"
            );
        }
    }
}

const PATHS: [&str; 6] = [
    "a.txt", "b.txt", "c.txt", "d1/x.txt", "d1/y.txt", "d2/z.txt",
];

#[test]
fn random_operations_match_reference_model_and_converge() {
    for seed in 1..=8_u64 {
        let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut harness = Harness::new(&format!("model-{seed}"));

        for step in 0..24 {
            let path = PATHS[(rng as usize) % PATHS.len()];
            let local_side = rng & 1 == 0;
            let action = (rng >> 8) % 4;
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);

            match action {
                0 => {
                    let length = (rng as usize) % 16;
                    let contents = random_bytes(&mut rng, length);
                    if local_side {
                        harness.write_local(path, contents);
                    } else {
                        harness.write_remote(path, contents);
                    }
                }
                1 => {
                    if local_side {
                        let root = harness.local_root.clone();
                        harness.local.delete_file(path, &root);
                    } else {
                        let root = harness.remote_root.clone();
                        harness.remote.delete_file(path, &root);
                    }
                }
                2 => {
                    let dir = path.split('/').next().unwrap();
                    if local_side {
                        let root = harness.local_root.clone();
                        harness.local.delete_dir(dir, &root);
                    } else {
                        let root = harness.remote_root.clone();
                        harness.remote.delete_dir(dir, &root);
                    }
                }
                _ => {
                    // 制造"双方都改"的场景：同一路径两侧写不同内容。
                    let contents = random_bytes(&mut rng, (step % 8) + 1);
                    harness.write_local(path, contents.clone());
                    harness.write_remote(path, contents);
                }
            }

            if step % 6 == 5 {
                let plan = harness.sync(SyncMode::Strict);
                assert!(plan.summary.collisions == 0);
            }
        }

        harness.sync(SyncMode::Strict);
        harness.assert_strict_consistent();

        // 幂等：再同步一次不得有任何副作用，且不应再有冲突。
        let (local, remote) = harness.scan();
        let idle = harness.plan(&local, &remote, SyncMode::Strict, &HashMap::new());
        assert_eq!(
            idle.effects().count(),
            0,
            "seed {seed}：第二轮同步必须零动作"
        );
        assert_eq!(idle.summary.conflicts, 0);
        harness.assert_matches_reference(&idle);
    }
}

#[test]
fn loose_sync_does_not_delete_and_converges_to_union() {
    let mut harness = Harness::new("loose");
    harness.write_remote("shared.txt", b"remote".to_vec());
    harness.write_remote("only-remote.txt", b"remote-only".to_vec());
    harness.write_local("only-local.txt", b"local-only".to_vec());

    let plan = harness.sync(SyncMode::Loose);
    assert_eq!(plan.summary.trashes, 0, "宽松模式绝不删除");
    assert!(harness.local.entries.contains_key("only-local.txt"));
    harness.assert_loose_covered();

    let (local, remote) = harness.scan();
    let idle = harness.plan(&local, &remote, SyncMode::Loose, &HashMap::new());
    assert_eq!(idle.effects().count(), 0);
    assert_eq!(idle.summary.local_only, 1);
    assert_eq!(idle.summary.retains, 1);
}

#[test]
fn type_change_is_a_conflict_and_resolves_with_keep_remote() {
    let mut harness = Harness::new("type-change");
    harness.write_local("node", b"i am a file".to_vec());
    harness.write_remote("node/x.txt", b"child".to_vec());

    let (local, remote) = harness.scan();
    let unresolved = harness.plan(&local, &remote, SyncMode::Strict, &HashMap::new());
    assert_eq!(unresolved.summary.conflicts, 1, "文件 ↔ 目录不可静默替换");
    let node = unresolved
        .items
        .iter()
        .find(|item| {
            item.remote
                .as_ref()
                .or(item.local.as_ref())
                .is_some_and(|entry| entry.path.display_lossy() == "node")
        })
        .expect("node 条目必须出现在计划里");
    assert_eq!(node.action, Action::Conflict);
    assert!(!node.action.is_effect(), "类型冲突不得直接覆盖");

    harness.sync(SyncMode::Strict);
    harness.assert_strict_consistent();
    assert!(
        harness
            .local
            .entries
            .get("node")
            .is_some_and(ModelEntry::is_dir)
    );
}

#[test]
fn strict_sync_reports_and_respects_conflicts() {
    let mut harness = Harness::new("conflict");
    harness.write_local("both.txt", b"local".to_vec());
    harness.write_remote("both.txt", b"remote".to_vec());

    let (local, remote) = harness.scan();
    let unresolved = harness.plan(&local, &remote, SyncMode::Strict, &HashMap::new());
    assert_eq!(unresolved.summary.conflicts, 1);
    assert_eq!(unresolved.effects().count(), 0, "未决策冲突不得覆盖");
    assert_eq!(
        harness.local.contents("both.txt").map(Vec::as_slice),
        Some(&b"local"[..])
    );

    let plan = harness.sync(SyncMode::Strict);
    assert_eq!(plan.summary.conflicts, 0);
    harness.assert_strict_consistent();
}
