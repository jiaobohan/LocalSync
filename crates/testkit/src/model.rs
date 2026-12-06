//! 模型对照器：测试用的独立最小参考实现。
//!
//! 生产判定只有一份（`localsync_diff::classify` / `plan_mapping`）。这里的实现
//! **只用于测试**，刻意不复用生产代码：用内存中的路径 → 内容映射回答"这条路径
//! 应该被判成什么"，再与生产输出逐项比对。按 `AGENTS.md` 第 5 节，测试参考实现
//! 必须保持最小并注明用途。

use std::{collections::BTreeMap, fs, path::Path};

use localsync_diff::{ChangeSide, DiffClass};

/// 参考模型的一个条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelEntry {
    /// 目录。
    Dir,
    /// 文件内容。
    File(Vec<u8>),
}

impl ModelEntry {
    /// 是否目录。
    #[must_use]
    pub fn is_dir(&self) -> bool {
        matches!(self, Self::Dir)
    }

    /// 文件内容；目录返回 `None`。
    #[must_use]
    pub fn content(&self) -> Option<&Vec<u8>> {
        match self {
            Self::File(bytes) => Some(bytes),
            Self::Dir => None,
        }
    }
}

/// 内存模型：相对路径（`/` 分隔）→ 条目。
#[derive(Debug, Default, Clone)]
pub struct Model {
    /// 条目表。
    pub entries: BTreeMap<String, ModelEntry>,
}

impl Model {
    /// 写文件：补齐祖先目录，并同步写入 `root`。
    pub fn write(&mut self, path: &str, contents: Vec<u8>, root: &Path) {
        for ancestor in ancestors(path) {
            if !self.entries.contains_key(&ancestor) {
                self.entries.insert(ancestor.clone(), ModelEntry::Dir);
                fs::create_dir_all(root.join(&ancestor)).expect("创建模型目录");
            }
        }
        self.entries
            .insert(path.to_owned(), ModelEntry::File(contents.clone()));
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("创建模型父目录");
        }
        fs::write(target, contents).expect("写模型文件");
    }

    /// 删除文件。
    pub fn delete_file(&mut self, path: &str, root: &Path) {
        if self.entries.remove(path).is_some() {
            let _ = fs::remove_file(root.join(path));
        }
    }

    /// 删除空目录；非空目录不删（与文件系统行为一致）。
    pub fn delete_dir(&mut self, path: &str, root: &Path) {
        if !matches!(self.entries.get(path), Some(ModelEntry::Dir)) {
            return;
        }
        let empty = !self
            .entries
            .keys()
            .any(|key| key != path && key.starts_with(&format!("{path}/")));
        if empty {
            self.entries.remove(path);
            let _ = fs::remove_dir(root.join(path));
        }
    }

    /// 文件内容。
    #[must_use]
    pub fn contents(&self, path: &str) -> Option<&Vec<u8>> {
        self.entries.get(path).and_then(ModelEntry::content)
    }
}

/// 参考实现：只回答"这条路径应属于哪一类"。
#[must_use]
pub fn reference_class(
    local: Option<&ModelEntry>,
    remote: Option<&ModelEntry>,
    baseline: Option<&ModelEntry>,
) -> DiffClass {
    match (local, remote) {
        (None, None) => DiffClass::Same,
        (None, Some(_)) => DiffClass::RemoteOnly,
        (Some(_), None) => DiffClass::LocalOnly,
        (Some(l), Some(r)) if l == r => DiffClass::Same,
        (Some(l), Some(r)) => {
            let Some(baseline) = baseline else {
                return DiffClass::Different(ChangeSide::Both);
            };
            match (l == baseline, r == baseline) {
                (true, false) => DiffClass::Different(ChangeSide::RemoteChanged),
                (false, true) => DiffClass::Different(ChangeSide::LocalChanged),
                _ => DiffClass::Different(ChangeSide::Both),
            }
        }
    }
}

/// 把真实目录读成模型（只用于断言测试执行器的结果）。
#[must_use]
pub fn read_tree(root: &Path) -> BTreeMap<String, ModelEntry> {
    let mut entries = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("读模型目录") {
            let entry = entry.expect("读目录项");
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .expect("相对根")
                .to_string_lossy()
                .replace('\\', "/");
            let metadata = entry.metadata().expect("读元数据");
            if metadata.is_dir() {
                entries.insert(relative, ModelEntry::Dir);
                stack.push(path);
            } else {
                entries.insert(
                    relative,
                    ModelEntry::File(fs::read(&path).expect("读模型文件")),
                );
            }
        }
    }
    entries
}

fn ancestors(path: &str) -> Vec<String> {
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    let mut result = Vec::new();
    let mut current = String::new();
    for part in parts {
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(part);
        result.push(current.clone());
    }
    result
}

/// 测试用确定性伪随机字节（xorshift）。
pub fn random_bytes(rng: &mut u64, len: usize) -> Vec<u8> {
    (0..len)
        .map(|_| {
            *rng ^= *rng << 13;
            *rng ^= *rng >> 7;
            *rng ^= *rng << 17;
            (*rng & 0xff) as u8
        })
        .collect()
}
