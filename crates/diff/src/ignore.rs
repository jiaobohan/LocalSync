//! 忽略规则：关系级路径规则与全局名称过滤，把指定文件 / 目录及其子树排除在计划之外。
//!
//! 规则只在本机生效，不进入清单、不跨设备同步（协议无变化）。路径规则按平台归一化键
//! （[`PathKey`]）做**分段前缀**判断：忽略 `cache` 只命中 `cache` / `cache/a.bin`，
//! 不会命中同级的 `cache2`。名称过滤按**任一名称段**匹配：过滤 `thumbs.db` 命中任意
//! 层级的同名文件或目录，目录命中时连带其子树。
//!
//! 两种命中必须区分：
//!
//! - [`IgnoreScope::Ignored`]：键本身或位于规则子树内，整条条目不参与计划；
//! - [`IgnoreScope::AncestorOfIgnored`]：键是某条规则的祖先（例如规则是 `build/tmp`，
//!   键是 `build`；或 `build/a.tmp` 命中名称过滤而 `build` 本身未命中）。目录本身
//!   仍可能包含未忽略的兄弟项，因此**不能**把这类目录移入回收站；计划跳过该键，
//!   由子项各自决定动作。
//!
//! [`IgnoreRules::scopes`] 是同时考虑条目集合与名称祖先的唯一实现。两个计划用例共用
//! 这一份实现（预演与执行都经 `engine` 重新加载规则）；UI 只负责展示规则，不自行
//! 判定哪些条目会被跳过。

use std::collections::BTreeMap;

use localsync_proto::PathKey;

/// 一个键与忽略规则的关系。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreScope {
    /// 不在任何规则内，也不包含被忽略的子路径。
    None,
    /// 键等于规则或位于规则子树内：整条条目不参与计划。
    Ignored,
    /// 键是某条规则的严格祖先，且键下还有被忽略的内容。
    AncestorOfIgnored,
}

impl IgnoreScope {
    /// 是否命中规则（自身 / 子树 / 包含被忽略内容）。
    #[must_use]
    pub const fn matches(self) -> bool {
        !matches!(self, Self::None)
    }

    /// 是否整条跳过（规则自身或规则子树内的条目）。
    #[must_use]
    pub const fn skips_entry(self) -> bool {
        matches!(self, Self::Ignored)
    }
}

/// 一份映射的忽略规则集。
///
/// 构造时排序、去重并去掉被祖先规则覆盖的冗余规则：规则 `a` 已经覆盖 `a/b`，
/// 两者同时存在只会让匹配多做一次无意义比较。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgnoreRules {
    rules: Vec<PathKey>,
    /// 单段名称键（已按平台风格归一化、排序去重）。
    names: Vec<PathKey>,
}

impl IgnoreRules {
    /// 从路径规则键构造。空键（非法路径）直接忽略。
    #[must_use]
    pub fn new(rules: impl IntoIterator<Item = PathKey>) -> Self {
        Self::with_names(rules, std::iter::empty())
    }

    /// 从路径规则与全局名称过滤键构造。
    ///
    /// 名称键是单段文件名按平台风格归一化后的键；空键与重复键直接忽略。
    #[must_use]
    pub fn with_names(
        rules: impl IntoIterator<Item = PathKey>,
        names: impl IntoIterator<Item = PathKey>,
    ) -> Self {
        let mut keys: Vec<PathKey> = rules.into_iter().filter(|key| !key.is_empty()).collect();
        keys.sort();
        keys.dedup();
        let mut normalized: Vec<PathKey> = Vec::with_capacity(keys.len());
        for key in keys {
            if normalized
                .iter()
                .any(|kept| is_under(key.as_bytes(), kept.as_bytes()))
            {
                continue;
            }
            normalized.push(key);
        }
        let mut name_keys: Vec<PathKey> = names.into_iter().filter(|key| !key.is_empty()).collect();
        name_keys.sort();
        name_keys.dedup();
        Self {
            rules: normalized,
            names: name_keys,
        }
    }

    /// 规则条数（路径规则已去掉被祖先覆盖的冗余项；名称过滤按名称键计数）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len() + self.names.len()
    }

    /// 是否没有规则。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.names.is_empty()
    }

    /// 是否有全局名称过滤。
    #[must_use]
    pub fn has_name_rules(&self) -> bool {
        !self.names.is_empty()
    }

    /// 键的任一段是否命中名称过滤；目录命中时其后代也随之命中。
    #[must_use]
    pub fn name_matches(&self, key: &PathKey) -> bool {
        if self.names.is_empty() {
            return false;
        }
        key.as_bytes().split(|byte| *byte == b'/').any(|segment| {
            self.names
                .binary_search_by(|name| name.as_bytes().cmp(segment))
                .is_ok()
        })
    }

    /// 键与规则集的关系（不检查名称规则对后代目录的祖先影响；需要条目集合时用
    /// [`Self::scopes`]）。
    #[must_use]
    pub fn scope(&self, key: &PathKey) -> IgnoreScope {
        if self.name_matches(key) {
            return IgnoreScope::Ignored;
        }
        let bytes = key.as_bytes();
        let mut scope = IgnoreScope::None;
        for rule in &self.rules {
            let rule = rule.as_bytes();
            if is_under(bytes, rule) {
                return IgnoreScope::Ignored;
            }
            if is_under(rule, bytes) {
                // 继续找：后面可能还有一条更靠近的规则直接覆盖 key。
                scope = IgnoreScope::AncestorOfIgnored;
            }
        }
        scope
    }

    /// 一次判定条目集合中每个键的忽略范围。
    ///
    /// 除路径规则与名称本身命中外，还把“包含名称过滤后代的祖先目录”标为
    /// [`IgnoreScope::AncestorOfIgnored`]，避免严格模式移走父目录时连带删掉被
    /// 过滤内容。调用方对目录类型的 `AncestorOfIgnored` 跳过条目即可。
    #[must_use]
    pub fn scopes<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a PathKey>,
    ) -> BTreeMap<PathKey, IgnoreScope> {
        let mut scopes = BTreeMap::new();
        for key in keys {
            scopes.insert(key.clone(), self.scope(key));
        }
        if self.names.is_empty() {
            return scopes;
        }
        let matched: Vec<PathKey> = scopes
            .iter()
            .filter(|(key, _)| self.name_matches(key))
            .map(|(key, _)| key.clone())
            .collect();
        for key in matched {
            let mut bytes = key.as_bytes();
            while let Some(index) = bytes.iter().rposition(|byte| *byte == b'/') {
                bytes = &bytes[..index];
                let ancestor = PathKey::from_bytes(bytes.to_vec());
                if let Some(scope) = scopes.get_mut(&ancestor)
                    && *scope == IgnoreScope::None
                {
                    *scope = IgnoreScope::AncestorOfIgnored;
                }
            }
        }
        scopes
    }

    /// 便利判定：条目是否会被整条跳过。
    #[must_use]
    pub fn is_ignored(&self, key: &PathKey) -> bool {
        self.scope(key).skips_entry()
    }

    /// 是否有严格的祖先规则覆盖该键。
    ///
    /// 用于界面：父子规则同时存在时，子规则行不应显示“取消”（取消后仍被父规则覆盖）。
    #[must_use]
    pub fn has_covering_ancestor(&self, key: &PathKey) -> bool {
        self.rules.iter().any(|rule| {
            rule.as_bytes() != key.as_bytes() && is_under(key.as_bytes(), rule.as_bytes())
        })
    }
}

/// `key` 是否等于 `rule`，或位于 `rule` 的下一级。
fn is_under(key: &[u8], rule: &[u8]) -> bool {
    if rule.is_empty() {
        return false;
    }
    if key == rule {
        return true;
    }
    key.len() > rule.len() && key.starts_with(rule) && key.get(rule.len()) == Some(&b'/')
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn key(path: &str) -> PathKey {
        PathKey::from_bytes(path.as_bytes().to_vec())
    }

    #[test]
    fn folder_rule_matches_only_its_subtree() {
        let rules = IgnoreRules::new([key("cache")]);
        assert_eq!(rules.scope(&key("cache")), IgnoreScope::Ignored);
        assert_eq!(rules.scope(&key("cache/a.bin")), IgnoreScope::Ignored);
        assert_eq!(rules.scope(&key("cache2")), IgnoreScope::None);
        assert_eq!(rules.scope(&key("cache/a/b")), IgnoreScope::Ignored);
    }

    #[test]
    fn ancestor_is_told_apart_from_ignored_content() {
        let rules = IgnoreRules::new([key("build/tmp")]);
        assert_eq!(rules.scope(&key("build")), IgnoreScope::AncestorOfIgnored);
        assert_eq!(rules.scope(&key("build/tmp/x")), IgnoreScope::Ignored);
        assert_eq!(rules.scope(&key("build/out")), IgnoreScope::None);
        assert_eq!(rules.scope(&key("build2")), IgnoreScope::None);
    }

    #[test]
    fn nested_rules_collapse_to_the_ancestor() {
        let rules = IgnoreRules::new([key("a/b"), key("a"), key("a/b")]);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules.scope(&key("a/anything")), IgnoreScope::Ignored);
    }

    #[test]
    fn nested_rules_collapse_even_with_a_sibling_between_them() {
        // 排序会把 `a-b` 排在 `a/b` 前面；判断祖先不能只看“上一条保留的规则”。
        let rules = IgnoreRules::new([key("a"), key("a-b"), key("a/b")]);
        assert_eq!(rules.len(), 2);
        assert!(rules.is_ignored(&key("a/b")));
    }

    #[test]
    fn covering_ancestor_is_reported_for_nested_keys() {
        let rules = IgnoreRules::new([key("a"), key("a/b")]);
        assert!(!rules.has_covering_ancestor(&key("a")));
        assert!(rules.has_covering_ancestor(&key("a/b")));
    }

    #[test]
    fn name_filter_matches_same_basename_at_any_depth() {
        let rules = IgnoreRules::with_names([], [key("thumbs.db"), key("cache")]);
        assert!(rules.is_ignored(&key("thumbs.db")));
        assert!(rules.is_ignored(&key("nested/thumbs.db")));
        assert!(
            rules.is_ignored(&key("a/cache/b.bin")),
            "同名目录命中整棵子树"
        );
        assert!(!rules.is_ignored(&key("thumbs.db2")));
        assert!(!rules.is_ignored(&key("cache2/a.bin")));

        let scopes = rules.scopes([&key("nested"), &key("nested/thumbs.db"), &key("keep.txt")]);
        assert_eq!(scopes[&key("nested")], IgnoreScope::AncestorOfIgnored);
        assert_eq!(scopes[&key("nested/thumbs.db")], IgnoreScope::Ignored);
        assert_eq!(scopes[&key("keep.txt")], IgnoreScope::None);
    }

    #[test]
    fn empty_rules_match_nothing() {
        let rules = IgnoreRules::default();
        assert!(rules.is_empty());
        assert_eq!(rules.scope(&key("a")), IgnoreScope::None);
    }
}
