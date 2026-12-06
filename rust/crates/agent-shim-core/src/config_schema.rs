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

/// Whether `name` is a pool name: it starts with a letter or number and then holds letters, numbers, dots, hyphens and underscores.
pub fn is_pool_name(name: &str) -> bool {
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

/// Whether a text names an IANA time zone, which only the machine's time zone data can say.
pub type TimeZoneCheck<'a> = &'a dyn Fn(&str) -> bool;

fn in_set(value: &Value, set: &[&str]) -> bool {
    value.as_str().is_some_and(|text| set.contains(&text))
}

fn whole_between(value: &Value, low: f64, high: f64) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number.fract() == 0.0 && number >= low && number <= high)
}

fn anchor(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> bool {
    let days = |member: &Value| {
        member.as_array().is_some_and(|days| {
            let names: Vec<&str> = days.iter().filter_map(Value::as_str).collect();
            !days.is_empty()
                && names.len() == days.len()
                && names
                    .iter()
                    .all(|day| ["mon", "tue", "wed", "thu", "fri", "sat", "sun"].contains(day))
                && names
                    .iter()
                    .enumerate()
                    .all(|(at, day)| !names[..at].contains(day))
        })
    };
    let time = |member: &Value| {
        member.as_str().is_some_and(|text| {
            let bytes = text.as_bytes();
            bytes.len() == 5
                && bytes[2] == b':'
                && matches!(bytes[0], b'0' | b'1' | b'2')
                && bytes[1].is_ascii_digit()
                && (bytes[0] != b'2' || bytes[1] <= b'3')
                && (b'0'..=b'5').contains(&bytes[3])
                && bytes[4].is_ascii_digit()
        })
    };
    strict(
        value,
        &[
            ("days", &days),
            ("time", &time),
            ("timeZone", &|member| {
                member.as_str().is_some_and(is_time_zone)
            }),
        ],
        &["days", "time"],
    )
}

fn job(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> bool {
    let duration = |member: &Value| member.as_str().is_some_and(is_duration);
    let trigger = |member: &Value| {
        strict(
            member,
            &[("at", &|at| {
                at.as_array().is_some_and(|anchors| {
                    !anchors.is_empty() && anchors.iter().all(|entry| anchor(entry, is_time_zone))
                })
            })],
            &["at"],
        ) || strict(
            member,
            &[
                ("beforeReset", &|window| {
                    in_set(window, &["fiveHour", "sevenDay"])
                }),
                ("lead", &duration),
            ],
            &["beforeReset", "lead"],
        )
    };
    let target = |member: &Value| {
        strict(member, &[("identity", &identity_selector)], &["identity"])
            || strict(
                member,
                &[("pool", &|name| name.as_str().is_some_and(is_pool_name))],
                &["pool"],
            )
    };
    strict(
        value,
        &[
            ("target", &target),
            ("trigger", &trigger),
            ("prompt", &non_empty),
            ("cwd", &non_empty),
            ("timeout", &duration),
            ("model", &non_empty),
            ("allowedTools", &|member| {
                member
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty() && tools.iter().all(non_empty))
            }),
        ],
        &["target", "trigger", "prompt", "cwd", "timeout"],
    )
}

fn pool(value: &Value) -> bool {
    let member = |entry: &Value| {
        identity_selector(entry)
            || strict(
                entry,
                &[("identity", &identity_selector), ("when", &when_condition)],
                &["identity", "when"],
            )
    };
    let identities = |members: &Value| {
        members.as_array().is_some_and(|list| {
            let names: Vec<&str> = list
                .iter()
                .filter_map(|entry| {
                    entry
                        .as_str()
                        .or_else(|| entry.get("identity").and_then(Value::as_str))
                })
                .collect();
            !list.is_empty()
                && list.iter().all(member)
                && names
                    .iter()
                    .enumerate()
                    .all(|(at, name)| !names[..at].contains(name))
        })
    };
    let fields: [(&str, Check<'_>); 5] = [
        ("identities", &identities),
        ("preference", &|member| in_set(member, &["score", "listed"])),
        ("resumeOnLimit", &boolean),
        ("compactBeforeLimit", &boolean),
        ("compactAtUtilisation", &|member| {
            whole_between(member, 1.0, 100.0)
        }),
    ];
    let flag = |name: &str| value.get(name).and_then(Value::as_bool) == Some(true);
    strict(value, &fields, &["identities"])
        && (!flag("compactBeforeLimit") || flag("resumeOnLimit"))
        && (value.get("compactAtUtilisation").is_none() || flag("compactBeforeLimit"))
}

fn headroom_global(value: &Value) -> bool {
    let fields: [(&str, Check<'_>); 8] = [
        ("source", &non_empty),
        ("idleShutdownMinutes", &positive_integer),
        ("mode", &|member| in_set(member, &["cache", "token"])),
        ("targetRatio", &|member| {
            member
                .as_f64()
                .is_some_and(|ratio| ratio > 0.0 && ratio <= 1.0)
        }),
        ("ccr", &|member| {
            in_set(member, &["default", "lossless", "none"])
        }),
        ("rolloutChannel", &|member| {
            in_set(member, &["beta", "canary", "dev"])
        }),
        ("interceptToolResults", &boolean),
        ("readMaturation", &boolean),
    ];
    let channel = value
        .get("rolloutChannel")
        .and_then(Value::as_str)
        .unwrap_or("");
    let on = |name: &str| value.get(name).and_then(Value::as_bool) == Some(true);
    strict(value, &fields, &[])
        && (!on("interceptToolResults") || ["canary", "dev"].contains(&channel))
        && (!on("readMaturation") || ["beta", "dev"].contains(&channel))
}

fn models_config(value: &Value) -> bool {
    let tier = non_empty;
    strict(
        value,
        &[
            ("pickerLabelSpaces", &boolean),
            ("virtual", &|member| {
                record(member, |key| !key.is_empty(), virtual_model)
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
                record(member, |key| !key.is_empty(), model_prices)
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
                record(member, |key| !key.is_empty(), family_settings)
            }),
        ],
        &[],
    )
}

/// The global configuration file.
pub fn global_config_accepted(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> bool {
    let fields: [(&str, Check<'_>); 12] = [
        ("$schema", &text),
        ("defaultConfigProfile", &stored_name),
        ("walkUpLimit", &non_empty),
        ("categories", &|member| category_map(member).is_some()),
        ("entries", &entries_accepted),
        ("launch", &|member| launch(member, &stored_name)),
        ("headroom", &headroom_global),
        ("frontdoor", &|member| {
            strict(member, &[("idleShutdownMinutes", &positive_integer)], &[])
        }),
        ("update", &|member| {
            strict(
                member,
                &[("mode", &|mode| in_set(mode, &["off", "notify", "auto"]))],
                &[],
            )
        }),
        ("pools", &|member| record(member, is_pool_name, pool)),
        ("models", &models_config),
        ("jobs", &|member| {
            record(member, is_pool_name, |entry| job(entry, is_time_zone))
        }),
    ];
    strict(value, &fields, &[])
}

fn credential_source(value: &Value) -> bool {
    let options = |member: &Value| -> bool { member.is_boolean() };
    let timeout = positive_integer;
    // The program is named, and the arguments after it may be empty.
    let argv = |member: &Value| {
        member
            .as_array()
            .is_some_and(|parts| parts.first().is_some_and(non_empty) && parts.iter().all(text))
    };
    let file = |member: &Value| {
        member.as_str().is_some_and(|path| {
            !path.is_empty() && (path.starts_with("~/") || path.starts_with('/'))
        })
    };
    strict(value, &[("env", &non_empty)], &["env"])
        || strict(value, &[("file", &file)], &["file"])
        || strict(
            value,
            &[
                ("command", &argv),
                ("interactive", &options),
                ("timeoutMs", &timeout),
            ],
            &["command"],
        )
        || strict(
            value,
            &[
                ("op", &|member| {
                    member
                        .as_str()
                        .is_some_and(|reference| reference.starts_with("op://"))
                }),
                ("interactive", &options),
                ("timeoutMs", &timeout),
            ],
            &["op"],
        )
        || strict(
            value,
            &[
                ("keychain", &|member| {
                    strict(
                        member,
                        &[("service", &non_empty), ("account", &non_empty)],
                        &["service"],
                    )
                }),
                ("interactive", &options),
                ("timeoutMs", &timeout),
            ],
            &["keychain"],
        )
        || strict(value, &[("literal", &non_empty)], &["literal"])
}

fn credential(value: &Value) -> bool {
    let ttl = |member: &Value| {
        member.as_str().is_some_and(|text| {
            let digits = text.len().saturating_sub(1);
            text.len() >= 2
                && text.as_bytes()[..digits].iter().all(u8::is_ascii_digit)
                && !text.starts_with('0')
                && "smhd".contains(&text[digits..])
        })
    };
    strict(
        value,
        &[
            ("sources", &|member| {
                member.as_array().is_some_and(|sources| {
                    !sources.is_empty() && sources.iter().all(credential_source)
                })
            }),
            ("target", &|member| {
                in_set(member, &["bearer", "apiKey", "oauthToken"])
            }),
            ("cache", &|member| {
                strict(
                    member,
                    &[
                        ("ttl", &ttl),
                        ("store", &|store| in_set(store, &["keychain", "file"])),
                    ],
                    &[],
                )
            }),
        ],
        &["sources"],
    )
}

/// The identity file of a stored identity.
pub fn identity_accepted(value: &Value, is_time_zone: TimeZoneCheck<'_>) -> bool {
    let label = |member: &Value| {
        member.as_str().is_some_and(|label| {
            !label.is_empty()
                && label.chars().count() <= MAX_NAME_BYTES
                && label == label.trim_matches(is_js_space)
                && !label.chars().any(|character| {
                    character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
                })
        })
    };
    let grant = |member: &Value| {
        strict(
            member,
            &[
                ("to", &file_name),
                ("features", &|features| {
                    features.as_array().is_some_and(|list| {
                        !list.is_empty()
                            && list.iter().all(|feature| {
                                in_set(
                                    feature,
                                    &["remote-control", "artifacts", "connectors", "server-tools"],
                                )
                            })
                    })
                }),
                // The sessions a `remote-control` grant covers: every one, or the listed session ids.
                ("sessions", &|sessions| {
                    in_set(sessions, &["all"])
                        || sessions.as_array().is_some_and(|ids| {
                            !ids.is_empty()
                                && ids
                                    .iter()
                                    .all(|id| id.as_str().is_some_and(|id| !id.is_empty()))
                        })
                }),
            ],
            &["to", "features"],
        )
    };
    let anchors = |member: &Value| {
        member.as_array().is_some_and(|list| {
            !list.is_empty() && list.iter().all(|entry| anchor(entry, is_time_zone))
        })
    };
    let fields: [(&str, Check<'_>); 11] = [
        ("agent", &|member| in_set(member, &["claude", "codex"])),
        ("$schema", &text),
        ("name", &file_name),
        ("label", &label),
        ("defaultConfigProfile", &stored_name),
        ("provider", &stored_name),
        ("allowAmbientCredential", &boolean),
        ("credential", &credential),
        ("grants", &|member| {
            member
                .as_array()
                .is_some_and(|grants| !grants.is_empty() && grants.iter().all(grant))
        }),
        ("toolLogins", &|member| {
            record(
                member,
                |surface| {
                    [
                        "design",
                        "claude-test",
                        "pages",
                        "triggers",
                        "web-search",
                        "web-fetch",
                    ]
                    .contains(&surface)
                },
                file_name,
            )
        }),
        ("anchors", &anchors),
    ];
    strict(value, &fields, &["name"])
}
