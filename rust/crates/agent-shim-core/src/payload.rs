//! The client's statusline payload: the JSON Claude Code writes to standard input, read into the fields the statusline uses.

use crate::sanitise::is_js_space;
use serde_json::{Map, Value, json};

/// What a field of the payload must be.
enum Kind {
    Number,
    Text,
    /// An object that keeps keys it does not know, whose known keys are read by the list.
    Object(&'static [(&'static str, Kind)]),
    /// A list of which the text members are kept.
    TextList,
    /// Text, or an object carrying the text `level`.
    Effort,
    /// A list of objects with a name, a utilisation and a reset time, of which the objects are kept.
    ModelScoped,
}

const CURRENT_USAGE: &[(&str, Kind)] = &[
    ("input_tokens", Kind::Number),
    ("output_tokens", Kind::Number),
    ("cache_creation_input_tokens", Kind::Number),
    ("cache_read_input_tokens", Kind::Number),
];
const RATE_WINDOW: &[(&str, Kind)] = &[
    ("used_percentage", Kind::Number),
    ("resets_at", Kind::Number),
];

const FIELDS: &[(&str, Kind)] = &[
    ("session_id", Kind::Text),
    ("transcript_path", Kind::Text),
    ("cwd", Kind::Text),
    ("version", Kind::Text),
    ("effort", Kind::Effort),
    (
        "workspace",
        Kind::Object(&[
            ("current_dir", Kind::Text),
            ("project_dir", Kind::Text),
            ("added_dirs", Kind::TextList),
            ("git_worktree", Kind::Text),
        ]),
    ),
    (
        "model",
        Kind::Object(&[("id", Kind::Text), ("display_name", Kind::Text)]),
    ),
    (
        "context_window",
        Kind::Object(&[
            ("context_window_size", Kind::Number),
            ("total_input_tokens", Kind::Number),
            ("total_output_tokens", Kind::Number),
            ("used_percentage", Kind::Number),
            ("remaining_percentage", Kind::Number),
            ("current_usage", Kind::Object(CURRENT_USAGE)),
        ]),
    ),
    ("prompt_cache", Kind::Object(&[("hit_ratio", Kind::Number)])),
    (
        "cost",
        Kind::Object(&[
            ("total_cost_usd", Kind::Number),
            ("total_duration_ms", Kind::Number),
            ("total_api_duration_ms", Kind::Number),
            ("total_lines_added", Kind::Number),
            ("total_lines_removed", Kind::Number),
        ]),
    ),
    (
        "rate_limits",
        Kind::Object(&[
            ("five_hour", Kind::Object(RATE_WINDOW)),
            ("seven_day", Kind::Object(RATE_WINDOW)),
            ("model_scoped", Kind::ModelScoped),
        ]),
    ),
];

const MODEL_SCOPED_WINDOW: &[(&str, Kind)] = &[
    ("display_name", Kind::Text),
    ("utilization", Kind::Number),
    ("resets_at", Kind::Text),
];

/// An object read by `fields`: a known key of the wrong type is dropped and any other key is kept; `None` when `value` is not an object.
fn read_object(value: &Value, fields: &[(&str, Kind)]) -> Option<Value> {
    let members = value.as_object()?;
    let mut kept: Map<String, Value> = Map::new();
    for (name, member) in members {
        match fields.iter().find(|(known, _)| known == name) {
            Some((_, kind)) => {
                if let Some(read) = read_field(member, kind) {
                    kept.insert(name.clone(), read);
                }
            }
            None => {
                kept.insert(name.clone(), member.clone());
            }
        }
    }
    Some(Value::Object(kept))
}

fn read_field(value: &Value, kind: &Kind) -> Option<Value> {
    match kind {
        Kind::Number => value.is_number().then(|| value.clone()),
        Kind::Text => value.is_string().then(|| value.clone()),
        Kind::Object(fields) => read_object(value, fields),
        Kind::TextList => value.as_array().map(|items| {
            Value::Array(
                items
                    .iter()
                    .filter(|item| item.is_string())
                    .cloned()
                    .collect(),
            )
        }),
        Kind::Effort => {
            if value.is_string() {
                Some(value.clone())
            } else {
                read_object(value, &[("level", Kind::Text)])
            }
        }
        Kind::ModelScoped => value.as_array().map(|items| {
            Value::Array(
                items
                    .iter()
                    .filter_map(|item| read_object(item, MODEL_SCOPED_WINDOW))
                    .collect(),
            )
        }),
    }
}

/// The payload's fields the statusline uses; anything that is not a JSON object reads as an empty payload, and a field of the wrong type reads as absent.
pub fn parse_client_payload(raw: &Value) -> Value {
    read_object(raw, FIELDS).unwrap_or_else(|| Value::Object(Map::new()))
}

/// `value` without its surrounding white space, or `None` when nothing is left.
fn non_blank(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim_matches(is_js_space);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// A count or percentage read as absent when negative, since neither can be.
fn non_negative(value: Option<f64>) -> Option<f64> {
    value.filter(|number| *number >= 0.0)
}

/// A reported percentage of the window as drawn: read as absent when negative and held at the whole window when above it.
fn reported_percent(value: Option<f64>) -> Option<f64> {
    non_negative(value).map(|percent| percent.min(100.0))
}

/// The payload fields the context row and the model segment draw: the model's name (its display name, else its id, each trimmed and read as absent when blank) and the context window's figures, in the keys the renderer takes them by.
pub fn view_of(payload: &Value) -> Value {
    let model = payload.get("model");
    let mut view = match context_view_of(payload.get("context_window")) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(present) = value {
            view.insert(key.to_owned(), present);
        }
    };
    put(
        "clientModelName",
        non_blank(
            model
                .and_then(|m| m.get("display_name"))
                .and_then(Value::as_str),
        )
        .or_else(|| non_blank(model.and_then(|m| m.get("id")).and_then(Value::as_str)))
        .map(Value::String),
    );
    put(
        "cacheHitRatio",
        number_of(payload.get("prompt_cache"), "hit_ratio").map(|n| json!(n)),
    );
    Value::Object(view)
}

/// A number member of `value`, or `None` when it is absent or not a number.
fn number_of(value: Option<&Value>, key: &str) -> Option<f64> {
    value
        .and_then(|object| object.get(key))
        .and_then(Value::as_f64)
}

/// The view's fields that come from the context window's frame, so a frame the context row draws in place of the payload's is read exactly as the payload's own would be.
pub fn context_view_of(frame: Option<&Value>) -> Value {
    let usage = frame.and_then(|window| window.get("current_usage"));
    let mut view = Map::new();
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(present) = value {
            view.insert(key.to_owned(), present);
        }
    };
    put(
        "contextUsedPercentage",
        reported_percent(number_of(frame, "used_percentage")).map(|n| json!(n)),
    );
    put(
        "contextTotalTokens",
        non_negative(number_of(frame, "total_input_tokens")).map(|n| json!(n)),
    );
    put(
        "contextWindowTokens",
        number_of(frame, "context_window_size").map(|n| json!(n)),
    );
    put(
        "cacheReadTokens",
        number_of(usage, "cache_read_input_tokens").map(|n| json!(n)),
    );
    put(
        "freshInputTokens",
        number_of(usage, "input_tokens").map(|n| json!(n)),
    );
    Value::Object(view)
}
