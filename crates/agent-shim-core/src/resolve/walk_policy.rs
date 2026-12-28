//! Which directories of `~/.claude` the walk that builds the entry facts must enter: only those some rule can decide a path inside differently from the directory itself.

use serde_json::Value;

use super::flatten::CompiledRule;

/// The walk policy for a set of rules.
pub struct DescendPolicy {
    /// True when some rule reads the subtree aggregates of what it matches, which only a complete walk below that entry can supply.
    everything: bool,
    rules: Vec<CompiledRule>,
    target: Option<String>,
}

/// Whether `rule` reads the subtree aggregates (`latestMtimeMs`, `totalSizeBytes`) of the entry it matches.
///
/// The object form names its fields, so the three aggregate readers are exactly the three checks; a predicate tree can reference the aggregates anywhere, so it is assumed to read them, which costs a complete walk and never a wrong answer.
fn reads_subtree_aggregates(rule: &CompiledRule) -> bool {
    let Some(when) = rule.when.as_ref().and_then(Value::as_object) else {
        return rule.when.is_some();
    };
    ["kind", "newerThan", "olderThan", "maxSizeBytes"]
        .iter()
        .any(|field| when.contains_key(*field))
}

/// Pattern syntax whose match depth is not the number of its `/`-separated segments: `**` spans segments, and a brace or extglob group may contain a `/`.
fn has_unbounded_depth(pattern: &str) -> bool {
    pattern.contains("**") || pattern.contains(['{', '('])
}

/// Whether the walk must record what is inside `dir_rel` for `rule`: it could match a path strictly inside that it does not already cover by matching `dir_rel` itself, or it is a conditional rule on `dir_rel`, whose decision the farm must keep live for every entry beneath.
fn could_match_beneath(rule: &CompiledRule, dir_rel: &str) -> bool {
    if rule.matcher.is_match(dir_rel) {
        return rule.when.is_some();
    }
    if rule.is_exact {
        return rule
            .canonical_pattern
            .strip_prefix(dir_rel)
            .is_some_and(|rest| rest.starts_with('/'));
    }
    let depth = dir_rel.split('/').count();
    if !has_unbounded_depth(&rule.canonical_pattern) && rule.segment_count <= depth {
        return false;
    }
    let prefix = rule.literal_prefix.as_str();
    prefix.is_empty()
        || prefix
            .strip_prefix(dir_rel)
            .is_some_and(|rest| rest.starts_with('/'))
        || dir_rel.starts_with(prefix)
}

/// The walk policy for the rules of a flattened cascade. A directory is entered only when some rule can decide a path inside it differently from the directory itself, so a configuration with no rule below a directory never makes the walk read it. A rule that reads subtree aggregates makes the walk enter everything.
///
/// This is safe because a rule matching a directory also matches everything beneath it, and the category toggles decide by top-level entry, so a subtree no rule reaches is decided as its top-level entry is.
pub fn descend_policy(rules: Vec<CompiledRule>) -> DescendPolicy {
    DescendPolicy {
        everything: rules.iter().any(reads_subtree_aggregates),
        rules,
        target: None,
    }
}

impl DescendPolicy {
    /// Widens this policy to also enter `target` and every ancestor directory on the way to it
    /// (mirrors `src/resolve/walkPolicy.ts::enterRulesAnd` for `agent-shim configure <path>`).
    #[must_use]
    pub fn with_target(mut self, target: Option<&str>) -> Self {
        self.target = target.filter(|s| !s.is_empty()).map(str::to_owned);
        self
    }

    /// Whether the walk must enter the directory at `dir_rel`, relative to `~/.claude`.
    pub fn enters(&self, dir_rel: &str) -> bool {
        if let Some(target) = self.target.as_deref()
            && (dir_rel == target
                || target
                    .strip_prefix(dir_rel)
                    .is_some_and(|rest| rest.starts_with('/')))
        {
            return true;
        }
        self.everything
            || self
                .rules
                .iter()
                .any(|rule| could_match_beneath(rule, dir_rel))
    }
}
