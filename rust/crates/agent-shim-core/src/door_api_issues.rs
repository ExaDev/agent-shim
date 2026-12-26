//! Why an input of the door's typed API is refused: the issues Zod reports for the TypeScript's schema of it, in its wording, order and member order.
//!
//! The walk follows the shape the schema was ported to. What a shape cannot say, a trimmed string or a rule between members, is written here by the name of the type that has it. A part the TypeScript reads with a configuration file's own schema is read the same way here, so its issues are the file reader's.

use std::path::Path;

use serde_json::{Map, Value, json};
use trilean_json_shape::{Definitions, Kind, ObjectDef, ShapeDef};

use crate::config_parse::{self, Parsed};
use crate::config_schema::TimeZoneCheck;
use crate::door_api_shapes::{
    RC_COMPACT_INSTRUCTIONS_MAX_CHARS, RC_GOAL_CONDITION_MAX_CHARS, STATUSLINE_EXTRA_GROUP,
};
use crate::resolve::conditions::shape_value;
use crate::sanitise::is_js_space;

/// The largest integer a JavaScript number holds exactly, which Zod's integers are held to.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// The name the minimal document around a part of a file is read under.
const PART: &str = "fragment";

const UNION_MESSAGE: &str = "Invalid input";

/// Where the message of an issue is written: Zod writes it after the path for its own issues, and before it for one added with no path of its own.
#[derive(Clone, Copy)]
enum Order {
    PathFirst,
    MessageFirst,
}

struct Issue {
    /// The members written before the path and the message.
    head: Vec<(&'static str, Value)>,
    path: Vec<Value>,
    message: String,
    order: Order,
    /// Whether a union stops preferring the option the issue came from, and later rules of the object are skipped.
    aborts: bool,
}

impl Issue {
    fn new(head: Vec<(&'static str, Value)>, message: impl Into<String>, aborts: bool) -> Self {
        Issue {
            head,
            path: Vec::new(),
            message: message.into(),
            order: Order::PathFirst,
            aborts,
        }
    }

    /// An issue a rule of the schema adds itself.
    fn custom(message: impl Into<String>) -> Self {
        Issue::new(vec![("code", json!("custom"))], message, false)
    }

    fn under(mut self, key: Value) -> Self {
        self.path.insert(0, key);
        self
    }

    fn into_json(self) -> Value {
        let mut members = Map::new();
        for (name, value) in self.head {
            members.insert(name.to_owned(), value);
        }
        let path = ("path", Value::Array(self.path));
        let message = ("message", Value::String(self.message));
        let tail = match self.order {
            Order::PathFirst => [path, message],
            Order::MessageFirst => [message, path],
        };
        for (name, value) in tail {
            members.insert(name.to_owned(), value);
        }
        Value::Object(members)
    }
}

fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn wrong_type(expected: &str, value: Option<&Value>) -> Issue {
    Issue::new(
        vec![
            ("expected", json!(expected)),
            ("code", json!("invalid_type")),
        ],
        format!(
            "Invalid input: expected {expected}, received {}",
            received(value)
        ),
        true,
    )
}

/// The refusal of a value that is none of the values a literal or an enumeration allows.
fn wrong_value(allowed: Vec<Value>) -> Issue {
    let written: Vec<String> = allowed.iter().map(Value::to_string).collect();
    let message = match written.as_slice() {
        [only] => format!("Invalid input: expected {only}"),
        _ => format!("Invalid option: expected one of {}", written.join("|")),
    };
    Issue::new(
        vec![
            ("code", json!("invalid_value")),
            ("values", Value::Array(allowed)),
        ],
        message,
        true,
    )
}

/// The length Zod's size rules measure: a string's in UTF-16 code units, or an array's. They run on either whatever type was expected.
fn size_of(value: Option<&Value>) -> Option<(&'static str, &'static str, usize)> {
    match value? {
        Value::String(text) => Some(("string", "characters", text.encode_utf16().count())),
        Value::Array(items) => Some(("array", "items", items.len())),
        _ => None,
    }
}

fn size_issues(value: Option<&Value>, least: Option<usize>, most: Option<usize>) -> Vec<Issue> {
    let Some((origin, unit, size)) = size_of(value) else {
        return Vec::new();
    };
    let mut issues = Vec::new();
    if let Some(least) = least.filter(|&least| size < least) {
        issues.push(Issue::new(
            vec![
                ("origin", json!(origin)),
                ("code", json!("too_small")),
                ("minimum", json!(least)),
                ("inclusive", json!(true)),
            ],
            format!("Too small: expected {origin} to have >={least} {unit}"),
            false,
        ));
    }
    if let Some(most) = most.filter(|&most| size > most) {
        issues.push(Issue::new(
            vec![
                ("origin", json!(origin)),
                ("code", json!("too_big")),
                ("maximum", json!(most)),
                ("inclusive", json!(true)),
            ],
            format!("Too big: expected {origin} to have <={most} {unit}"),
            false,
        ));
    }
    issues
}

/// A number as JavaScript writes it: without a fraction when it has none.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn figure(number: f64) -> Value {
    if number.fract() == 0.0 && number.abs() <= MAX_SAFE_INTEGER as f64 {
        json!(number as i64)
    } else {
        json!(number)
    }
}

/// One of the bounds of a number: `sign` is `>`, `>=`, `<` or `<=`.
fn out_of_bounds(origin: &str, sign: &str, bound: f64) -> Issue {
    let small = sign.starts_with('>');
    let (code, key, size) = if small {
        ("too_small", "minimum", "small")
    } else {
        ("too_big", "maximum", "big")
    };
    let bound = figure(bound);
    Issue::new(
        vec![
            ("origin", json!(origin)),
            ("code", json!(code)),
            (key, bound.clone()),
            ("inclusive", json!(sign.ends_with('='))),
        ],
        format!("Too {size}: expected {origin} to be {sign}{bound}"),
        false,
    )
}

/// The refusal of an integer past what a JavaScript number holds exactly.
fn unsafe_integer(number: f64) -> Option<Issue> {
    #[allow(clippy::cast_precision_loss)]
    let limit = MAX_SAFE_INTEGER as f64;
    let (code, key, bound, size, sign) = if number > limit {
        ("too_big", "maximum", MAX_SAFE_INTEGER, "big", "<=")
    } else if number < -limit {
        ("too_small", "minimum", -MAX_SAFE_INTEGER, "small", ">=")
    } else {
        return None;
    };
    Some(Issue::new(
        vec![
            ("code", json!(code)),
            (key, json!(bound)),
            (
                "note",
                json!("Integers must be within the safe integer range."),
            ),
            ("origin", json!("int")),
            ("inclusive", json!(true)),
        ],
        format!("Too {size}: expected int to be {sign}{bound}"),
        false,
    ))
}

fn integer_issues(
    value: Option<&Value>,
    min: Option<f64>,
    exclusive_min: Option<f64>,
    max: Option<f64>,
) -> Vec<Issue> {
    let Some(number) = value.and_then(Value::as_f64) else {
        return vec![wrong_type("number", value)];
    };
    if number.fract() != 0.0 {
        let mut issue = wrong_type("int", value);
        issue.head.insert(1, ("format", json!("safeint")));
        return vec![issue];
    }
    let mut issues: Vec<Issue> = unsafe_integer(number).into_iter().collect();
    // A lower bound of one is how the shapes write `positive()`, which Zod words as more than zero.
    match (min, exclusive_min) {
        (Some(min), _) if (min - 1.0).abs() < f64::EPSILON => {
            if number <= 0.0 {
                issues.push(out_of_bounds("number", ">", 0.0));
            }
        }
        (Some(min), _) if number < min => issues.push(out_of_bounds("number", ">=", min)),
        (_, Some(above)) if number <= above => issues.push(out_of_bounds("number", ">", above)),
        _ => {}
    }
    // A bound at the largest safe integer is the unsigned type's own, which the check above already says.
    #[allow(clippy::cast_precision_loss)]
    let declared = max.filter(|&max| max < MAX_SAFE_INTEGER as f64);
    if let Some(max) = declared.filter(|&max| number > max) {
        issues.push(out_of_bounds("number", "<=", max));
    }
    issues
}

fn pattern_issue(pattern: &str, flags: &str, message: Option<&str>) -> Issue {
    let written = format!("/{pattern}/{flags}");
    let message = message.map_or_else(
        || format!("Invalid string: must match pattern {written}"),
        str::to_owned,
    );
    Issue::new(
        vec![
            ("origin", json!("string")),
            ("code", json!("invalid_format")),
            ("format", json!("regex")),
            ("pattern", json!(written)),
        ],
        message,
        false,
    )
}

fn unrecognised(keys: Vec<&str>) -> Issue {
    let quoted: Vec<String> = keys.iter().map(|key| json!(key).to_string()).collect();
    let plural = if keys.len() > 1 { "s" } else { "" };
    Issue::new(
        vec![("code", json!("unrecognized_keys")), ("keys", json!(keys))],
        format!("Unrecognized key{plural}: {}", quoted.join(", ")),
        false,
    )
}

fn aborted(issues: &[Issue]) -> bool {
    issues.iter().any(|issue| issue.aborts)
}

/// A part read by a file's schema inside the smallest valid document around it: its issues at their paths inside the part.
fn part_issues(parsed: Parsed, at: &[&str]) -> Vec<Issue> {
    let Err(found) = parsed else {
        return Vec::new();
    };
    found
        .into_iter()
        .map(|found| {
            let inside = at
                .iter()
                .enumerate()
                .all(|(position, step)| found.path.get(position).is_some_and(|at| at == step));
            let path = if inside {
                found
                    .path
                    .into_iter()
                    .skip(at.len())
                    .map(Value::String)
                    .collect()
            } else {
                Vec::new()
            };
            Issue {
                head: vec![("code", json!("custom"))],
                path,
                message: found.message,
                order: Order::MessageFirst,
                aborts: true,
            }
        })
        .collect()
}

/// The shapes one input is checked against, and what the checks ask of the host.
pub(crate) struct Checker<'a> {
    pub definitions: &'a Definitions,
    pub is_time_zone: TimeZoneCheck<'a>,
}

impl Checker<'_> {
    /// Every issue of `value` as the input `name` names, in the form the typed API sends it.
    pub(crate) fn input(&self, name: &str, root: &ShapeDef, value: Option<&Value>) -> Vec<Value> {
        let mut issues = match &root.kind {
            Kind::Object(object) => self.object(name, object, value),
            _ => self.shape(root, value),
        };
        if !aborted(&issues) {
            issues.extend(rules_between_members(name, value));
        }
        issues.into_iter().map(Issue::into_json).collect()
    }

    fn shape(&self, shape: &ShapeDef, value: Option<&Value>) -> Vec<Issue> {
        match &shape.kind {
            Kind::Any => Vec::new(),
            Kind::Null => match value {
                Some(Value::Null) => Vec::new(),
                _ => vec![wrong_type("null", value)],
            },
            Kind::Bool => match value {
                Some(Value::Bool(_)) => Vec::new(),
                _ => vec![wrong_type("boolean", value)],
            },
            Kind::ConstBool(expected) => match value {
                Some(Value::Bool(found)) if found == expected => Vec::new(),
                _ => vec![wrong_value(vec![json!(expected)])],
            },
            Kind::ConstString(expected) => match value.and_then(Value::as_str) {
                Some(found) if found == expected => Vec::new(),
                _ => vec![wrong_value(vec![json!(expected)])],
            },
            Kind::Enum(options) => match value.and_then(Value::as_str) {
                Some(found) if options.iter().any(|option| option == found) => Vec::new(),
                _ => vec![wrong_value(
                    options.iter().map(|option| json!(option)).collect(),
                )],
            },
            Kind::String {
                min_length,
                max_length,
                pattern,
            } => {
                let text = value.and_then(Value::as_str);
                let mut issues: Vec<Issue> = match text {
                    Some(_) => Vec::new(),
                    None => vec![wrong_type("string", value)],
                };
                issues.extend(size_issues(
                    value,
                    *min_length,
                    max_length.map(|most| most.limit),
                ));
                if let (Some(source), Some(text)) = (pattern, text)
                    && !trilean_json_shape::accepts(
                        self.definitions,
                        &ShapeDef::new(Kind::String {
                            min_length: None,
                            max_length: None,
                            pattern: Some(source.clone()),
                        }),
                        &shape_value(&json!(text)),
                    )
                {
                    issues.push(pattern_issue(source, "", None));
                }
                issues
            }
            Kind::Integer {
                min,
                exclusive_min,
                max,
            } => integer_issues(value, *min, *exclusive_min, *max),
            Kind::Number { .. } => match value {
                Some(Value::Number(_)) => Vec::new(),
                _ => vec![wrong_type("number", value)],
            },
            Kind::Array {
                items,
                min_items,
                max_items,
                ..
            } => {
                let elements = value.and_then(Value::as_array);
                let mut issues: Vec<Issue> = match elements {
                    Some(_) => Vec::new(),
                    None => vec![wrong_type("array", value)],
                };
                for (position, element) in elements.into_iter().flatten().enumerate() {
                    issues.extend(
                        self.shape(items, Some(element))
                            .into_iter()
                            .map(|issue| issue.under(json!(position))),
                    );
                }
                issues.extend(size_issues(value, *min_items, *max_items));
                issues
            }
            Kind::Map { values, .. } => match value.and_then(Value::as_object) {
                None => vec![wrong_type("record", value)],
                Some(entries) => entries
                    .iter()
                    .flat_map(|(key, entry)| {
                        self.shape(values, Some(entry))
                            .into_iter()
                            .map(move |issue| issue.under(json!(key)))
                    })
                    .collect(),
            },
            Kind::Object(object) => self.object("", object, value),
            Kind::OneOf(alternatives) => self.union(alternatives, value),
            Kind::Ref(name) => self.named(name, value),
            // No input shape is written with these.
            Kind::Not(_) | Kind::AllOf(_) | Kind::Tagged { .. } => Vec::new(),
        }
    }

    /// A value of the type `name`.
    fn named(&self, name: &str, value: Option<&Value>) -> Vec<Issue> {
        if let Some(issues) = value.and_then(|value| self.part(name, value)) {
            return issues;
        }
        match self.definitions.get(name) {
            Some(ShapeDef {
                kind: Kind::Object(object),
                ..
            }) => self.object(name, object, value),
            Some(shape) => self.shape(shape, value),
            None => Vec::new(),
        }
    }

    /// The issues of a part of a configuration file, or nothing when `name` is not one.
    fn part(&self, name: &str, value: &Value) -> Option<Vec<Issue>> {
        let source = json!({ "env": "AGENT_SHIM_FRAGMENT" });
        let identity = |document: Value| config_parse::parse_identity(&document, self.is_time_zone);
        Some(match name {
            "Anchor" => part_issues(
                identity(json!({ "name": PART, "anchors": [value] })),
                &["anchors", "0"],
            ),
            "CredentialCache" => part_issues(
                identity(
                    json!({ "name": PART, "credential": { "sources": [source], "cache": value } }),
                ),
                &["credential", "cache"],
            ),
            "IdentityLabel" => part_issues(
                identity(json!({ "name": PART, "label": value })),
                &["label"],
            ),
            "CodexConfig" => part_issues(
                config_parse::parse_provider(
                    &json!({ "kind": "codex", "displayName": PART, "credential": { "sources": [source] }, "codex": value }),
                    // A codex provider names no URL.
                    &|_| None,
                ),
                &["codex"],
            ),
            "RemoteCredentialSource" => {
                let mut issues = part_issues(
                    identity(json!({ "name": PART, "credential": { "sources": [value] } })),
                    &["credential", "sources", "0"],
                );
                if issues.is_empty() && value.get("command").is_some() {
                    issues.push(Issue::custom(
                        "a command credential source is not accepted from this caller",
                    ));
                }
                issues
            }
            _ => return None,
        })
    }

    /// An object of the type `name`, which is empty for one with no rules of its own.
    fn object(&self, name: &str, object: &ObjectDef, value: Option<&Value>) -> Vec<Issue> {
        let Some(members) = value.and_then(Value::as_object) else {
            return vec![wrong_type("object", value)];
        };
        let mut issues = Vec::new();
        for field in &object.fields {
            let entry = members.get(&field.name);
            if entry.is_none() && !field.required {
                continue;
            }
            let found = self.field(name, &field.name, &field.shape, entry);
            issues.extend(
                found
                    .into_iter()
                    .map(|issue| issue.under(json!(field.name))),
            );
        }
        let unknown: Vec<&str> = members
            .keys()
            .map(String::as_str)
            .filter(|key| !object.fields.iter().any(|field| field.name == *key))
            .collect();
        if !unknown.is_empty() {
            issues.push(unrecognised(unknown));
        }
        issues
    }

    /// One member of an object of the type `owner`, with the rules that member alone has.
    fn field(
        &self,
        owner: &str,
        name: &str,
        shape: &ShapeDef,
        value: Option<&Value>,
    ) -> Vec<Issue> {
        match (owner, name) {
            ("ProviderCredentialAddWrite", "sources") if value.is_none() => {
                let mut issue = wrong_type("nonoptional", value);
                issue.head.reverse();
                vec![issue]
            }
            ("RcGoalSetInput", "condition") => {
                trimmed_issues(value, RC_GOAL_CONDITION_MAX_CHARS, |text| {
                    text.contains(['\r', '\n']).then(|| {
                        pattern_issue("^[^\\r\\n]*$", "u", Some("a goal condition is one line"))
                    })
                })
            }
            ("RcCompactWithInstructionsInput", "instructions") => {
                trimmed_issues(value, RC_COMPACT_INSTRUCTIONS_MAX_CHARS, |_| None)
            }
            ("RcQuestionTextSelection", "text") => {
                let mut issues = self.shape(shape, value);
                if value
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.trim_matches(is_js_space).is_empty())
                {
                    issues.push(Issue::custom("free text must not be blank"));
                }
                issues
            }
            ("ConfigPoolAddInput", "compactAtUtilisation") => percentage_issues(value),
            ("ConfigPoolSetInput", "compactAtUtilisation") => {
                // The union with `false` that the shape writes, with the percentage's own rule in it.
                choose(vec![
                    percentage_issues(value),
                    self.shape(&ShapeDef::new(Kind::ConstBool(false)), value),
                ])
            }
            ("ConfigStatuslinePatch", "set") => {
                let mut issues = self.shape(shape, value);
                if !aborted(&issues) {
                    issues.extend(extra_statusline_issues(value));
                }
                issues
            }
            _ => self.shape(shape, value),
        }
    }

    fn union(&self, alternatives: &[ShapeDef], value: Option<&Value>) -> Vec<Issue> {
        // One alternative is a type the shape wraps, not a union in the TypeScript.
        if let [only] = alternatives {
            return self.shape(only, value);
        }
        choose(
            alternatives
                .iter()
                .map(|alternative| self.shape(alternative, value))
                .collect(),
        )
    }
}

/// What a union says of the issues of each of its alternatives: nothing when one accepted, the issues of the only one that did not abort, and otherwise all of them together.
fn choose(mut results: Vec<Vec<Issue>>) -> Vec<Issue> {
    if results.iter().any(Vec::is_empty) {
        return Vec::new();
    }
    let mut preferred = results
        .iter()
        .enumerate()
        .filter(|(_, issues)| !aborted(issues))
        .map(|(position, _)| position);
    if let (Some(only), None) = (preferred.next(), preferred.next()) {
        return results.swap_remove(only);
    }
    let errors: Vec<Vec<Value>> = results
        .into_iter()
        .map(|issues| issues.into_iter().map(Issue::into_json).collect())
        .collect();
    vec![Issue::new(
        vec![("code", json!("invalid_union")), ("errors", json!(errors))],
        UNION_MESSAGE,
        true,
    )]
}

/// A string the schema trims before it measures it.
fn trimmed_issues(
    value: Option<&Value>,
    most: usize,
    then: impl Fn(&str) -> Option<Issue>,
) -> Vec<Issue> {
    let Some(text) = value.and_then(Value::as_str) else {
        let mut issues = vec![wrong_type("string", value)];
        issues.extend(size_issues(value, Some(1), Some(most)));
        return issues;
    };
    let text = text.trim_matches(is_js_space);
    let mut issues = size_issues(Some(&json!(text)), Some(1), Some(most));
    issues.extend(then(text));
    issues
}

/// A pool's share of a quota window: a number, held to the global configuration's rule for it.
fn percentage_issues(value: Option<&Value>) -> Vec<Issue> {
    let Some(number) = value.and_then(Value::as_f64) else {
        return vec![wrong_type("number", value)];
    };
    if number.fract() == 0.0 && (1.0..=100.0).contains(&number) {
        return Vec::new();
    }
    let mut issue = Issue::custom("is not a whole percentage from 1 to 100");
    issue.order = Order::MessageFirst;
    vec![issue]
}

/// The statusline keys a write through the API may not set, since the extra segment's command runs a program.
fn extra_statusline_issues(value: Option<&Value>) -> Vec<Issue> {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(key, _)| {
            key.strip_prefix(STATUSLINE_EXTRA_GROUP)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
        .map(|(key, _)| {
            Issue::custom(format!(
                "a config write through the API cannot set \"{key}\": the extra segment's command runs a program, so only your own configuration (the global config, a profile you edit yourself, a directory rule or a command-line assignment) may set it"
            ))
            .under(json!(key))
        })
        .collect()
}

/// The rules of an input that relate its members, which run only when nothing about them aborted.
fn rules_between_members(name: &str, value: Option<&Value>) -> Vec<Issue> {
    let Some(value) = value else {
        return Vec::new();
    };
    let mut issues = Vec::new();
    match name {
        "CheckRunInput" | "PoolPickInput" | "LaunchResolveInput" => {
            if value
                .get("path")
                .and_then(Value::as_str)
                // Rooted is what Node's `path.isAbsolute` asks on each platform.
                .is_some_and(|path| !Path::new(path).has_root())
            {
                issues.push(Issue::custom(
                    "path must be absolute: the door cannot resolve a relative path against the caller's working directory",
                ));
            }
        }
        "RcAnswerInput" => {
            let approve = value.get("approve").and_then(Value::as_bool);
            let text = value.get("text").and_then(Value::as_str);
            if approve == Some(true) && text.is_some_and(|text| !text.is_empty()) {
                issues.push(Issue::custom(
                    "an approval carries no text (the protocol's allow result has no message field); text is the denial message",
                ));
            }
            if approve == Some(false) && value.get("choices").is_some() {
                issues.push(Issue::custom(
                    "choices answer a question, so they come with approve: true; a denial dismisses the question",
                ));
            }
        }
        _ => {}
    }
    issues
}
