//! Evaluating the `when` of an entries rule: a few fields every one of which must hold, or a predicate tree of trilean, over the facts about the entry and the repository.

use serde_json::{Map, Value, json};
use trilean_eval::evaluate::{
    EcmaScriptRegex, EcmaScriptSubset, Evaluation, Evaluator, Resolution, SyncResolvers,
};
use trilean_eval::{ComputedValue, IndeterminateReason, JsonValue, PredicateNode, schemas};
use trilean_json_shape::Value as ShapeValue;

use super::matching::match_branch;

const MS_PER_UNIT: [(&str, f64); 6] = [
    ("ms", 1.0),
    ("s", 1_000.0),
    ("m", 60_000.0),
    ("h", 3_600_000.0),
    ("d", 86_400_000.0),
    ("w", 604_800_000.0),
];

/// A duration literal as the schema's own pattern reads one: a whole count with no leading zero (or zero alone) and a unit.
fn split_duration(value: &str) -> Option<(f64, f64)> {
    let digits_end = value.bytes().position(|byte| !byte.is_ascii_digit())?;
    let (count, unit) = value.split_at(digits_end);
    if count.is_empty() || (count.len() > 1 && count.starts_with('0')) {
        return None;
    }
    let multiplier = MS_PER_UNIT.iter().find(|(name, _)| *name == unit)?.1;
    Some((count.parse().ok()?, multiplier))
}

/// Parses a duration literal like `90d` or `500ms` into milliseconds, or says why it is not one.
pub fn parse_duration(value: &str) -> Result<f64, String> {
    split_duration(value).map(|(count, multiplier)| count * multiplier).ok_or_else(|| format!("\"{value}\" is not a valid duration. Expected a count followed by ms, s, m, h, d, or w."))
}

/// Whether a text satisfies the schema's duration pattern.
pub fn is_duration(value: &str) -> bool {
    split_duration(value).is_some()
}

/// What a `when` is evaluated against.
#[derive(Default)]
pub struct ConditionContext {
    pub now_ms: f64,
    /// The newest modification time and the total size beneath the entry being decided, when there is one.
    pub latest_mtime_ms: Option<f64>,
    pub total_size_bytes: Option<f64>,
    pub branch: Option<String>,
    pub branch_detached: bool,
    pub env: Vec<(String, String)>,
    /// The pool, request and provider facts, by the reference name a condition uses for each: the same namespace serves the cascade, a pool member's policy and a provider's routes. A later entry replaces an earlier one of the same name.
    pub named: Vec<(String, NamedFact)>,
}

/// One fact a reference can name, of the kind it computes as.
#[derive(Clone, Debug, PartialEq)]
pub enum NamedFact {
    Number(f64),
    Text(String),
    Boolean(bool),
}

const WINDOWS: [&str; 3] = ["fiveHour", "sevenDay", "extraUsage"];
const WINDOW_FACTS: [&str; 3] = ["remaining", "utilization", "hoursUntilReset"];

/// The reference names one set of windows answers under `prefix` (`quota`, or `provider.<name>`): `<window>.remaining`, `.utilization` and `.hoursUntilReset` for each window present, a fact left out when it is not a number.
fn window_facts(prefix: &str, windows: &Value, into: &mut Vec<(String, NamedFact)>) {
    for window in WINDOWS {
        let Some(facts) = windows.get(window).filter(|facts| facts.is_object()) else {
            continue;
        };
        for fact in WINDOW_FACTS {
            if let Some(number) = facts.get(fact).and_then(Value::as_f64) {
                into.push((
                    format!("{prefix}.{window}.{fact}"),
                    NamedFact::Number(number),
                ));
            }
        }
    }
}

impl ConditionContext {
    /// The context a JSON object gives, in the shape the TypeScript evaluator reads: `{ nowMs, env, fact?, branch?, branchDetached?, pool?, request?, providerQuota? }`. None when `nowMs` or `env` is missing or of the wrong kind.
    pub fn from_json(given: &Value) -> Option<Self> {
        let fact = given.get("fact");
        let mut named = Vec::new();
        if let Some(pool) = given.get("pool").filter(|pool| pool.is_object()) {
            window_facts("quota", pool, &mut named);
            for (key, name) in [
                ("burnPerHour", "quota.burnPerHour"),
                ("lastPickHoursAgo", "session.lastPickHoursAgo"),
            ] {
                if let Some(number) = pool.get(key).and_then(Value::as_f64) {
                    named.push((name.to_owned(), NamedFact::Number(number)));
                }
            }
            if let Some(flag) = pool.get("resuming").and_then(Value::as_bool) {
                named.push(("session.resuming".to_owned(), NamedFact::Boolean(flag)));
            }
        }
        if let Some(request) = given.get("request").filter(|request| request.is_object()) {
            if let Some(model) = request.get("model").and_then(Value::as_str) {
                named.push((
                    "request.model".to_owned(),
                    NamedFact::Text(model.to_owned()),
                ));
            }
            for key in ["hasImage", "toolsPresent", "thinking", "isCountTokens"] {
                if let Some(flag) = request.get(key).and_then(Value::as_bool) {
                    named.push((format!("request.{key}"), NamedFact::Boolean(flag)));
                }
            }
            if let Some(number) = request.get("maxTokens").and_then(Value::as_f64) {
                named.push(("request.maxTokens".to_owned(), NamedFact::Number(number)));
            }
        }
        if let Some(providers) = given.get("providerQuota").and_then(Value::as_object) {
            for (name, windows) in providers {
                window_facts(&format!("provider.{name}"), windows, &mut named);
            }
        }
        Some(Self {
            now_ms: given.get("nowMs")?.as_f64()?,
            latest_mtime_ms: fact.and_then(|fact| fact.get("latestMtimeMs")?.as_f64()),
            total_size_bytes: fact.and_then(|fact| fact.get("totalSizeBytes")?.as_f64()),
            branch: given
                .get("branch")
                .and_then(Value::as_str)
                .map(str::to_owned),
            branch_detached: given
                .get("branchDetached")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            env: given
                .get("env")?
                .as_object()?
                .iter()
                .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
                .collect(),
            named,
        })
    }
}

/// The result of evaluating one `when`.
#[derive(Debug, PartialEq)]
pub enum WhenEvaluation {
    /// Which condition fields were present and evaluated, and which of them did not hold.
    Definite {
        passed: bool,
        checked: Vec<String>,
        failed: Vec<String>,
    },
    /// A datum the condition needed is missing, or wrong: not false, since a missing fact is not a failed one.
    Indeterminate {
        reason: String,
        checked: Vec<String>,
    },
}

impl WhenEvaluation {
    /// The evaluation as a corpus case records it.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Definite {
                passed,
                checked,
                failed,
            } => {
                json!({ "status": "definite", "passed": passed, "checked": checked, "failed": failed })
            }
            Self::Indeterminate { reason, checked } => {
                json!({ "status": "indeterminate", "reason": reason, "checked": checked })
            }
        }
    }
}

/// The facts a reference names, by the names the `when` forms document.
struct Facts<'a>(&'a ConditionContext);

impl SyncResolvers<()> for Facts<'_> {
    type Error = std::convert::Infallible;

    fn resolve_value(&self, key: &JsonValue, _: &()) -> Result<Resolution, Self::Error> {
        let context = self.0;
        let ShapeValue::String(key) = &key.0 else {
            return Ok(Resolution::Absent {
                not_yet_known: false,
            });
        };
        let number =
            |value: Option<f64>| value.map(|value| ComputedValue::Number { value, unit: None });
        let found = match key.as_str() {
            "now" => number(Some(context.now_ms)),
            "entry.latestMtimeMs" => number(context.latest_mtime_ms),
            "entry.totalSizeBytes" => number(context.total_size_bytes),
            "repo.branch" => context
                .branch
                .clone()
                .map(|value| ComputedValue::Text { value }),
            "repo.detached" => Some(ComputedValue::Boolean {
                value: context.branch_detached,
            }),
            other => match other.strip_prefix("env.") {
                Some(name) => {
                    context
                        .env
                        .iter()
                        .find(|(known, _)| known == name)
                        .map(|(_, value)| ComputedValue::Text {
                            value: value.clone(),
                        })
                }
                None => context
                    .named
                    .iter()
                    .rev()
                    .find(|(known, _)| known == other)
                    .map(|(_, fact)| match fact {
                        NamedFact::Number(value) => ComputedValue::Number {
                            value: *value,
                            unit: None,
                        },
                        NamedFact::Text(value) => ComputedValue::Text {
                            value: value.clone(),
                        },
                        NamedFact::Boolean(value) => ComputedValue::Boolean { value: *value },
                    }),
            },
        };
        Ok(found.map_or(
            Resolution::Absent {
                not_yet_known: false,
            },
            Resolution::Found,
        ))
    }

    fn resolve_lookup(
        &self,
        _: &JsonValue,
        _: &[ComputedValue],
        _: &(),
    ) -> Result<Resolution, Self::Error> {
        Ok(Resolution::Absent {
            not_yet_known: false,
        })
    }

    fn resolve_collection(&self, _: &JsonValue, _: &()) -> Result<Vec<()>, Self::Error> {
        Ok(Vec::new())
    }
}

/// A serde_json value as trilean reads one, keeping the order of an object's members.
pub fn shape_value(value: &Value) -> ShapeValue {
    match value {
        Value::Null => ShapeValue::Null,
        Value::Bool(flag) => ShapeValue::Bool(*flag),
        Value::Number(number) => ShapeValue::Number(number.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => ShapeValue::String(text.clone()),
        Value::Array(items) => ShapeValue::Array(items.iter().map(shape_value).collect()),
        Value::Object(members) => ShapeValue::Object(
            members
                .iter()
                .map(|(name, member)| (name.clone(), shape_value(member)))
                .collect(),
        ),
    }
}

/// A regular-expression engine the evaluator borrows, so one engine serves every field of a condition.
struct Borrowed<'a>(&'a dyn EcmaScriptRegex);

impl EcmaScriptRegex for Borrowed<'_> {
    fn test(&self, pattern: &str, text: &str) -> Result<bool, IndeterminateReason> {
        self.0.test(pattern, text)
    }
}

fn evaluate_tree(
    tree: &Value,
    context: &ConditionContext,
    regex: &dyn EcmaScriptRegex,
) -> Result<bool, IndeterminateReason> {
    let node: PredicateNode =
        schemas::read_predicate(&shape_value(tree)).map_err(|issues| IndeterminateReason {
            code: trilean_eval::IndeterminateCode::WrongType,
            message: format!("{} problem(s) in the tree", issues.len()),
        })?;
    match Evaluator::new()
        .with_regex(Borrowed(regex))
        .evaluate_predicate(&node, &(), &Facts(context))
    {
        Ok(Evaluation::Definite(passed)) => Ok(passed),
        Ok(Evaluation::Indeterminate(reason)) => Err(reason),
        Err(_) => unreachable!("the facts never fail and no function is registered"),
    }
}

fn reference(key: &str) -> Value {
    json!({ "kind": "reference", "key": key })
}

fn number_literal(value: f64) -> Value {
    json!({ "kind": "numberLiteral", "value": value })
}

/// The predicate one field of the object form maps onto.
fn field_predicate(field: &str, when: &Map<String, Value>, context: &ConditionContext) -> Value {
    match field {
        "newerThan" => {
            json!({ "kind": "compare", "op": "gte", "left": reference("entry.latestMtimeMs"), "right": number_literal(context.now_ms - parse_duration(when["newerThan"].as_str().unwrap_or("")).unwrap_or(f64::NAN)) })
        }
        "olderThan" => {
            json!({ "kind": "compare", "op": "lt", "left": reference("entry.latestMtimeMs"), "right": number_literal(context.now_ms - parse_duration(when["olderThan"].as_str().unwrap_or("")).unwrap_or(f64::NAN)) })
        }
        "maxSizeBytes" => {
            json!({ "kind": "compare", "op": "lte", "left": reference("entry.totalSizeBytes"), "right": number_literal(when["maxSizeBytes"].as_f64().unwrap_or(0.0)) })
        }
        "branch" => json!({
            "kind": "allOf",
            "operands": [
                { "kind": "textCompare", "op": "portableMatches", "left": reference("repo.branch"), "right": { "kind": "textLiteral", "value": when["branch"].as_str().unwrap_or("") } },
                { "kind": "compare", "op": "eq", "left": reference("repo.detached"), "right": { "kind": "booleanLiteral", "value": false } },
            ],
        }),
        _ => {
            let entries = when["env"].as_object().map(|map| map.iter().map(|(name, expected)| json!({ "kind": "textCompare", "op": "equals", "left": reference(&format!("env.{name}")), "right": { "kind": "textLiteral", "value": expected } })).collect::<Vec<_>>()).unwrap_or_default();
            json!({ "kind": "allOf", "operands": entries })
        }
    }
}

/// Evaluates a `when`, in either form. The object form needs every field it has to hold, in the order `newerThan`, `olderThan`, `maxSizeBytes`, `branch`, `env`, and stops at the first field that cannot be decided. The predicate form is a trilean tree, evaluated over the same facts.
pub fn evaluate_when(when: Option<&Value>, context: &ConditionContext) -> WhenEvaluation {
    evaluate_when_using(when, context, &EcmaScriptSubset)
}

/// The regular-expression engine of a host that has a full one, as a condition's `matches` and `notMatches` read it: `new RegExp(pattern)` with no flags, tested with `.test(text)`. The portable subset the default engine reads refuses `.` and `\s`, which an engine of the host's own answers.
pub trait HostRegExp {
    /// Whether `pattern` matches somewhere in `text`, or None when the host cannot compile `pattern`.
    fn test(&self, pattern: &str, text: &str) -> Option<bool>;
}

/// A host's engine as the evaluator reads one, saying what it says when the host cannot compile a pattern.
struct HostEngine<'a>(&'a dyn HostRegExp);

impl EcmaScriptRegex for HostEngine<'_> {
    fn test(&self, pattern: &str, text: &str) -> Result<bool, IndeterminateReason> {
        self.0
            .test(pattern, text)
            .ok_or_else(|| IndeterminateReason {
                code: trilean_eval::IndeterminateCode::WrongType,
                message: format!("'{pattern}' is not a valid regular expression pattern"),
            })
    }
}

/// `evaluate_when` with the host's own regular-expression engine for a `matches` or `notMatches` pattern.
pub fn evaluate_when_with(
    when: Option<&Value>,
    context: &ConditionContext,
    regex: &dyn HostRegExp,
) -> WhenEvaluation {
    evaluate_when_using(when, context, &HostEngine(regex))
}

fn evaluate_when_using(
    when: Option<&Value>,
    context: &ConditionContext,
    regex: &dyn EcmaScriptRegex,
) -> WhenEvaluation {
    let Some(when) = when else {
        return WhenEvaluation::Definite {
            passed: true,
            checked: Vec::new(),
            failed: Vec::new(),
        };
    };
    let Some(object) = when.as_object() else {
        return WhenEvaluation::Indeterminate {
            reason: "the condition is not an object".to_owned(),
            checked: Vec::new(),
        };
    };
    if object.contains_key("kind") {
        return match evaluate_tree(when, context, regex) {
            Ok(passed) => WhenEvaluation::Definite {
                passed,
                checked: vec!["predicate".to_owned()],
                failed: if passed {
                    Vec::new()
                } else {
                    vec!["predicate".to_owned()]
                },
            },
            Err(reason) => WhenEvaluation::Indeterminate {
                reason: reason.message,
                checked: vec!["predicate".to_owned()],
            },
        };
    }
    let mut checked = Vec::new();
    let mut failed = Vec::new();
    for field in ["newerThan", "olderThan", "maxSizeBytes", "branch", "env"] {
        if !object.contains_key(field) {
            continue;
        }
        checked.push(field.to_owned());
        match evaluate_tree(&field_predicate(field, object, context), context, regex) {
            Err(reason) => {
                return WhenEvaluation::Indeterminate {
                    reason: reason.message,
                    checked,
                };
            }
            Ok(false) => failed.push(field.to_owned()),
            Ok(true) => {}
        }
    }
    WhenEvaluation::Definite {
        passed: failed.is_empty(),
        checked,
        failed,
    }
}

/// Whether a `when` references the named fact, by walking the predicate tree for reference nodes with that key.
pub fn references_fact(when: Option<&Value>, key: &str) -> bool {
    fn walk(node: &Value, key: &str) -> bool {
        match node {
            Value::Array(items) => items.iter().any(|item| walk(item, key)),
            Value::Object(members) => {
                (members.get("kind").and_then(Value::as_str) == Some("reference")
                    && members.get("key").and_then(Value::as_str) == Some(key))
                    || members.values().any(|member| walk(member, key))
            }
            _ => false,
        }
    }
    when.is_some_and(|when| when.get("kind").is_some() && walk(when, key))
}

/// Whether the `when` is present but an empty object, which is vacuously true and so has no effect.
pub fn is_vacuous_when(when: Option<&Value>) -> bool {
    when.and_then(Value::as_object)
        .is_some_and(|object| !object.contains_key("kind") && object.is_empty())
}

/// Whether `branch` matches a pattern, as the object form's `branch` field does not (that field is a trilean text match) but a directory rule's branch does.
pub fn branch_matches(pattern: &str, branch: Option<&str>, detached: bool) -> bool {
    match_branch(pattern, branch, detached)
}
