//! The shapes the configuration files are read as: a configuration profile, the directory rules, a project's portable file, an entries object and a category map, each answering which documents it accepts exactly as the TypeScript schemas do.

use serde_json::{Map, Value, json};

use crate::names::{MAX_NAME_BYTES, is_file_name, is_stored_name};
use crate::resolve::conditions::is_duration;
use crate::resolve::flatten::OVERRIDABLE_CATEGORIES;
use crate::sanitise::is_js_space;
use crate::statusline_settings::check_layer;

type Object = Map<String, Value>;

/// A check of one member of a document.
type Check<'a> = &'a dyn Fn(&Value) -> bool;

/// A check a list of fields owns.
type Boxed = Box<dyn Fn(&Value) -> bool>;

const SELECTION_MODES: [&str; 8] = [
    "ordered",
    "most-allowance",
    "soonest-reset",
    "spread",
    "adaptive",
    "lowest-latency",
    "highest-success",
    "cheapest",
];
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// A text of at least one UTF-16 unit.
fn non_empty(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.is_empty())
}

/// A whole number above zero within the range a double holds exactly.
fn positive_integer(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number.fract() == 0.0 && number > 0.0 && number <= MAX_SAFE_INTEGER)
}

/// A number above zero.
fn positive_number(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number.is_finite() && number > 0.0)
}

/// A name already on disk: at least one and at most the longest a name may be in UTF-16 units, and safe as a path component.
fn stored_name(value: &Value) -> bool {
    value.as_str().is_some_and(|name| {
        !name.is_empty() && name.encode_utf16().count() <= MAX_NAME_BYTES && is_stored_name(name)
    })
}

fn file_name(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|name| !name.is_empty() && is_file_name(name))
}

fn is_pool_name(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
}

/// An identity as the configuration names one: a pool (`pool:<name>`) or a file name.
fn identity_selector(value: &Value) -> bool {
    value.as_str().is_some_and(|selector| {
        !selector.is_empty()
            && selector
                .strip_prefix("pool:")
                .map_or_else(|| is_file_name(selector), is_pool_name)
    })
}

fn list_of(value: &Value, member: impl Fn(&Value) -> bool) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(&member))
}

/// An object with these fields and no others, each held to its check; `required` fields must be there.
fn strict(value: &Value, fields: &[(&str, Check<'_>)], required: &[&str]) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.iter().all(|(name, member)| {
        fields
            .iter()
            .any(|(known, check)| known == name && check(member))
    }) && required.iter().all(|name| object.contains_key(*name))
}

fn boolean(value: &Value) -> bool {
    value.is_boolean()
}

fn text(value: &Value) -> bool {
    value.is_string()
}

fn nullable(check: impl Fn(&Value) -> bool) -> impl Fn(&Value) -> bool {
    move |value| value.is_null() || check(value)
}

fn record(value: &Value, key: impl Fn(&str) -> bool, member: impl Fn(&Value) -> bool) -> bool {
    value
        .as_object()
        .is_some_and(|object| object.iter().all(|(name, item)| key(name) && member(item)))
}

/// The key of an entries object: one of the categories, a slash, and a path that does not start with a slash and has no white space at either end or a line break within it.
fn is_entry_key(key: &str) -> bool {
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

/// A `when`: the object form with its five optional fields, or a trilean predicate tree.
fn when_condition(value: &Value) -> bool {
    let object_form = strict(
        value,
        &[
            ("newerThan", &|member| {
                member.as_str().is_some_and(is_duration)
            }),
            ("olderThan", &|member| {
                member.as_str().is_some_and(is_duration)
            }),
            ("maxSizeBytes", &positive_integer),
            ("branch", &non_empty),
            ("env", &|member| record(member, |key| !key.is_empty(), text)),
        ],
        &[],
    );
    object_form
        || (value.get("kind").is_some()
            && trilean_eval::schemas::read_predicate(&crate::resolve::conditions::shape_value(
                value,
            ))
            .is_ok())
}

fn entry_value(value: &Value) -> bool {
    boolean(value)
        || strict(
            value,
            &[("value", &boolean), ("when", &when_condition)],
            &["value", "when"],
        )
}

/// An entries object: each key one the rules read, each value a flag or a flag with a condition.
pub fn entries_accepted(value: &Value) -> bool {
    record(value, is_entry_key, entry_value)
}

/// A category map as the files write it, with `all` expanded: `all: true` opens every category but the runtime ones, `all: false` closes every one, and a category named beside it wins. None when the document is not a category map.
pub fn category_map(value: &Value) -> Option<Value> {
    let fields: [(&str, Check<'_>); 5] = [
        ("all", &boolean),
        ("runtime", &boolean),
        ("history", &boolean),
        ("knowledge", &boolean),
        ("settings", &boolean),
    ];
    if !strict(value, &fields, &[]) {
        return None;
    }
    let object = value.as_object()?;
    let mut expanded = Object::new();
    if let Some(all) = object.get("all").and_then(Value::as_bool) {
        for category in OVERRIDABLE_CATEGORIES {
            if !all || category != "runtime" {
                expanded.insert(category.to_owned(), json!(all));
            }
        }
    }
    for (name, member) in object.iter().filter(|(name, _)| name.as_str() != "all") {
        expanded.insert(name.clone(), member.clone());
    }
    Some(Value::Object(expanded))
}

fn launch_fields() -> Vec<(&'static str, Boxed)> {
    vec![
        ("skipPermissions", Box::new(boolean)),
        ("remoteControl", Box::new(boolean)),
        ("headroom", Box::new(boolean)),
        ("trackUsage", Box::new(boolean)),
        (
            "claudeVersion",
            Box::new(|value| {
                value.as_str().is_some_and(|version| {
                    !version.is_empty()
                        && version.split('.').all(|part| {
                            !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                        })
                })
            }),
        ),
        (
            "delay",
            Box::new(|value| value.as_str().is_some_and(is_duration)),
        ),
        ("pause", Box::new(boolean)),
        ("explain", Box::new(boolean)),
        (
            "proxyBypass",
            Box::new(|value| {
                list_of(value, |entry| {
                    entry.as_str().is_some_and(|host| {
                        crate::proxy_bypass::proxy_bypass_syntax_problem(host).is_none()
                    })
                })
            }),
        ),
        ("statusline", Box::new(|value| check_layer(value).is_ok())),
    ]
}

/// The launch settings, with the provider held to `provider`.
fn launch(value: &Value, provider: &dyn Fn(&Value) -> bool) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let fields = launch_fields();
    object.iter().all(|(name, member)| {
        if name == "provider" {
            provider(member)
        } else {
            fields
                .iter()
                .any(|(known, check)| known == name && check(member))
        }
    })
}

fn virtual_model(value: &Value) -> bool {
    strict(
        value,
        &[
            ("mode", &|member| {
                member
                    .as_str()
                    .is_some_and(|mode| SELECTION_MODES.contains(&mode))
            }),
            ("members", &|member| {
                member
                    .as_array()
                    .is_some_and(|items| !items.is_empty() && items.iter().all(non_empty))
            }),
        ],
        &["mode", "members"],
    )
}

fn model_prices(value: &Value) -> bool {
    strict(
        value,
        &[("input", &positive_number), ("output", &positive_number)],
        &["input", "output"],
    )
}

fn family_settings(value: &Value) -> bool {
    strict(
        value,
        &[
            ("names", &|member| list_of(member, non_empty)),
            ("mode", &|member| {
                member
                    .as_str()
                    .is_some_and(|mode| SELECTION_MODES.contains(&mode))
            }),
            ("context", &positive_integer),
            ("vision", &boolean),
            ("tools", &boolean),
            ("thinking", &boolean),
        ],
        &[],
    )
}

/// The models block of one layer: a definition may be null, which removes what a shallower layer set.
fn models_layer(value: &Value) -> bool {
    let tier = nullable(non_empty);
    strict(
        value,
        &[
            ("pickerLabelSpaces", &boolean),
            ("virtual", &|member| {
                record(member, |key| !key.is_empty(), nullable(virtual_model))
            }),
            ("tiers", &|member| {
                strict(
                    member,
                    &[
                        ("fable", &tier),
                        ("opus", &tier),
                        ("sonnet", &tier),
                        ("haiku", &tier),
                    ],
                    &[],
                )
            }),
            ("prices", &|member| {
                record(member, |key| !key.is_empty(), nullable(model_prices))
            }),
            ("hide", &|member| list_of(member, non_empty)),
            ("show", &|member| list_of(member, non_empty)),
            ("same", &|member| {
                list_of(member, |group| {
                    group
                        .as_array()
                        .is_some_and(|items| items.len() >= 2 && items.iter().all(non_empty))
                })
            }),
            ("distinct", &|member| {
                list_of(member, |pair| {
                    pair.as_array()
                        .is_some_and(|items| items.len() == 2 && items.iter().all(non_empty))
                })
            }),
            ("families", &|member| {
                record(member, |key| !key.is_empty(), nullable(family_settings))
            }),
        ],
        &[],
    )
}

/// The fields every configuration source shares, held to the checks the source gives for the ones it differs on.
fn source(
    value: &Value,
    own: &[(&str, Check<'_>)],
    extends: Check<'_>,
    provider: Check<'_>,
    describes: bool,
) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.iter().all(|(name, member)| match name.as_str() {
        "$schema" => text(member),
        "description" => describes && text(member),
        "extends" => list_of(member, extends),
        "categories" => category_map(member).is_some(),
        "entries" => entries_accepted(member),
        "launch" => launch(member, provider),
        "models" => models_layer(member),
        other => own
            .iter()
            .any(|(known, check)| *known == other && check(member)),
    })
}

/// A configuration profile.
pub fn config_profile_accepted(value: &Value) -> bool {
    source(value, &[], &stored_name, &stored_name, true)
}

fn rule_fields() -> [(&'static str, Boxed); 4] {
    [
        ("path", Box::new(non_empty)),
        ("configProfile", Box::new(stored_name)),
        ("identity", Box::new(identity_selector)),
        ("when", Box::new(when_condition)),
    ]
}

/// The directory rules file.
pub fn directory_rules_accepted(value: &Value) -> bool {
    strict(
        value,
        &[
            ("$schema", &text),
            ("rules", &|rules| list_of(rules, directory_rule)),
        ],
        &["rules"],
    )
}

fn directory_rule(value: &Value) -> bool {
    let fields = rule_fields();
    let own: Vec<(&str, Check<'_>)> = fields
        .iter()
        .map(|(name, check)| (*name, check.as_ref() as Check<'_>))
        .collect();
    source(value, &own, &stored_name, &stored_name, false) && value.get("path").is_some()
}

/// A project's portable configuration file: a profile that names files and not stored names, and cannot set the statusline's extra command, which runs a program and so only one's own files may set.
pub fn portable_config_accepted(value: &Value) -> bool {
    let own: [(&str, Check<'_>); 3] = [
        ("configProfile", &file_name),
        ("identity", &identity_selector),
        ("when", &when_condition),
    ];
    source(value, &own, &file_name, &file_name, false)
        && value
            .get("launch")
            .and_then(|launch| launch.get("statusline"))
            .and_then(|statusline| statusline.get("extra"))
            .is_none()
}
