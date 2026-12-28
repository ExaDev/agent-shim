//! Deciding, for each entry of `~/.claude`, whether it is shared: the secret floor, the rule that wins, the category override and the category default.

use serde_json::{Map, Value, json};

use super::conditions::{ConditionContext, WhenEvaluation, evaluate_when};
use super::flatten::{CompiledRule, Flattened, matching_rules};
use super::types::{Diagnostic, Severity};
use crate::classify::Classification;

/// What `~/.claude` holds that a decision may depend on, for one entry.
#[derive(Clone, Debug, Default)]
pub struct EntryFact {
    pub latest_mtime_ms: f64,
    pub total_size_bytes: f64,
    pub value: Value,
}

/// The facts the decisions are made over: the clock, the working directory's repository, the environment and the entries, in the order the manifest lists them.
pub struct EntryFacts {
    pub now_ms: f64,
    pub home: String,
    pub branch: Option<String>,
    pub branch_detached: Option<bool>,
    pub env: Vec<(String, String)>,
    pub entries: Vec<(String, EntryFact)>,
}

impl EntryFacts {
    fn fact(&self, rel: &str) -> Option<&EntryFact> {
        self.entries
            .iter()
            .find(|(known, _)| known == rel)
            .map(|(_, fact)| fact)
    }
}

/// How a decision was reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    SecretFloor,
    Unclassified,
    EntryRule,
    CategoryOverride,
    CategoryDefault,
}

impl Via {
    fn name(self) -> &'static str {
        match self {
            Self::SecretFloor => "secret-floor",
            Self::Unclassified => "unclassified",
            Self::EntryRule => "entry-rule",
            Self::CategoryOverride => "category-override",
            Self::CategoryDefault => "category-default",
        }
    }
}

/// A rule that matched an entry and was passed over because its condition did not hold, with what failed.
#[derive(Clone, Debug)]
pub struct Eliminated {
    /// The rule's place in the flattened cascade's rules.
    pub rule: usize,
    pub failed: Vec<String>,
}

/// Whether one entry is shared, and why.
#[derive(Clone, Debug)]
pub struct Decision {
    pub rel_path: String,
    pub shared: bool,
    pub via: Via,
    pub category: Option<&'static str>,
    /// The winning rule's place in the flattened cascade's rules.
    pub rule: Option<usize>,
    pub eliminated: Vec<Eliminated>,
}

impl Decision {
    /// The decision as a corpus case records it, with its rules as the flattened cascade shows them.
    pub fn to_json(&self, flattened: &Flattened) -> Value {
        let mut object = Map::new();
        object.insert("relPath".to_owned(), json!(self.rel_path));
        object.insert("shared".to_owned(), json!(self.shared));
        object.insert("via".to_owned(), json!(self.via.name()));
        object.insert(
            "category".to_owned(),
            self.category
                .map_or(Value::Null, |category| json!(category)),
        );
        if let Some(rule) = self.rule {
            object.insert("rule".to_owned(), flattened.rules[rule].1.to_json());
        }
        if !self.eliminated.is_empty() {
            object.insert("eliminated".to_owned(), Value::Array(self.eliminated.iter().map(|entry| json!({ "rule": flattened.rules[entry.rule].1.to_json(), "failed": entry.failed })).collect()));
        }
        Value::Object(object)
    }
}

/// What a rule selection came to: the winner, and the rules passed over before it.
pub struct RuleSelection {
    pub rule: Option<usize>,
    pub eliminated: Vec<Eliminated>,
}

/// The default of each category when nothing else decides.
fn shipped_default(category: &str) -> bool {
    matches!(category, "history" | "knowledge" | "settings")
}

fn index_of(flattened: &Flattened, rule: &CompiledRule) -> usize {
    flattened
        .rules
        .iter()
        .position(|(_, held)| std::ptr::eq(held, rule))
        .unwrap_or(0)
}

/// Summarises the names a classification could not place.
pub fn unclassified_entry_summary(names: &[String]) -> String {
    let quoted = names
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() == 1 {
        format!("{quoted} is not in the category map, so it is excluded")
    } else {
        format!(
            "{} entries are not in the category map, so they are excluded: {quoted}",
            names.len()
        )
    }
}

/// What to do about names a classification could not place.
pub fn unclassified_entry_fix(names: &[String]) -> String {
    format!(
        "Run `agent-shim configure` to classify {}",
        if names.len() == 1 { "it" } else { "them" }
    )
}

/// The message of the diagnostic for unclassified names.
pub fn unclassified_entry_message(names: &[String]) -> String {
    format!(
        "{}. {}.",
        unclassified_entry_summary(names),
        unclassified_entry_fix(names)
    )
}

/// Picks the rule that decides `rel`: the most specific rule that matches it and whose condition holds. A condition that cannot be decided does not pass the rule, which is what a missing fact has always meant.
pub fn select_rule(rel: &str, flattened: &Flattened, context: &ConditionContext) -> RuleSelection {
    let mut eliminated = Vec::new();
    for rule in matching_rules(flattened, rel) {
        let evaluation = evaluate_when(rule.when.as_ref(), context);
        let index = index_of(flattened, rule);
        match evaluation {
            WhenEvaluation::Definite { passed: true, .. } => {
                return RuleSelection {
                    rule: Some(index),
                    eliminated,
                };
            }
            WhenEvaluation::Definite { failed, .. } => eliminated.push(Eliminated {
                rule: index,
                failed,
            }),
            WhenEvaluation::Indeterminate { reason, checked } => eliminated.push(Eliminated {
                rule: index,
                failed: vec![format!(
                    "{} could not be decided: {reason}",
                    checked.join(", ")
                )],
            }),
        }
    }
    RuleSelection {
        rule: None,
        eliminated,
    }
}

fn context_for(facts: &EntryFacts, fact: Option<&EntryFact>) -> ConditionContext {
    ConditionContext {
        now_ms: facts.now_ms,
        latest_mtime_ms: fact.map(|fact| fact.latest_mtime_ms),
        total_size_bytes: fact.map(|fact| fact.total_size_bytes),
        branch: facts.branch.clone(),
        branch_detached: facts.branch_detached.unwrap_or(false),
        env: facts.env.clone(),
        named: Vec::new(),
    }
}

fn diagnostic(
    code: &'static str,
    severity: Severity,
    message: String,
    subject: &str,
    layer: Option<i64>,
) -> Diagnostic {
    Diagnostic {
        code,
        severity,
        message,
        subject: Some(subject.to_owned()),
        layer,
    }
}

/// Decides one entry, with the diagnostics the decision raises.
pub fn resolve_entry(
    rel: &str,
    flattened: &Flattened,
    facts: &EntryFacts,
    classification: &Classification,
) -> (Decision, Vec<Diagnostic>) {
    let mut diagnostics = Vec::new();
    let head = rel.split('/').next().unwrap_or(rel);
    let category = classification.category_of(head);
    let decision = |shared, via, category, rule, eliminated| Decision {
        rel_path: rel.to_owned(),
        shared,
        via,
        category,
        rule,
        eliminated,
    };
    if category == Some("secret") {
        for rule in matching_rules(flattened, rel) {
            diagnostics.push(diagnostic(
                "SECRET_PATH_NEUTRALISED",
                Severity::Warning,
                format!("Entry key \"{}\" matches \"{rel}\", whose real category is secret. Credentials and config backups are never shared with any identity, so this override is ignored for that path.", rule.raw_key),
                rel,
                Some(rule.layer),
            ));
        }
        return (
            decision(false, Via::SecretFloor, category, None, Vec::new()),
            diagnostics,
        );
    }
    let Some(category) = category else {
        diagnostics.push(diagnostic(
            "UNCLASSIFIED_ENTRY",
            Severity::Warning,
            unclassified_entry_message(&[head.to_owned()]),
            head,
            None,
        ));
        return (
            decision(false, Via::Unclassified, None, None, Vec::new()),
            diagnostics,
        );
    };
    let selection = select_rule(rel, flattened, &context_for(facts, facts.fact(rel)));
    if let Some(winner_index) = selection.rule {
        let winner = &flattened.rules[winner_index].1;
        if winner.declared_category != category {
            diagnostics.push(diagnostic(
                "CATEGORY_PREFIX_MISMATCH",
                Severity::Warning,
                format!("Entry key \"{}\" declares the {} category but matches \"{rel}\", which is classified as {category}.", winner.raw_key, winner.declared_category),
                rel,
                Some(winner.layer),
            ));
        }
        diagnostics.extend(report_overridden_exact_keys(winner, flattened, rel));
        return (
            decision(
                winner.value,
                Via::EntryRule,
                Some(category),
                Some(winner_index),
                selection.eliminated,
            ),
            diagnostics,
        );
    }
    if let Some((_, overridden)) = flattened
        .categories
        .iter()
        .find(|(name, _)| name == category)
    {
        return (
            decision(
                *overridden,
                Via::CategoryOverride,
                Some(category),
                None,
                selection.eliminated,
            ),
            diagnostics,
        );
    }
    (
        decision(
            shipped_default(category),
            Via::CategoryDefault,
            Some(category),
            None,
            selection.eliminated,
        ),
        diagnostics,
    )
}

fn report_overridden_exact_keys(
    winner: &CompiledRule,
    flattened: &Flattened,
    rel: &str,
) -> Vec<Diagnostic> {
    if winner.is_exact {
        return Vec::new();
    }
    flattened
        .rules
        .iter()
        .map(|(_, rule)| rule)
        .filter(|candidate| !std::ptr::eq(*candidate, winner) && candidate.is_exact && candidate.layer < winner.layer && candidate.matcher.is_match(rel) && candidate.value != winner.value)
        .map(|candidate| {
            diagnostic(
                "EXACT_ENTRY_OVERRIDDEN_BY_LATER_GLOB",
                Severity::Info,
                format!("For \"{rel}\", the exact key \"{}\" from layer {} is overridden by the glob \"{}\" from the later layer {}. A later layer always wins, so a local rule can only ever tighten what an earlier, shared configuration opened.", candidate.raw_key, candidate.layer, winner.raw_key, winner.layer),
                rel,
                Some(winner.layer),
            )
        })
        .collect()
}

/// Every entry decided, and every diagnostic raised, each once.
pub struct Resolved {
    pub decisions: Vec<(String, Decision)>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Decides every entry of the facts, in the order the manifest lists them.
pub fn resolve_all(
    flattened: &Flattened,
    facts: &EntryFacts,
    classification: &Classification,
) -> Resolved {
    let mut decisions = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = flattened.diagnostics.clone();
    for (rel, _) in &facts.entries {
        let (decision, raised) = resolve_entry(rel, flattened, facts, classification);
        match decisions
            .iter_mut()
            .find(|(known, _): &&mut (String, Decision)| known == rel)
        {
            Some(slot) => slot.1 = decision,
            None => decisions.push((rel.clone(), decision)),
        }
        diagnostics.extend(raised);
    }
    let mut seen: Vec<String> = Vec::new();
    let unique = diagnostics
        .into_iter()
        .filter(|diagnostic| {
            let key = format!(
                "{} {} {} {}",
                diagnostic.code,
                diagnostic.subject.as_deref().unwrap_or(""),
                diagnostic
                    .layer
                    .map_or_else(String::new, |layer| layer.to_string()),
                diagnostic.message
            );
            if seen.contains(&key) {
                false
            } else {
                seen.push(key);
                true
            }
        })
        .collect();
    Resolved {
        decisions,
        diagnostics: unique,
    }
}

/// The top-level `~/.claude` entry names a fact manifest holds, each once, in sorted order.
pub fn top_level_names(facts: &EntryFacts) -> Vec<String> {
    let mut names: Vec<String> = facts
        .entries
        .iter()
        .filter_map(|(rel, _)| {
            rel.split('/')
                .next()
                .filter(|head| !head.is_empty())
                .map(str::to_owned)
        })
        .collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    names.dedup();
    names
}
