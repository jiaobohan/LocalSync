//! 关系级忽略规则：把指定文件 / 目录及其子树排除在计划之外。
//!
//! 规则只在本机生效，不进入清单、不跨设备同步（协议无变化）。匹配按平台归一化键
//! （[`PathKey`]）做**分段前缀**判断：忽略 `cache` 只命中 `cache` / `cache/a.bin`，
//! 不会命中同级的 `cache2`。
//!
//! 两种命中必须区分：
//!
//! - [`IgnoreScope::Ignored`]：键本身或位于规则子树内，整条条目不参与计划；
//! - [`IgnoreScope::AncestorOfIgnored`]：键是某条规则的祖先（例如规则是 `build/tmp`，
//!   键是 `build`）。目录本身仍可能包含未忽略的兄弟项，因此**不能**把这类目录移入
//!   回收站；计划跳过该键，由子项各自决定动作。
//!
//! 两个计划用例共用这一份实现（预演与执行都经 `engine` 重新加载规则）；UI 只负责
//! 展示规则，不自行判定哪些条目会被跳过。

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
}

impl IgnoreRules {
    /// 从规则键构造。空键（非法路径）直接忽略。
    #[must_use]
    pub fn new(rules: impl IntoIterator<Item = PathKey>) -> Self {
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
        Self { rules: normalized }
    }

    /// 规则条数（已去掉被祖先覆盖的冗余项）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// 是否没有规则。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 键与规则集的关系。
    #[must_use]
    pub fn scope(&self, key: &PathKey) -> IgnoreScope {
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
    fn empty_rules_match_nothing() {
        let rules = IgnoreRules::default();
        assert!(rules.is_empty());
        assert_eq!(rules.scope(&key("a")), IgnoreScope::None);
    }
}
