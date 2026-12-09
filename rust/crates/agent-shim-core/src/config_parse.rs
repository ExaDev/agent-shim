//! Parsing a configuration document as one of its shapes with the answers the Zod schemas give: the value a document that is accepted comes out as, and the paths a refused one is refused at.
//!
//! An issue carries whether it aborts, as Zod's `continue: false` does, because a union reports the issues of its one option that did not abort and a bare `invalid_union` at its own path when none or several did not. A wrong type or a missing member aborts; a failed check on a value of the right type (a pattern, a lower bound) and an unrecognised key do not.

use serde_json::{Map, Value};

use crate::config_schema::{TimeZoneCheck, is_pool_name};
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
type Parser<'a> = &'a dyn Fn(&Value) -> Parsed;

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
fn record(value: &Value, key: impl Fn(&str) -> bool, member: Parser<'_>) -> Parsed {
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
            required("mode", &selection_mode),
            required("members", &|value| list(value, 1, &non_empty_text)),
        ],
    )
}

fn model_prices(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            required("input", &positive_number),
            required("output", &positive_number),
        ],
    )
}

fn family_settings(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            optional("names", &|value| list(value, 0, &non_empty_text)),
            optional("mode", &selection_mode),
            optional("context", &positive_integer),
            optional("vision", &boolean),
            optional("tools", &boolean),
            optional("thinking", &boolean),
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
            optional("pickerLabelSpaces", &boolean),
            optional("virtual", &|value| {
                record(value, |key| !key.is_empty(), &|member| {
                    nullable(member, &virtual_model)
                })
            }),
            optional("tiers", &|value| {
                strict_object(
                    value,
                    &[
                        optional("fable", &tier),
                        optional("opus", &tier),
                        optional("sonnet", &tier),
                        optional("haiku", &tier),
                    ],
                )
            }),
            optional("prices", &|value| {
                record(value, |key| !key.is_empty(), &|member| {
                    nullable(member, &model_prices)
                })
            }),
            optional("hide", &|value| list(value, 0, &non_empty_text)),
            optional("show", &|value| list(value, 0, &non_empty_text)),
            optional("same", &|value| {
                list(value, 0, &|group| list(group, 2, &non_empty_text))
            }),
            optional("distinct", &|value| {
                list(value, 0, &|group| pair(group, &non_empty_text))
            }),
            optional("families", &|value| {
                record(value, |key| !key.is_empty(), &|member| {
                    nullable(member, &family_settings)
                })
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
                    optional("skipPermissions", &boolean),
                    optional("remoteControl", &boolean),
                    optional("provider", &$provider),
                    optional("headroom", &boolean),
                    optional("trackUsage", &boolean),
                    optional("claudeVersion", &claude_version),
                    optional("delay", &duration),
                    optional("pause", &boolean),
                    optional("explain", &boolean),
                    optional("proxyBypass", &proxy_bypass),
                    optional("statusline", &statusline_layer),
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
fn source_members<'a>(extends: Parser<'a>, launch: Parser<'a>, describes: bool) -> Vec<Member<'a>> {
    let mut members = vec![optional("$schema", &text)];
    if describes {
        members.push(optional("description", &text));
    }
    members.extend([
        optional("extends", extends),
        optional("categories", &category_map_member),
        optional("entries", &parse_entries),
        optional("launch", launch),
        optional("models", &models_layer),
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
        &source_members(&names_of_stored, &launch_of_stored, true),
    )
}

fn directory_rule(value: &Value) -> Parsed {
    let mut members = source_members(&names_of_stored, &launch_of_stored, false);
    members.extend([
        required("path", &non_empty_text),
        optional("configProfile", &stored_name),
        optional("identity", &identity_selector),
        optional("when", &parse_when),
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
            optional("$schema", &text),
            required("rules", &|value| list(value, 0, &directory_rule)),
        ],
    )
}

/// A project's portable configuration file: a profile that names files and not stored names, and cannot set the statusline's extra command, which runs a program and so only one's own files may set.
///
/// # Errors
///
/// The issues found in the value, as the `PortableConfigSchema` schema reports them.
pub fn parse_portable_config(value: &Value) -> Parsed {
    let mut members = source_members(&names_of_file, &launch_of_file, false);
    members.extend([
        optional("configProfile", &file_name),
        optional("identity", &identity_selector),
        optional("when", &parse_when),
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

/// A list with at least `least` members, each parsed, in which no member repeats: a repeat is a failed check on the list, run only when no member was refused.
fn distinct_list(value: &Value, least: usize, member: Parser<'_>) -> Parsed {
    let parsed = list(value, least, member);
    let Some(items) = value.as_array() else {
        return parsed;
    };
    let repeats = items
        .iter()
        .enumerate()
        .any(|(at, item)| items[..at].contains(item));
    match parsed {
        Ok(_) if !repeats => parsed,
        Ok(_) => Err(failed_check()),
        Err(mut issues) if repeats && issues.iter().all(|issue| !issue.aborts) => {
            issues.push(Issue {
                path: Vec::new(),
                aborts: false,
            });
            Err(issues)
        }
        Err(_) => parsed,
    }
}

const WEEKDAYS: &[&str] = &["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

fn weekday(value: &Value) -> Parsed {
    one_of(value, WEEKDAYS)
}

/// A 24-hour time written `HH:MM`.
fn is_time_of_day(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 5
        && bytes[2] == b':'
        && matches!(bytes[0], b'0' | b'1' | b'2')
        && bytes[1].is_ascii_digit()
        && (bytes[0] != b'2' || bytes[1] <= b'3')
        && (b'0'..=b'5').contains(&bytes[3])
        && bytes[4].is_ascii_digit()
}

fn anchor(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> Parsed {
    strict_object(
        value,
        &[
            required("days", &|days| distinct_list(days, 1, &weekday)),
            required("time", &|time| text_where(time, is_time_of_day)),
            optional("timeZone", &|zone| text_where(zone, is_time_zone)),
        ],
    )
}

fn anchors(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> Parsed {
    list(value, 1, &|entry| anchor(entry, is_time_zone))
}

fn interactive(value: &Value) -> Parsed {
    boolean(value)
}

/// The members a source that runs a command shares.
fn command_options<'a>() -> [Member<'a>; 2] {
    [
        optional("interactive", &interactive),
        optional("timeoutMs", &positive_integer),
    ]
}

/// The program, which is named, and its arguments, which may be none.
fn argv(value: &Value) -> Parsed {
    let Some(parts) = value.as_array() else {
        return Err(aborting());
    };
    let mut issues = Vec::new();
    let mut parsed = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let member = if index == 0 {
            non_empty_text(part)
        } else {
            text(part)
        };
        match member {
            Ok(value) => parsed.push(value),
            Err(found) => issues.extend(within(&index.to_string(), found)),
        }
    }
    if parts.is_empty() {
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

fn credential_file(value: &Value) -> Parsed {
    text_where(value, |path| {
        !path.is_empty() && (path.starts_with("~/") || path.starts_with('/'))
    })
}

/// The member that names a source that runs a command, with the options such a source shares.
fn with_options(own: Member<'_>) -> Vec<Member<'_>> {
    let mut members = vec![own];
    members.extend(command_options());
    members
}

fn credential_source(value: &Value) -> Parsed {
    union(
        value,
        &[
            &|value| strict_object(value, &[required("env", &non_empty_text)]),
            &|value| strict_object(value, &[required("file", &credential_file)]),
            &|value| strict_object(value, &with_options(required("command", &argv))),
            &|value| {
                strict_object(
                    value,
                    &with_options(required("op", &|reference| {
                        text_where(reference, |text| text.starts_with("op://"))
                    })),
                )
            },
            &|value| {
                strict_object(
                    value,
                    &with_options(required("keychain", &|keychain| {
                        strict_object(
                            keychain,
                            &[
                                required("service", &non_empty_text),
                                optional("account", &non_empty_text),
                            ],
                        )
                    })),
                )
            },
            &|value| strict_object(value, &[required("literal", &non_empty_text)]),
        ],
    )
}

fn credential_ttl(value: &Value) -> Parsed {
    text_where(value, |text| {
        let digits = text.len().saturating_sub(1);
        text.len() >= 2
            && text.as_bytes()[..digits].iter().all(u8::is_ascii_digit)
            && !text.starts_with('0')
            && "smhd".contains(&text[digits..])
    })
}

/// The credential block, with the targets the owner of the credential may name.
fn credential_with(value: &Value, targets: &'static [&'static str]) -> Parsed {
    strict_object(
        value,
        &[
            required("sources", &|sources| list(sources, 1, &credential_source)),
            optional("target", &|target| one_of(target, targets)),
            optional("cache", &|cache| {
                strict_object(
                    cache,
                    &[
                        optional("ttl", &credential_ttl),
                        optional("store", &|store| one_of(store, &["keychain", "file"])),
                    ],
                )
            }),
        ],
    )
}

fn credential(value: &Value) -> Parsed {
    credential_with(value, &["bearer", "apiKey", "oauthToken"])
}

fn identity_label(value: &Value) -> Parsed {
    text_where(value, |label| {
        !label.is_empty()
            && label.encode_utf16().count() <= MAX_NAME_BYTES
            && label == label.trim_matches(is_js_space)
            && !label.chars().any(|character| {
                character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
            })
    })
}

fn grant_sessions(value: &Value) -> Parsed {
    union(
        value,
        &[&|value| one_of(value, &["all"]), &|value| {
            list(value, 1, &non_empty_text)
        }],
    )
}

fn identity_grant(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            required("to", &file_name),
            required("features", &|features| {
                list(features, 1, &|feature| {
                    one_of(
                        feature,
                        &["remote-control", "artifacts", "connectors", "server-tools"],
                    )
                })
            }),
            optional("sessions", &grant_sessions),
        ],
    )
}

/// An object that may hold any of the named keys, each parsed, and no others: a key it does not name is one issue on the object itself.
fn partial_record(value: &Value, keys: &[&str], member: Parser<'_>) -> Parsed {
    let Some(object) = value.as_object() else {
        return Err(aborting());
    };
    let mut issues = Vec::new();
    let mut parsed = Map::new();
    for (name, found) in object {
        if !keys.contains(&name.as_str()) {
            continue;
        }
        match member(found) {
            Ok(value) => {
                parsed.insert(name.clone(), value);
            }
            Err(found) => issues.extend(within(name, found)),
        }
    }
    if object.keys().any(|name| !keys.contains(&name.as_str())) {
        issues.extend(failed_check());
    }
    if issues.is_empty() {
        Ok(Value::Object(parsed))
    } else {
        Err(issues)
    }
}

fn tool_logins(value: &Value) -> Parsed {
    partial_record(
        value,
        &[
            "design",
            "claude-test",
            "pages",
            "triggers",
            "web-search",
            "web-fetch",
        ],
        &file_name,
    )
}

/// An identity's own `identity.json`, with `allowAmbientCredential` defaulted to false as the schema does.
///
/// # Errors
///
/// The issues found in the value, as the `IdentitySchema` schema reports them.
pub fn parse_identity(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> Parsed {
    let parsed = strict_object(
        value,
        &[
            optional("agent", &|agent| one_of(agent, &["claude", "codex"])),
            optional("$schema", &text),
            required("name", &file_name),
            optional("label", &identity_label),
            optional("defaultConfigProfile", &stored_name),
            optional("provider", &stored_name),
            optional("allowAmbientCredential", &boolean),
            optional("credential", &credential),
            optional("grants", &|grants| list(grants, 1, &identity_grant)),
            optional("toolLogins", &tool_logins),
            optional("anchors", &|entries| anchors(entries, is_time_zone)),
        ],
    )?;
    let Value::Object(mut identity) = parsed else {
        return Err(aborting());
    };
    identity
        .entry("allowAmbientCredential")
        .or_insert(Value::Bool(false));
    Ok(Value::Object(identity))
}

/// The parse of a value, then the rules the schema adds beside its shape: they run only when the shape was not refused outright, as a Zod check does, and each rule that is broken is an issue of its own that does not abort.
fn refine(parsed: Parsed, broken: impl FnOnce() -> Vec<Vec<&'static str>>) -> Parsed {
    let rule_issues = |found: Vec<Vec<&'static str>>| -> Vec<Issue> {
        found
            .into_iter()
            .map(|path| Issue {
                path: path.into_iter().map(str::to_owned).collect(),
                aborts: false,
            })
            .collect()
    };
    match parsed {
        Ok(value) => {
            let found = rule_issues(broken());
            if found.is_empty() {
                Ok(value)
            } else {
                Err(found)
            }
        }
        Err(mut issues) if issues.iter().all(|issue| !issue.aborts) => {
            issues.extend(rule_issues(broken()));
            Err(issues)
        }
        other => other,
    }
}

/// Whether the member of the object is the boolean `true`.
fn is_on(value: &Value, name: &str) -> bool {
    value.get(name).and_then(Value::as_bool) == Some(true)
}

fn pool_member(value: &Value) -> Parsed {
    union(
        value,
        &[&identity_selector, &|value| {
            strict_object(
                value,
                &[
                    required("identity", &identity_selector),
                    required("when", &parse_when),
                ],
            )
        }],
    )
}

fn pool_identities(value: &Value) -> Parsed {
    let parsed = list(value, 1, &pool_member);
    let names: Vec<&str> = value
        .as_array()
        .map(|members| {
            members
                .iter()
                .filter_map(|entry| {
                    entry
                        .as_str()
                        .or_else(|| entry.get("identity").and_then(Value::as_str))
                })
                .collect()
        })
        .unwrap_or_default();
    let repeats = names
        .iter()
        .enumerate()
        .any(|(at, name)| names[..at].contains(name));
    match parsed {
        Ok(_) if repeats => Err(failed_check()),
        Err(mut issues) if repeats && issues.iter().all(|issue| !issue.aborts) => {
            issues.extend(failed_check());
            Err(issues)
        }
        other => other,
    }
}

fn whole_percent(value: &Value) -> Parsed {
    match positive_integer(value) {
        Ok(_) if value.as_f64().is_some_and(|number| number <= 100.0) => Ok(value.clone()),
        Ok(_) => Err(failed_check()),
        other => other,
    }
}

fn pool(value: &Value) -> Parsed {
    let parsed = strict_object(
        value,
        &[
            required("identities", &pool_identities),
            optional("preference", &|preference| {
                one_of(preference, &["score", "listed"])
            }),
            optional("resumeOnLimit", &boolean),
            optional("compactBeforeLimit", &boolean),
            optional("compactAtUtilisation", &whole_percent),
        ],
    );
    refine(parsed, || {
        let mut broken = Vec::new();
        if is_on(value, "compactBeforeLimit") && !is_on(value, "resumeOnLimit") {
            broken.push(vec!["compactBeforeLimit"]);
        }
        if value.get("compactAtUtilisation").is_some() && !is_on(value, "compactBeforeLimit") {
            broken.push(vec!["compactAtUtilisation"]);
        }
        broken
    })
}

fn duration_text(value: &Value) -> Parsed {
    duration(value)
}

fn job(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> Parsed {
    strict_object(
        value,
        &[
            required("target", &|target| {
                union(
                    target,
                    &[
                        &|target| {
                            strict_object(target, &[required("identity", &identity_selector)])
                        },
                        &|target| {
                            strict_object(
                                target,
                                &[required("pool", &|name| text_where(name, is_pool_name))],
                            )
                        },
                    ],
                )
            }),
            required("trigger", &|trigger| {
                union(
                    trigger,
                    &[
                        &|trigger| {
                            strict_object(
                                trigger,
                                &[required("at", &|at| anchors(at, is_time_zone))],
                            )
                        },
                        &|trigger| {
                            strict_object(
                                trigger,
                                &[
                                    required("beforeReset", &|window| {
                                        one_of(window, &["fiveHour", "sevenDay"])
                                    }),
                                    required("lead", &duration_text),
                                ],
                            )
                        },
                    ],
                )
            }),
            required("prompt", &non_empty_text),
            required("cwd", &non_empty_text),
            required("timeout", &duration_text),
            optional("model", &non_empty_text),
            optional("allowedTools", &|tools| list(tools, 1, &non_empty_text)),
        ],
    )
}

/// The ratio of the original size a compression aims for: above zero and at most one.
fn target_ratio(value: &Value) -> Parsed {
    match value.as_f64() {
        None => Err(aborting()),
        Some(ratio) if ratio > 0.0 && ratio <= 1.0 => Ok(value.clone()),
        Some(_) => Err(failed_check()),
    }
}

fn headroom_global(value: &Value) -> Parsed {
    let parsed = strict_object(
        value,
        &[
            optional("source", &non_empty_text),
            optional("idleShutdownMinutes", &positive_integer),
            optional("mode", &|mode| one_of(mode, &["cache", "token"])),
            optional("targetRatio", &target_ratio),
            optional("ccr", &|mode| {
                one_of(mode, &["default", "lossless", "none"])
            }),
            optional("rolloutChannel", &|channel| {
                one_of(channel, &["beta", "canary", "dev"])
            }),
            optional("interceptToolResults", &boolean),
            optional("readMaturation", &boolean),
        ],
    );
    refine(parsed, || {
        let channel = value
            .get("rolloutChannel")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut broken = Vec::new();
        if is_on(value, "interceptToolResults") && !["canary", "dev"].contains(&channel) {
            broken.push(vec!["interceptToolResults"]);
        }
        if is_on(value, "readMaturation") && !["beta", "dev"].contains(&channel) {
            broken.push(vec!["readMaturation"]);
        }
        broken
    })
}

fn models_config(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            optional("pickerLabelSpaces", &boolean),
            optional("virtual", &|value| {
                record(value, |key| !key.is_empty(), &virtual_model)
            }),
            optional("tiers", &|value| {
                strict_object(
                    value,
                    &[
                        optional("fable", &non_empty_text),
                        optional("opus", &non_empty_text),
                        optional("sonnet", &non_empty_text),
                        optional("haiku", &non_empty_text),
                    ],
                )
            }),
            optional("prices", &|value| {
                record(value, |key| !key.is_empty(), &model_prices)
            }),
            optional("hide", &|value| list(value, 0, &non_empty_text)),
            optional("show", &|value| list(value, 0, &non_empty_text)),
            optional("same", &|value| {
                list(value, 0, &|group| list(group, 2, &non_empty_text))
            }),
            optional("distinct", &|value| {
                list(value, 0, &|group| pair(group, &non_empty_text))
            }),
            optional("families", &|value| {
                record(value, |key| !key.is_empty(), &family_settings)
            }),
        ],
    )
}

/// The global configuration file.
///
/// # Errors
///
/// The issues found in the value, as the `GlobalConfigSchema` schema reports them.
pub fn parse_global_config(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> Parsed {
    strict_object(
        value,
        &[
            optional("$schema", &text),
            optional("defaultConfigProfile", &stored_name),
            optional("walkUpLimit", &non_empty_text),
            optional("categories", &category_map_member),
            optional("entries", &parse_entries),
            optional("launch", &launch_of_stored),
            optional("headroom", &headroom_global),
            optional("frontdoor", &|value| {
                strict_object(value, &[optional("idleShutdownMinutes", &positive_integer)])
            }),
            optional("update", &|value| {
                strict_object(
                    value,
                    &[optional("mode", &|mode| {
                        one_of(mode, &["off", "notify", "auto"])
                    })],
                )
            }),
            optional("pools", &|value| record(value, is_pool_name, &pool)),
            optional("models", &models_config),
            optional("jobs", &|value| {
                record(value, is_pool_name, &|entry| job(entry, is_time_zone))
            }),
        ],
    )
}

const CLAUDE_TIERS: &[&str] = &["fable", "opus", "sonnet", "haiku"];
const RESERVED_PROVIDER_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
];
const MODEL_ENV_VARIABLES: &[&str] = &[
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];
const MAX_TIMER_DELAY_MS: f64 = 2_147_483_647.0;

/// What the host's URL parser reports of a text it accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedUrl {
    /// The scheme in lower case, without the colon (`https`).
    pub scheme: String,
    /// The port as `URL.port` gives it: empty for the scheme's default port, else the digits.
    pub port: String,
}

/// The host's URL parser: the parts of a text that parses as a URL, and nothing for one that does not. The URL constructor of JavaScript is the reference, so the wasm build asks the host's own, and the native build the `url` crate, which the corpus holds to it.
pub type UrlParser<'a> = &'a dyn Fn(&str) -> Option<ParsedUrl>;

/// What `z.url()` returns for a text: the text without the white space at either end and without tabs and line breaks, when the URL parser accepts it; a text that does not parse fails a check.
fn url_text(value: &Value, parse_url: UrlParser<'_>) -> Parsed {
    let Some(text) = value.as_str() else {
        return Err(aborting());
    };
    let trimmed = text.trim_matches(is_js_space);
    if parse_url(trimmed).is_none() {
        return Err(failed_check());
    }
    Ok(Value::String(
        trimmed
            .chars()
            .filter(|character| !matches!(character, '\t' | '\n' | '\r'))
            .collect(),
    ))
}

/// An http provider's base URL: a URL with the scheme http or https, whose port is not zero.
fn http_base_url(value: &Value, parse_url: UrlParser<'_>) -> Parsed {
    let parsed = url_text(value, parse_url)?;
    let broken = parsed
        .as_str()
        .and_then(parse_url)
        .is_some_and(|url| !matches!(url.scheme.as_str(), "http" | "https") || url.port == "0");
    if broken {
        Err(failed_check())
    } else {
        Ok(parsed)
    }
}

fn provider_env(value: &Value) -> Parsed {
    let parsed = record(value, |key| !key.is_empty(), &text);
    refine(parsed, || {
        let Some(env) = value.as_object() else {
            return Vec::new();
        };
        let reserved = env
            .keys()
            .any(|key| RESERVED_PROVIDER_ENV_KEYS.contains(&key.as_str()));
        let names_nothing = MODEL_ENV_VARIABLES.iter().any(|key| {
            env.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|model| !model.is_empty() && !crate::models::names_a_model(model))
        });
        if reserved || names_nothing {
            vec![Vec::new()]
        } else {
            Vec::new()
        }
    })
}

fn picker_model(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            required("model", &non_empty_text),
            required("tier", &|tier| one_of(tier, CLAUDE_TIERS)),
            optional("label", &non_empty_text),
            optional("description", &non_empty_text),
        ],
    )
}

fn picker_models(value: &Value) -> Parsed {
    let parsed = list(value, 0, &picker_model);
    let repeats = value.as_array().is_some_and(|models| {
        let names: Vec<&Value> = models
            .iter()
            .filter_map(|entry| entry.get("model"))
            .collect();
        names
            .iter()
            .enumerate()
            .any(|(at, name)| names[..at].contains(name))
    });
    match parsed {
        Ok(_) if repeats => Err(failed_check()),
        Err(mut issues) if repeats && issues.iter().all(|issue| !issue.aborts) => {
            issues.extend(failed_check());
            Err(issues)
        }
        other => other,
    }
}

fn catalogue(value: &Value, parse_url: UrlParser<'_>) -> Parsed {
    strict_object(
        value,
        &[
            required("tier", &|tier| one_of(tier, CLAUDE_TIERS)),
            optional("include", &|names| list(names, 1, &non_empty_text)),
            optional("exclude", &|names| list(names, 1, &non_empty_text)),
            optional("url", &|url| url_text(url, parse_url)),
        ],
    )
}

fn provider_route(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            required("when", &parse_when),
            required("provider", &stored_name),
            optional("model", &non_empty_text),
        ],
    )
}

fn connect_timeout(value: &Value) -> Parsed {
    let parsed = positive_integer(value);
    match parsed {
        Ok(_) if value.as_f64().is_some_and(|ms| ms > MAX_TIMER_DELAY_MS) => Err(failed_check()),
        other => other,
    }
}

fn http_provider(value: &Value, parse_url: UrlParser<'_>) -> Parsed {
    strict_object(
        value,
        &[
            optional("$schema", &text),
            optional("kind", &|kind| one_of(kind, &["http"])),
            required("displayName", &non_empty_text),
            required("baseUrl", &|url| http_base_url(url, parse_url)),
            optional("connectTimeoutMs", &connect_timeout),
            required("credential", &|credential| {
                credential_with(credential, &["bearer", "apiKey"])
            }),
            optional("env", &provider_env),
            optional("pickerModels", &picker_models),
            optional("catalogue", &|catalogue_value| {
                catalogue(catalogue_value, parse_url)
            }),
            optional("routes", &|routes| list(routes, 0, &provider_route)),
            optional("serverTools", &|mode| one_of(mode, &["forward", "drop"])),
            optional("toolReferences", &|mode| one_of(mode, &["forward", "text"])),
        ],
    )
}

fn codex_config(value: &Value) -> Parsed {
    strict_object(
        value,
        &[
            optional("defaultModel", &non_empty_text),
            optional("models", &|models| {
                strict_object(
                    models,
                    &[
                        optional("fable", &non_empty_text),
                        optional("opus", &non_empty_text),
                        optional("sonnet", &non_empty_text),
                        optional("haiku", &non_empty_text),
                    ],
                )
            }),
            optional("effort", &|effort| {
                one_of(effort, &["none", "low", "medium", "high"])
            }),
            optional("login", &|login| {
                one_of(login, &["codex-cli", "chatgpt-sign-in"])
            }),
        ],
    )
}

fn antigravity_model_target(value: &Value) -> Parsed {
    union(
        value,
        &[&non_empty_text, &|value| list(value, 1, &non_empty_text)],
    )
}

fn antigravity_config(value: &Value, parse_url: UrlParser<'_>) -> Parsed {
    strict_object(
        value,
        &[
            optional("mode", &|mode| one_of(mode, &["cloud", "local"])),
            optional("defaultModel", &non_empty_text),
            optional("models", &|models| {
                record(models, |key| !key.is_empty(), &antigravity_model_target)
            }),
            optional("degradeDownTiers", &boolean),
            optional("effort", &|effort| {
                one_of(effort, &["none", "low", "medium", "high", "xhigh", "max"])
            }),
            optional("cloud", &|cloud| {
                strict_object(
                    cloud,
                    &[
                        optional("endpoint", &|url| url_text(url, parse_url)),
                        optional("projectId", &non_empty_text),
                        optional("location", &non_empty_text),
                    ],
                )
            }),
            optional("local", &|local| {
                strict_object(
                    local,
                    &[
                        optional("command", &|command| list(command, 1, &non_empty_text)),
                        optional("socketPath", &non_empty_text),
                    ],
                )
            }),
        ],
    )
}

/// A provider: the shape its `kind` names, an http provider when it names none.
///
/// # Errors
///
/// The issues found in the value, as the `ProviderSchema` schema reports them.
pub fn parse_provider(value: &Value, parse_url: UrlParser<'_>) -> Parsed {
    let Some(object) = value.as_object() else {
        return Err(aborting());
    };
    let provider_credential =
        |credential: &Value| credential_with(credential, &["bearer", "apiKey"]);
    match object.get("kind").map(|kind| kind.as_str()) {
        None | Some(Some("http")) => http_provider(value, parse_url),
        Some(Some("codex")) => strict_object(
            value,
            &[
                optional("$schema", &text),
                required("kind", &|kind| one_of(kind, &["codex"])),
                required("displayName", &non_empty_text),
                required("credential", &provider_credential),
                optional("env", &provider_env),
                optional("pickerModels", &picker_models),
                optional("codex", &codex_config),
            ],
        ),
        Some(Some("antigravity")) => strict_object(
            value,
            &[
                optional("$schema", &text),
                required("kind", &|kind| one_of(kind, &["antigravity"])),
                required("displayName", &non_empty_text),
                required("credential", &provider_credential),
                optional("env", &provider_env),
                optional("pickerModels", &picker_models),
                optional("antigravity", &|config| {
                    antigravity_config(config, parse_url)
                }),
            ],
        ),
        Some(Some("router")) => strict_object(
            value,
            &[
                optional("$schema", &text),
                required("kind", &|kind| one_of(kind, &["router"])),
                required("displayName", &non_empty_text),
            ],
        ),
        Some(_) => Err(vec![Issue {
            path: vec!["kind".to_owned()],
            aborts: true,
        }]),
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
