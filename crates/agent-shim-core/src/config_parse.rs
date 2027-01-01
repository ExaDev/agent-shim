//! Parsing a configuration document as one of its shapes with the answers the Zod schemas give: the value a document that is accepted comes out as, and the paths a refused one is refused at.
//!
//! An issue carries whether it aborts, as Zod's `continue: false` does, because a union reports the issues of its one option that did not abort and a bare `invalid_union` at its own path when none or several did not. A wrong type or a missing member aborts; a failed check on a value of the right type (a pattern, a lower bound) and an unrecognised key do not.

use std::ops::Range;

use serde_json::{Map, Value};

use crate::config_schema::TimeZoneCheck;
use crate::resolve::conditions::{is_duration, shape_value};
use crate::resolve::flatten::OVERRIDABLE_CATEGORIES;
use crate::sanitise::is_js_space;

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// What an issue is about, for a caller that treats one kind of problem differently from the rest: the validator's own kind, so an unknown key is told apart from every other refusal without matching on a message.
pub use trilean_json_shape::IssueKind;

/// One reason a document was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    /// The keys from the document's root down to the member the issue is about; empty for the root itself.
    pub path: Vec<String>,
    /// Whether an enclosing union stops preferring the option this issue came from.
    pub aborts: bool,
    /// What is wrong at the place, in words for a person.
    pub message: String,
    /// What kind of problem it is, which a program reads where the message is for a person.
    pub kind: IssueKind,
}

impl Issue {
    /// An issue of the general kind at `path`.
    #[must_use]
    pub fn new(path: Vec<String>, aborts: bool, message: impl Into<String>) -> Self {
        Issue {
            path,
            aborts,
            message: message.into(),
            kind: IssueKind::Other,
        }
    }
}

/// The value a document parses to, or every issue found in it.
pub type Parsed = Result<Value, Vec<Issue>>;

/// A parser of one member of a document.
type Parser<'a> = &'a dyn Fn(&Value) -> Parsed;

fn aborting() -> Vec<Issue> {
    vec![Issue::new(
        Vec::new(),
        true,
        "is not a value of the kind expected",
    )]
}

fn failed_check() -> Vec<Issue> {
    vec![Issue::new(Vec::new(), false, "fails a check of the schema")]
}

/// The issues of a member, with the member's key put in front of each path.
fn within(key: &str, issues: Vec<Issue>) -> impl Iterator<Item = Issue> + '_ {
    issues.into_iter().map(move |mut issue| {
        issue.path.insert(0, key.to_owned());
        issue
    })
}

fn boolean(value: &Value) -> Parsed {
    if value.is_boolean() {
        Ok(value.clone())
    } else {
        Err(aborting())
    }
}

fn text_where(value: &Value, accepts: impl Fn(&str) -> bool) -> Parsed {
    match value.as_str() {
        None => Err(aborting()),
        Some(text) if accepts(text) => Ok(value.clone()),
        Some(_) => Err(failed_check()),
    }
}

fn text(value: &Value) -> Parsed {
    text_where(value, |_| true)
}

fn non_empty_text(value: &Value) -> Parsed {
    text_where(value, |text| !text.is_empty())
}

fn duration(value: &Value) -> Parsed {
    text_where(value, is_duration)
}

/// A whole number within the range a double holds exactly, above zero: a number that is not whole, or out of range, is the wrong type, and one at or below zero fails a check.
fn positive_integer(value: &Value) -> Parsed {
    let Some(number) = value.as_f64() else {
        return Err(aborting());
    };
    if number.fract() != 0.0 || number.abs() > MAX_SAFE_INTEGER {
        Err(aborting())
    } else if number > 0.0 {
        Ok(value.clone())
    } else {
        Err(failed_check())
    }
}

/// One member of an object shape.
struct Member<'a> {
    name: &'static str,
    required: bool,
    parse: Parser<'a>,
}

const fn required<'a>(name: &'static str, parse: Parser<'a>) -> Member<'a> {
    Member {
        name,
        required: true,
        parse,
    }
}

const fn optional<'a>(name: &'static str, parse: Parser<'a>) -> Member<'a> {
    Member {
        name,
        required: false,
        parse,
    }
}

/// An object with these members and no others: an unrecognised key is an issue at the object itself that does not abort.
fn strict_object(value: &Value, members: &[Member<'_>]) -> Parsed {
    let Some(object) = value.as_object() else {
        return Err(aborting());
    };
    let mut issues = Vec::new();
    let mut parsed = Map::new();
    for member in members {
        match object.get(member.name) {
            Some(found) => match (member.parse)(found) {
                Ok(value) => {
                    parsed.insert(member.name.to_owned(), value);
                }
                Err(found) => issues.extend(within(member.name, found)),
            },
            None if member.required => issues.push(Issue::new(
                vec![member.name.to_owned()],
                true,
                "is required",
            )),
            None => {}
        }
    }
    if object
        .keys()
        .any(|key| members.iter().all(|member| member.name != key))
    {
        issues.push(Issue::new(
            Vec::new(),
            false,
            "has a key the schema does not know",
        ));
    }
    if issues.is_empty() {
        Ok(Value::Object(parsed))
    } else {
        Err(issues)
    }
}

/// An object with any keys the key check accepts, every member held to the parser: a key it refuses is an aborting issue at that key.
fn record(value: &Value, key: impl Fn(&str) -> bool, member: Parser<'_>) -> Parsed {
    let Some(object) = value.as_object() else {
        return Err(aborting());
    };
    let mut issues = Vec::new();
    let mut parsed = Map::new();
    for (name, found) in object {
        if !key(name) {
            issues.push(Issue::new(
                vec![name.clone()],
                true,
                "is not an allowed key",
            ));
            continue;
        }
        match member(found) {
            Ok(value) => {
                parsed.insert(name.clone(), value);
            }
            Err(found) => issues.extend(within(name, found)),
        }
    }
    if issues.is_empty() {
        Ok(Value::Object(parsed))
    } else {
        Err(issues)
    }
}

/// The first option that accepts the value; failing that, the issues of the one option that did not abort, and an aborting issue at the union itself when there is no such option or more than one.
fn union(value: &Value, options: &[Parser<'_>]) -> Parsed {
    let mut open = Vec::new();
    for option in options {
        match option(value) {
            Ok(parsed) => return Ok(parsed),
            Err(issues) if issues.iter().all(|issue| !issue.aborts) => open.push(issues),
            Err(_) => {}
        }
    }
    match <[Vec<Issue>; 1]>::try_from(open) {
        Ok([issues]) => Err(issues),
        Err(_) => Err(aborting()),
    }
}

/// The key of an entries object: one of the categories, a slash, and a path that does not start with a slash and has no white space at either end or a line break within it.
#[must_use]
pub fn is_entry_key(key: &str) -> bool {
    let Some(rest) = ["secret", "runtime", "history", "knowledge", "settings"]
        .iter()
        .find_map(|category| {
            key.strip_prefix(category)
                .and_then(|after| after.strip_prefix('/'))
        })
    else {
        return false;
    };
    let (Some(first), Some(last)) = (rest.chars().next(), rest.chars().next_back()) else {
        return false;
    };
    first != '/'
        && !is_js_space(first)
        && !is_js_space(last)
        && !rest
            .chars()
            .any(|character| matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
}

fn env_record(value: &Value) -> Parsed {
    record(value, |key| !key.is_empty(), &text)
}

fn when_object(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            optional("newerThan", &duration),
            optional("olderThan", &duration),
            optional("maxSizeBytes", &positive_integer),
            optional("branch", &non_empty_text),
            optional("env", &env_record),
        ],
    )
}

/// A trilean predicate tree, as the value the tree's schema reads it as.
fn predicate_tree(value: &Value) -> Parsed {
    if value.get("kind").is_none() {
        return Err(aborting());
    }
    match trilean_eval::schemas::read("PredicateNodeSchema", &shape_value(value)) {
        Some(Ok(read)) => serde_json::to_string(&read)
            .ok()
            .and_then(|written| serde_json::from_str(&written).ok())
            .ok_or_else(aborting),
        _ => Err(aborting()),
    }
}

/// A `when`: the object form with its five optional fields, or a predicate tree.
///
/// # Errors
///
/// The issues found in the value, as the `WhenSchema` schema reports them.
pub fn parse_when(value: &Value) -> Parsed {
    union(value, &[&when_object, &predicate_tree])
}

fn entry_value(value: &Value) -> Parsed {
    union(
        value,
        &[&boolean, &|value| {
            strict_object(
                value,
                &[required("value", &boolean), required("when", &parse_when)],
            )
        }],
    )
}

/// An entries object: each key one the rules read, each value a flag or a flag with a condition.
///
/// # Errors
///
/// The issues found in the value, as the `EntriesSchema` schema reports them.
pub fn parse_entries(value: &Value) -> Parsed {
    record(value, is_entry_key, &entry_value)
}

/// A category map as the files write it, with `all` expanded: `all: true` opens every category but the runtime ones, `all: false` closes every one, and a category named beside it keeps its own flag.
///
/// # Errors
///
/// The issues found in the value, as the `CategoryMapSchema` schema reports them.
pub fn parse_category_map(value: &Value) -> Parsed {
    let members = strict_object(
        value,
        &[
            optional("all", &boolean),
            optional("runtime", &boolean),
            optional("history", &boolean),
            optional("knowledge", &boolean),
            optional("settings", &boolean),
        ],
    )?;
    let Value::Object(given) = members else {
        return Err(aborting());
    };
    Ok(expand_categories(&given))
}

/// The category toggles of a document that was accepted, with `all` expanded: `all: true` opens every category but the runtime ones, `all: false` closes every one, and a category named beside it keeps its own flag.
pub(crate) fn expand_categories(given: &Map<String, Value>) -> Value {
    let mut expanded = Map::new();
    if let Some(all) = given.get("all").and_then(Value::as_bool) {
        for category in OVERRIDABLE_CATEGORIES {
            if !all || category != "runtime" {
                expanded.insert(category.to_owned(), Value::Bool(all));
            }
        }
    }
    for (name, flag) in given.iter().filter(|(name, _)| name.as_str() != "all") {
        expanded.insert(name.clone(), flag.clone());
    }
    Value::Object(expanded)
}

/// A configuration profile.
///
/// # Errors
///
/// The issues found in the value, as the `ConfigProfileSchema` schema reports them.
pub fn parse_config_profile(value: &Value) -> Parsed {
    crate::config_shapes::config_profile_result(value)
}

/// The directory rules file.
///
/// # Errors
///
/// The issues found in the value, as the `DirectoryRulesSchema` schema reports them.
pub fn parse_directory_rules(value: &Value) -> Parsed {
    crate::config_shapes::directory_rules_result(value)
}

/// A project's portable configuration file: a profile that names files and not stored names, and cannot set the statusline's extra command, which runs a program and so only one's own files may set.
///
/// # Errors
///
/// The issues found in the value, as the `PortableConfigSchema` schema reports them.
pub fn parse_portable_config(value: &Value) -> Parsed {
    crate::config_shapes::portable_config_result(value)
}

/// An identity's own `identity.json`, with `allowAmbientCredential` defaulted to false as the schema does.
///
/// # Errors
///
/// The issues found in the value, as the `IdentitySchema` schema reports them.
pub fn parse_identity(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> Parsed {
    crate::config_shapes::identity_result(value, is_time_zone)
}

/// The global configuration file.
///
/// # Errors
///
/// The issues found in the value, as the `GlobalConfigSchema` schema reports them.
pub fn parse_global_config(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> Parsed {
    crate::config_shapes::global_config_result(value, is_time_zone)
}

/// What the host's URL parser reports of a text it accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedUrl {
    /// The scheme in lower case, without the colon (`https`).
    pub scheme: String,
    /// The port as `URL.port` gives it: empty for the scheme's default port, else the digits.
    pub port: String,
    /// The URL written out as the parser normalises it, its userinfo, query and fragment included.
    pub href: String,
    /// Where the host and the port are in `href`.
    pub host: Range<usize>,
    /// Where the path is in `href`.
    pub path: Range<usize>,
}

/// The host's URL parser: the parts of a text that parses as a URL, and nothing for one that does not. The URL constructor of JavaScript is the reference, so the wasm build asks the host's own, and the native build the `url` crate, which the corpus holds to it.
pub type UrlParser<'a> = &'a dyn Fn(&str) -> Option<ParsedUrl>;

/// A URL split as its text writes it, for the tests of this crate, which has no URL parser of its own.
#[cfg(test)]
pub(crate) fn split_url(text: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = text.split_once("://")?;
    if rest.chars().any(char::is_whitespace) {
        return None;
    }
    let end_of = |from: usize, ends: &[char]| {
        let found = text[from..].find(ends);
        found.map_or(text.len(), |at| from + at)
    };
    let authority = scheme.len() + 3;
    let path = end_of(authority, &['/', '?', '#']);
    let userinfo = text[authority..path].rfind('@').map_or(0, |at| at + 1);
    let host = authority + userinfo..path;
    let port = text[host.clone()]
        .rsplit_once(':')
        .map_or("", |(_, port)| port);
    (!host.is_empty()).then(|| ParsedUrl {
        scheme: scheme.to_ascii_lowercase(),
        port: port.to_owned(),
        href: text.to_owned(),
        host,
        path: path..end_of(path, &['?', '#']),
    })
}

/// A provider: the shape its `kind` names, an http provider when it names none.
///
/// # Errors
///
/// The issues found in the value, as the `ProviderSchema` schema reports them.
pub fn parse_provider(value: &Value, parse_url: UrlParser<'_>) -> Parsed {
    crate::config_shapes::provider_result(value, parse_url)
}

/// Validates a single credential source object against `CredentialSourceSchema`.
///
/// # Errors
///
/// Returns schema validation issues when `value` is not a valid credential source.
pub fn parse_credential_source(value: &Value) -> Parsed {
    crate::config_shapes::credential_source_result(value)
}

/// Whether `text` satisfies `IdentityLabel`'s single-line non-whitespace-bounded rule.
#[must_use]
pub fn is_valid_identity_label(text: &str) -> bool {
    crate::config_shapes::is_valid_identity_label(text)
}

/// A parse as a consumer of the schemas reads it: `{ok: true, data}`, or `{ok: false, issues}` with every issue found, in the order the validator found them, each its path as a list of keys, its message and its kind (`unexpectedProperty` for a key a closed object declares no field for, `other` for the rest).
#[must_use]
pub fn parse_issues_json(parsed: Parsed) -> Value {
    match parsed {
        Ok(data) => serde_json::json!({ "ok": true, "data": data }),
        Err(issues) => {
            let issues: Vec<Value> = issues
                .into_iter()
                .map(|issue| {
                    serde_json::json!({
                        "path": issue.path,
                        "message": issue.message,
                        "kind": match issue.kind {
                            IssueKind::UnexpectedProperty => "unexpectedProperty",
                            _ => "other",
                        },
                    })
                })
                .collect();
            serde_json::json!({ "ok": false, "issues": issues })
        }
    }
}

/// A parse as the corpus records it: `{ok: true, data}`, or `{ok: false, paths}` with each distinct path once, its keys joined by dots, in the order of UTF-16 code units.
#[must_use]
pub fn parse_result_json(parsed: Parsed) -> Value {
    match parsed {
        Ok(data) => serde_json::json!({ "ok": true, "data": data }),
        Err(issues) => {
            let mut paths: Vec<String> = issues.iter().map(|issue| issue.path.join(".")).collect();
            paths.sort_by_key(|path| path.encode_utf16().collect::<Vec<u16>>());
            paths.dedup();
            serde_json::json!({ "ok": false, "paths": paths })
        }
    }
}
