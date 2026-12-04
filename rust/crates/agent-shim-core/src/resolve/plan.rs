//! Planning the farm: which entries of `~/.claude` the identity's directory links, which it builds from its parts, and which it leaves out.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::decide::{Decision, EntryFacts};
use super::flatten::Flattened;
use super::matching::pattern_could_reach_under;
use crate::path_join::join_path;

/// Why a directory is built from its parts and not linked as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterialiseReason {
    /// Entries beneath it are decided differently.
    SplitDecision,
    /// A conditional rule could reach beneath it.
    ConditionalRule,
}

impl MaterialiseReason {
    fn name(self) -> &'static str {
        match self {
            Self::SplitDecision => "split-decision",
            Self::ConditionalRule => "conditional-rule",
        }
    }
}

/// What the farm does with one entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FarmPlanEntry {
    Link {
        rel: String,
        target: String,
    },
    Materialise {
        rel: String,
        reason: MaterialiseReason,
    },
    Omit {
        rel: String,
    },
}

impl FarmPlanEntry {
    pub fn rel(&self) -> &str {
        match self {
            Self::Link { rel, .. } | Self::Materialise { rel, .. } | Self::Omit { rel } => rel,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Link { .. } => "link",
            Self::Materialise { .. } => "materialise",
            Self::Omit { .. } => "omit",
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Link { rel, target } => json!({ "kind": "link", "rel": rel, "target": target }),
            Self::Materialise { rel, reason } => {
                json!({ "kind": "materialise", "rel": rel, "reason": reason.name() })
            }
            Self::Omit { rel } => json!({ "kind": "omit", "rel": rel }),
        }
    }
}

/// The farm: every entry's plan, the directories built from parts, the links and the shared entries that are links to nowhere.
pub struct FarmPlan {
    pub entries: Vec<FarmPlanEntry>,
    pub materialised: Vec<String>,
    pub links: Vec<(String, String)>,
    pub dangling: Vec<String>,
}

impl FarmPlan {
    pub fn to_json(&self) -> Value {
        json!({
            "entries": self.entries.iter().map(FarmPlanEntry::to_json).collect::<Vec<_>>(),
            "materialised": self.materialised,
            "links": self.links.iter().map(|(rel, target)| json!({ "rel": rel, "target": target })).collect::<Vec<_>>(),
            "dangling": self.dangling,
        })
    }
}

fn parent_of(rel: &str) -> &str {
    rel.rfind('/').map_or("", |at| &rel[..at])
}

/// The entries of each directory, by the directory's path (`""` for the root), each list sorted.
pub fn build_child_index(facts: &EntryFacts) -> BTreeMap<String, Vec<String>> {
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rel, _) in &facts.entries {
        children
            .entry(parent_of(rel).to_owned())
            .or_default()
            .push(rel.clone());
    }
    for bucket in children.values_mut() {
        bucket.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    }
    children
}

struct Planner<'a> {
    facts: &'a EntryFacts,
    decisions: &'a [(String, Decision)],
    claude_home: &'a str,
    conditional_patterns: Vec<&'a str>,
    children: BTreeMap<String, Vec<String>>,
    plan: FarmPlan,
}

impl Planner<'_> {
    fn decision(&self, rel: &str) -> Option<&Decision> {
        self.decisions
            .iter()
            .find(|(known, _)| known == rel)
            .map(|(_, decision)| decision)
    }

    fn fact_is(&self, rel: &str) -> Option<&serde_json::Value> {
        self.facts
            .entries
            .iter()
            .find(|(known, _)| known == rel)
            .map(|(_, fact)| &fact.value)
    }

    fn conditional_rule_could_reach(&self, dir: &str) -> bool {
        self.conditional_patterns
            .iter()
            .any(|pattern| pattern_could_reach_under(pattern, dir))
    }

    /// What the whole subtree under `rel` is decided as, or None when its entries differ.
    fn subtree_decision(&self, rel: &str) -> Option<bool> {
        let mut value = self.decision(rel).map(|decision| decision.shared);
        let mut stack: Vec<&String> = self.children.get(rel).into_iter().flatten().collect();
        while let Some(next) = stack.pop() {
            let Some(decision) = self.decision(next) else {
                continue;
            };
            match value {
                None => value = Some(decision.shared),
                Some(held) if held != decision.shared => return None,
                Some(_) => {}
            }
            stack.extend(self.children.get(next.as_str()).into_iter().flatten());
        }
        value
    }

    fn link_target(&self, rel: &str) -> String {
        join_path(self.claude_home, rel)
    }

    fn link(&mut self, rel: &str) {
        let target = self.link_target(rel);
        self.plan.entries.push(FarmPlanEntry::Link {
            rel: rel.to_owned(),
            target: target.clone(),
        });
        self.plan.links.push((rel.to_owned(), target));
    }

    fn visit(&mut self, rel: &str) {
        let Some(fact) = self.fact_is(rel) else {
            return;
        };
        let (is_directory, is_dangling) = (
            fact["isDirectory"].as_bool() == Some(true),
            fact["isDanglingSymlink"].as_bool() == Some(true),
        );
        let shared = self.decision(rel).map(|decision| decision.shared);
        if !is_directory {
            if shared == Some(true) && is_dangling {
                self.plan.entries.push(FarmPlanEntry::Omit {
                    rel: rel.to_owned(),
                });
                self.plan.dangling.push(rel.to_owned());
            } else if shared == Some(true) {
                self.link(rel);
            } else {
                self.plan.entries.push(FarmPlanEntry::Omit {
                    rel: rel.to_owned(),
                });
            }
            return;
        }
        let reason = if self.conditional_rule_could_reach(rel) {
            Some(MaterialiseReason::ConditionalRule)
        } else {
            match self.subtree_decision(rel) {
                Some(true) => {
                    self.link(rel);
                    return;
                }
                Some(false) => {
                    self.plan.entries.push(FarmPlanEntry::Omit {
                        rel: rel.to_owned(),
                    });
                    return;
                }
                None => Some(MaterialiseReason::SplitDecision),
            }
        };
        if let Some(reason) = reason {
            self.plan.entries.push(FarmPlanEntry::Materialise {
                rel: rel.to_owned(),
                reason,
            });
            self.plan.materialised.push(rel.to_owned());
            for child in self.children.get(rel).cloned().unwrap_or_default() {
                self.visit(&child);
            }
        }
    }
}

/// Plans the farm over the entries, their decisions and the cascade's rules: a directory whose whole subtree is decided alike is linked or left out as one, a directory a conditional rule could reach or whose entries differ is built from its parts, and a shared entry that is a link to nowhere is left out and reported.
pub fn plan_farm(
    facts: &EntryFacts,
    decisions: &[(String, Decision)],
    flattened: &Flattened,
    claude_home: &str,
) -> FarmPlan {
    let children = build_child_index(facts);
    let conditional_patterns = flattened
        .rules
        .iter()
        .filter(|(_, rule)| rule.when.is_some())
        .map(|(_, rule)| rule.canonical_pattern.as_str())
        .collect();
    let roots = children.get("").cloned().unwrap_or_default();
    let mut planner = Planner {
        facts,
        decisions,
        claude_home,
        conditional_patterns,
        children,
        plan: FarmPlan {
            entries: Vec::new(),
            materialised: Vec::new(),
            links: Vec::new(),
            dangling: Vec::new(),
        },
    };
    for rel in roots {
        planner.visit(&rel);
    }
    planner.plan
}
