//! Parsing a configuration document as one of its shapes with the answers the Zod schemas give: the value a document that is accepted comes out as, and the paths a refused one is refused at.
//!
//! An issue carries whether it aborts, as Zod's `continue: false` does, because a union reports the issues of its one option that did not abort and a bare `invalid_union` at its own path when none or several did not. A wrong type or a missing member aborts; a failed check on a value of the right type (a pattern, a lower bound) and an unrecognised key do not.

use serde_json::{Map, Value};

use crate::config_schema::is_pool_name;
use crate::names::{MAX_NAME_BYTES, is_file_name, is_stored_name};
use crate::resolve::conditions::{is_duration, shape_value};
use crate::resolve::flatten::OVERRIDABLE_CATEGORIES;
use crate::sanitise::is_js_space;
use crate::statusline_settings::check_layer_places;

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// One reason a document was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    /// The keys from the document's root down to the member the issue is about; empty for the root itself.
    pub path: Vec<String>,
    /// Whether an enclosing union stops preferring the option this issue came from.
    pub aborts: bool,
}

/// The value a document parses to, or every issue found in it.
pub type Parsed = Result<Value, Vec<Issue>>;

/// A parser of one member of a document.
type Parser = fn(&Value) -> Parsed;

fn aborting() -> Vec<Issue> {
    vec![Issue {
        path: Vec::new(),
        aborts: true,
    }]
}

fn failed_check() -> Vec<Issue> {
    vec![Issue {
        path: Vec::new(),
        aborts: false,
    }]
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

fn text_where(value: &Value, accepts: fn(&str) -> bool) -> Parsed {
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
struct Member {
    name: &'static str,
    required: bool,
    parse: Parser,
}

const fn required(name: &'static str, parse: Parser) -> Member {
    Member {
        name,
        required: true,
        parse,
    }
}

const fn optional(name: &'static str, parse: Parser) -> Member {
    Member {
        name,
        required: false,
        parse,
    }
}

/// An object with these members and no others: an unrecognised key is an issue at the object itself that does not abort.
fn strict_object(value: &Value, members: &[Member]) -> Parsed {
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
            None if member.required => issues.push(Issue {
                path: vec![member.name.to_owned()],
                aborts: true,
            }),
            None => {}
        }
    }
    if object
        .keys()
        .any(|key| members.iter().all(|member| member.name != key))
    {
        issues.push(Issue {
            path: Vec::new(),
            aborts: false,
        });
    }
    if issues.is_empty() {
        Ok(Value::Object(parsed))
    } else {
        Err(issues)
    }
}

/// An object with any keys the key check accepts, every member held to the parser: a key it refuses is an aborting issue at that key.
fn record(value: &Value, key: fn(&str) -> bool, member: Parser) -> Parsed {
    let Some(object) = value.as_object() else {
        return Err(aborting());
    };
    let mut issues = Vec::new();
    let mut parsed = Map::new();
    for (name, found) in object {
        if !key(name) {
            issues.push(Issue {
                path: vec![name.clone()],
                aborts: true,
            });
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
fn union(value: &Value, options: &[&dyn Fn(&Value) -> Parsed]) -> Parsed {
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
    record(value, |key| !key.is_empty(), text)
}

fn when_object(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            optional("newerThan", duration),
            optional("olderThan", duration),
            optional("maxSizeBytes", positive_integer),
            optional("branch", non_empty_text),
            optional("env", env_record),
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
                &[required("value", boolean), required("when", parse_when)],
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
    record(value, is_entry_key, entry_value)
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
            optional("all", boolean),
            optional("runtime", boolean),
            optional("history", boolean),
            optional("knowledge", boolean),
            optional("settings", boolean),
        ],
    )?;
    let Value::Object(given) = members else {
        return Err(aborting());
    };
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
    Ok(Value::Object(expanded))
}

/// The wrong-type issue of a value that must be `null`.
fn null_only(value: &Value) -> Parsed {
    if value.is_null() {
        Ok(Value::Null)
    } else {
        Err(aborting())
    }
}

/// The parser's value or `null`, as a union of the two.
fn nullable(value: &Value, parse: &dyn Fn(&Value) -> Parsed) -> Parsed {
    union(value, &[parse, &null_only])
}

/// A list whose members all parse, with at least `least` of them: too few is a failed check on the list itself.
fn list(value: &Value, least: usize, member: &dyn Fn(&Value) -> Parsed) -> Parsed {
    let Some(items) = value.as_array() else {
        return Err(aborting());
    };
    let mut issues = Vec::new();
    let mut parsed = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match member(item) {
            Ok(value) => parsed.push(value),
            Err(found) => issues.extend(within(&index.to_string(), found)),
        }
    }
    if items.len() < least {
        issues.push(Issue {
            path: Vec::new(),
            aborts: false,
        });
    }
    if issues.is_empty() {
        Ok(Value::Array(parsed))
    } else {
        Err(issues)
    }
}

/// A list of exactly two members that parse: any other length is an issue on the list itself, and the members that are there are still held to the parser.
fn pair(value: &Value, member: &dyn Fn(&Value) -> Parsed) -> Parsed {
    let Some(items) = value.as_array() else {
        return Err(aborting());
    };
    let mut issues = Vec::new();
    let mut parsed = Vec::new();
    for (index, item) in items.iter().take(2).enumerate() {
        match member(item) {
            Ok(value) => parsed.push(value),
            Err(found) => issues.extend(within(&index.to_string(), found)),
        }
    }
    if items.len() != 2 {
        issues.push(Issue {
            path: Vec::new(),
            aborts: true,
        });
    }
    if issues.is_empty() {
        Ok(Value::Array(parsed))
    } else {
        Err(issues)
    }
}

fn one_of(value: &Value, names: &'static [&'static str]) -> Parsed {
    match value.as_str() {
        Some(name) if names.contains(&name) => Ok(value.clone()),
        _ => Err(aborting()),
    }
}

/// A number above zero: a number that is not one is the wrong type, and one at or below zero fails a check.
fn positive_number(value: &Value) -> Parsed {
    match value.as_f64() {
        None => Err(aborting()),
        Some(number) if number > 0.0 => Ok(value.clone()),
        Some(_) => Err(failed_check()),
    }
}

const SELECTION_MODES: &[&str] = &[
    "ordered",
    "most-allowance",
    "soonest-reset",
    "spread",
    "adaptive",
    "lowest-latency",
    "highest-success",
    "cheapest",
];

fn selection_mode(value: &Value) -> Parsed {
    one_of(value, SELECTION_MODES)
}

fn virtual_model(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            required("mode", selection_mode),
            required("members", |value| list(value, 1, &non_empty_text)),
        ],
    )
}

fn model_prices(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            required("input", positive_number),
            required("output", positive_number),
        ],
    )
}

fn family_settings(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            optional("names", |value| list(value, 0, &non_empty_text)),
            optional("mode", selection_mode),
            optional("context", positive_integer),
            optional("vision", boolean),
            optional("tools", boolean),
            optional("thinking", boolean),
        ],
    )
}

fn tier(value: &Value) -> Parsed {
    nullable(value, &non_empty_text)
}

fn models_layer(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            optional("pickerLabelSpaces", boolean),
            optional("virtual", |value| {
                record(
                    value,
                    |key| !key.is_empty(),
                    |member| nullable(member, &virtual_model),
                )
            }),
            optional("tiers", |value| {
                strict_object(
                    value,
                    &[
                        optional("fable", tier),
                        optional("opus", tier),
                        optional("sonnet", tier),
                        optional("haiku", tier),
                    ],
                )
            }),
            optional("prices", |value| {
                record(
                    value,
                    |key| !key.is_empty(),
                    |member| nullable(member, &model_prices),
                )
            }),
            optional("hide", |value| list(value, 0, &non_empty_text)),
            optional("show", |value| list(value, 0, &non_empty_text)),
            optional("same", |value| {
                list(value, 0, &|group| list(group, 2, &non_empty_text))
            }),
            optional("distinct", |value| {
                list(value, 0, &|group| pair(group, &non_empty_text))
            }),
            optional("families", |value| {
                record(
                    value,
                    |key| !key.is_empty(),
                    |member| nullable(member, &family_settings),
                )
            }),
        ],
    )
}

fn is_stored_name_text(name: &str) -> bool {
    !name.is_empty() && name.encode_utf16().count() <= MAX_NAME_BYTES && is_stored_name(name)
}

fn is_file_name_text(name: &str) -> bool {
    !name.is_empty() && is_file_name(name)
}

fn is_identity_selector(selector: &str) -> bool {
    !selector.is_empty()
        && selector
            .strip_prefix("pool:")
            .map_or_else(|| is_file_name(selector), is_pool_name)
}

fn stored_name(value: &Value) -> Parsed {
    text_where(value, is_stored_name_text)
}

fn file_name(value: &Value) -> Parsed {
    text_where(value, is_file_name_text)
}

fn identity_selector(value: &Value) -> Parsed {
    text_where(value, is_identity_selector)
}

fn claude_version(value: &Value) -> Parsed {
    text_where(value, |version| {
        !version.is_empty()
            && version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

fn proxy_bypass(value: &Value) -> Parsed {
    list(value, 0, &|entry| {
        text_where(entry, |host| {
            crate::proxy_bypass::proxy_bypass_syntax_problem(host).is_none()
        })
    })
}

/// The statusline's settings for one layer: each place the layer check found a problem is an issue at that place.
fn statusline_layer(value: &Value) -> Parsed {
    check_layer_places(value).map_err(|places| {
        places
            .into_iter()
            .map(|path| Issue { path, aborts: true })
            .collect()
    })
}

macro_rules! launch_parser {
    ($name:ident, $provider:ident) => {
        fn $name(value: &Value) -> Parsed {
            strict_object(
                value,
                &[
                    optional("skipPermissions", boolean),
                    optional("remoteControl", boolean),
                    optional("provider", $provider),
                    optional("headroom", boolean),
                    optional("trackUsage", boolean),
                    optional("claudeVersion", claude_version),
                    optional("delay", duration),
                    optional("pause", boolean),
                    optional("explain", boolean),
                    optional("proxyBypass", proxy_bypass),
                    optional("statusline", statusline_layer),
                ],
            )
        }
    };
}

launch_parser!(launch_of_stored, stored_name);
launch_parser!(launch_of_file, file_name);

fn category_map_member(value: &Value) -> Parsed {
    parse_category_map(value)
}

fn names_of_stored(value: &Value) -> Parsed {
    list(value, 0, &stored_name)
}

fn names_of_file(value: &Value) -> Parsed {
    list(value, 0, &file_name)
}

/// The members every configuration source shares, with the check each source gives its `extends` and `launch`.
fn source_members(extends: Parser, launch: Parser, describes: bool) -> Vec<Member> {
    let mut members = vec![optional("$schema", text)];
    if describes {
        members.push(optional("description", text));
    }
    members.extend([
        optional("extends", extends),
        optional("categories", category_map_member),
        optional("entries", parse_entries),
        optional("launch", launch),
        optional("models", models_layer),
    ]);
    members
}

/// A configuration profile.
///
/// # Errors
///
/// The issues found in the value, as the `ConfigProfileSchema` schema reports them.
pub fn parse_config_profile(value: &Value) -> Parsed {
    strict_object(
        value,
        &source_members(names_of_stored, launch_of_stored, true),
    )
}

fn directory_rule(value: &Value) -> Parsed {
    let mut members = source_members(names_of_stored, launch_of_stored, false);
    members.extend([
        required("path", non_empty_text),
        optional("configProfile", stored_name),
        optional("identity", identity_selector),
        optional("when", parse_when),
    ]);
    strict_object(value, &members)
}

/// The directory rules file.
///
/// # Errors
///
/// The issues found in the value, as the `DirectoryRulesSchema` schema reports them.
pub fn parse_directory_rules(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            optional("$schema", text),
            required("rules", |value| list(value, 0, &directory_rule)),
        ],
    )
}

/// A project's portable configuration file: a profile that names files and not stored names, and cannot set the statusline's extra command, which runs a program and so only one's own files may set.
///
/// # Errors
///
/// The issues found in the value, as the `PortableConfigSchema` schema reports them.
pub fn parse_portable_config(value: &Value) -> Parsed {
    let mut members = source_members(names_of_file, launch_of_file, false);
    members.extend([
        optional("configProfile", file_name),
        optional("identity", identity_selector),
        optional("when", parse_when),
    ]);
    let parsed = strict_object(value, &members);
    let runs_a_program = value
        .get("launch")
        .and_then(|launch| launch.get("statusline"))
        .and_then(|statusline| statusline.get("extra"))
        .is_some();
    match parsed {
        Ok(_) if runs_a_program => Err(vec![extra_command_issue()]),
        Err(mut issues) if runs_a_program && issues.iter().all(|issue| !issue.aborts) => {
            issues.push(extra_command_issue());
            Err(issues)
        }
        other => other,
    }
}

fn extra_command_issue() -> Issue {
    Issue {
        path: ["launch", "statusline", "extra"]
            .map(str::to_owned)
            .to_vec(),
        aborts: false,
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
