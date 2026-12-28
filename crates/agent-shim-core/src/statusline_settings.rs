//! The statusline's settings: what a configuration layer may set, how layers merge over the defaults and the presets, and what makes the result undrawable.
//!
//! The shape of the settings is the `StatuslineLayer` type, which the published schemas and the generated declarations come from too. The rules a shape cannot say (a label that fits its column, a row named in one merge group) are checked beside it.

use std::sync::LazyLock;

use serde_json::{Map, Value};
use trilean_json_shape::{Definitions, PathSegment, Shape, ShapeDef, check};

use crate::graphemes::graphemes_of;
use crate::resolve::conditions::shape_value;
use crate::statusline_resolved::StatuslineResolved;
use crate::statusline_shape::StatuslineLayer;
use crate::unicode_tables::CONTROL_OR_SEPARATOR;
use crate::width::{draws_nothing, string_width};

/// The fewest columns a line is drawn to; a set width is 0 or at least this.
const MIN_STATUSLINE_COLUMNS: i64 = 20;

/// The most terminal columns a window label may take.
const MAX_LABEL_COLUMNS: usize = 12;

/// The tags a layer may write for a language that are not canonical, with the canonical one each means.
const LANGUAGE_ALIASES: [(&str, &str); 2] = [("zh", "zh-Hans"), ("zh-TW", "zh-Hant")];

fn parse_data(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or(Value::Null)
}

/// What a configuration layer may set.
static LAYER: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<StatuslineLayer>(),
        StatuslineLayer::definition(),
    )
});

/// What the statusline settings of one resolution may hold.
static RESOLVED: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<StatuslineResolved>(),
        StatuslineResolved::definition(),
    )
});

/// What is wrong with `settings` as `shape` says, each problem written as `place: reason` with the settings themselves called `settings`.
fn problems_against(
    (definitions, shape): &(Definitions, ShapeDef),
    settings: &Value,
    out: &mut Vec<String>,
) {
    for issue in check(definitions, shape, &shape_value(settings)) {
        let mut place = "settings".to_owned();
        for segment in &issue.path {
            match segment {
                PathSegment::Key(key) => {
                    place.push('.');
                    place.push_str(key);
                }
                PathSegment::Index(index) => place.push_str(&format!("[{index}]")),
            }
        }
        out.push(format!("{place}: {}", issue.message));
    }
}

/// What is wrong with `settings` as the shape of a layer says.
fn shape_problems(settings: &Value, out: &mut Vec<String>) {
    problems_against(&LAYER, settings, out);
}

/// What the statusline draws when no layer sets a key.
static DEFAULTS: LazyLock<Value> =
    LazyLock::new(|| parse_data(include_str!("../data/statusline-defaults.json")));

/// What the statusline draws when no layer sets a key.
#[must_use]
pub fn defaults() -> &'static Value {
    &DEFAULTS
}

/// The settings each preset sets, by preset name.
static PRESETS: LazyLock<Value> =
    LazyLock::new(|| parse_data(include_str!("../data/statusline-presets.json")));

/// Why settings cannot be used.
#[derive(Debug, PartialEq, Eq)]
pub enum SettingsError {
    /// The settings do not have the shape a layer may write, or a rule beside the shape is broken. One entry for each problem, each starting with where it is.
    Invalid(Vec<String>),
    /// The settings are valid one by one but cannot be drawn together.
    Range(String),
}

impl SettingsError {
    /// The name of the error the TypeScript raises for the same fault: the generated reader's `ConfigParseError` for settings that are not valid, and `RangeError` for a combination that cannot be drawn.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "ConfigParseError",
            Self::Range(_) => "RangeError",
        }
    }

    /// The text of the error.
    pub fn message(&self) -> String {
        match self {
            Self::Invalid(problems) => problems.join("\n"),
            Self::Range(message) => message.clone(),
        }
    }
}

/// `over` laid on `base`, key by key: objects merge, anything else in `over` replaces what `base` has, and a null in `over` removes the key it names.
fn merge_keys(base: Option<&Value>, over: &Value) -> Value {
    let Some(over_members) = over.as_object() else {
        return over.clone();
    };
    let mut merged: Map<String, Value> =
        base.and_then(Value::as_object).cloned().unwrap_or_default();
    for (key, value) in over_members {
        if value.is_null() {
            merged.shift_remove(key);
        } else {
            let merged_value = merge_keys(merged.get(key), value);
            merged.insert(key.clone(), merged_value);
        }
    }
    Value::Object(merged)
}

/// `over` laid on `base`, key by key, and a preset `over` names laid first: what the layers of a launch add up to.
pub fn merge_statusline_settings(base: Option<&Value>, over: &Value) -> Value {
    let bundle = over
        .get("preset")
        .and_then(Value::as_str)
        .and_then(|name| PRESETS.get(name));
    match bundle {
        Some(bundle) => merge_keys(Some(&merge_keys(base, bundle)), over),
        None => merge_keys(base, over),
    }
}

/// Whether `code` lies in one of the sorted, disjoint inclusive `ranges`.
fn in_ranges(ranges: &[(u32, u32)], code: u32) -> bool {
    ranges
        .binary_search_by(|&(low, high)| {
            if code < low {
                std::cmp::Ordering::Greater
            } else if code > high {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Whether `text` is visible words separated by single spaces: no control, format, private-use, unassigned or separator character other than the one space between words. Nothing at all passes.
fn is_plain_label(text: &str) -> bool {
    text.is_empty()
        || text.split(' ').all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|ch| !in_ranges(CONTROL_OR_SEPARATOR, ch as u32))
        })
}

/// The strings of the list at `settings.<group>.<key>`, when there is one.
fn strings_at<'a>(settings: &'a Value, group: &str, key: &str) -> Option<Vec<&'a str>> {
    settings
        .get(group)?
        .get(key)?
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
}

fn repeats(items: &[&str]) -> bool {
    items
        .iter()
        .enumerate()
        .any(|(index, item)| items[..index].contains(item))
}

/// Whether `text` is one grapheme that draws something in exactly one terminal column.
fn is_single_visible_grapheme(text: &str) -> bool {
    graphemes_of(text).len() == 1
        && string_width(text) == 1
        && !text
            .chars()
            .any(|ch| in_ranges(CONTROL_OR_SEPARATOR, ch as u32))
        && !draws_nothing(text)
}

/// The rules beside the shape: the ones a JSON Schema does not say.
fn rule_problems(settings: &Value, out: &mut Vec<String>) {
    if let Some(groups) = settings
        .get("layout")
        .and_then(|layout| layout.get("merge"))
        .and_then(Value::as_array)
    {
        let mut all: Vec<&str> = Vec::new();
        for group in groups {
            let rows: Vec<&str> = group
                .as_array()
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            all.extend(rows);
        }
        if repeats(&all) {
            out.push("layout.merge: must not name a row in more than one group".to_owned());
        }
    }
    if let Some(columns) = settings
        .get("layout")
        .and_then(|layout| layout.get("maxWidth"))
        .and_then(Value::as_f64)
        && columns != 0.0
        && columns < MIN_STATUSLINE_COLUMNS as f64
    {
        out.push(format!(
            "layout.maxWidth: must be 0, or at least {MIN_STATUSLINE_COLUMNS} columns"
        ));
    }
    if let Some(command) = strings_at(settings, "extra", "command") {
        if command.iter().any(|argument| argument.contains('\0')) {
            out.push("extra.command: must not contain a NUL character".to_owned());
        }
        if command
            .first()
            .is_some_and(|program| program.starts_with('-'))
        {
            out.push(
                "extra.command: the program, the first item, must not start with a dash, which the system would read as an option: name it by an absolute path".to_owned(),
            );
        }
    }
    for (group, key) in [
        ("model", "override"),
        ("provider", "name"),
        ("advisor", "override"),
        ("customLine", "text"),
    ] {
        if settings
            .get(group)
            .and_then(|members| members.get(key))
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty() && !is_plain_label(text))
        {
            out.push(format!(
                "{group}.{key}: must be visible text without control characters"
            ));
        }
    }
    for key in ["fiveHour", "sevenDay"] {
        let Some(label) = settings
            .get("labels")
            .and_then(|labels| labels.get(key))
            .and_then(Value::as_str)
            .filter(|label| !label.is_empty())
        else {
            continue;
        };
        if string_width(label) > MAX_LABEL_COLUMNS {
            out.push(format!(
                "labels.{key}: must take no more than {MAX_LABEL_COLUMNS} terminal columns"
            ));
        }
        if draws_nothing(label) {
            out.push(format!("labels.{key}: must show something: a label of only combining marks or blank characters draws nothing"));
        }
        if !is_plain_label(label) {
            out.push(format!(
                "labels.{key}: must be visible text without control characters"
            ));
        }
    }
    for key in ["filled", "empty"] {
        if settings
            .get("bar")
            .and_then(|bar| bar.get(key))
            .and_then(Value::as_str)
            .is_some_and(|text| !is_single_visible_grapheme(text))
        {
            out.push(format!(
                "bar.{key}: must be a single visible character that takes one terminal column"
            ));
        }
    }
}

/// The settings with the tags `zh` and `zh-TW` replaced by the canonical ones they mean.
fn canonical(settings: &Value) -> Value {
    let mut checked = settings.clone();
    if let Some(language) = checked
        .get("language")
        .and_then(Value::as_str)
        .and_then(|tag| LANGUAGE_ALIASES.iter().find(|(alias, _)| *alias == tag))
        .map(|(_, canonical)| *canonical)
    {
        checked["language"] = Value::String(language.to_owned());
    }
    checked
}

/// The settings of one configuration layer, checked: the tags `zh` and `zh-TW` are kept as the canonical ones, and the settings are returned with them, or the problems are.
pub fn check_layer(settings: &Value) -> Result<Value, SettingsError> {
    let mut problems = Vec::new();
    shape_problems(settings, &mut problems);
    rule_problems(settings, &mut problems);
    if !problems.is_empty() {
        return Err(SettingsError::Invalid(problems));
    }
    Ok(canonical(settings))
}

/// The settings of one resolution, checked: each problem as the keys from the root to its place and what is wrong there, or the settings unchanged.
pub fn check_resolved_issues(settings: &Value) -> Result<Value, Vec<(Vec<String>, String)>> {
    let mut problems = Vec::new();
    problems_against(&RESOLVED, settings, &mut problems);
    rule_problems(settings, &mut problems);
    if problems.is_empty() {
        return Ok(settings.clone());
    }
    Err(problems
        .iter()
        .map(|problem| {
            let reason = problem
                .split_once(": ")
                .map_or(problem.as_str(), |(_, reason)| reason);
            (problem_path(problem), reason.to_owned())
        })
        .collect())
}

/// The keys, from the layer's root, a problem of `check_layer` is about: its text starts with where it is (`settings.bar.width`, `settings.layout.header[2]`), and the layer itself is `settings`.
fn problem_path(problem: &str) -> Vec<String> {
    let place = problem.split_once(": ").map_or(problem, |(place, _)| place);
    let place = if place == "settings"
        || place.starts_with("settings.")
        || place.starts_with("settings[")
    {
        place.to_owned()
    } else {
        format!("settings.{place}")
    };
    let place = place.as_str();
    let mut keys = Vec::new();
    let mut current = String::new();
    let mut inside = false;
    for character in place.chars() {
        match character {
            '.' | '[' if !inside => {
                if !current.is_empty() {
                    keys.push(std::mem::take(&mut current));
                }
                inside = character == '[';
            }
            ']' if inside => {
                keys.push(std::mem::take(&mut current));
                inside = false;
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        keys.push(current);
    }
    keys.into_iter().skip(1).collect()
}

/// The settings of one layer the shape already accepted, checked against the rules beside the shape only, or the keys from the layer's root of each place a rule is broken.
pub fn check_layer_rules_places(settings: &Value) -> Result<Value, Vec<Vec<String>>> {
    let mut problems = Vec::new();
    rule_problems(settings, &mut problems);
    if problems.is_empty() {
        Ok(canonical(settings))
    } else {
        Err(problems
            .iter()
            .map(|problem| problem_path(problem))
            .collect())
    }
}

/// The settings of one layer, checked as `check_layer` does, or each problem as the keys from the layer's root to its place and what is wrong there.
pub fn check_layer_issues(settings: &Value) -> Result<Value, Vec<(Vec<String>, String)>> {
    match check_layer(settings) {
        Ok(checked) => Ok(checked),
        Err(SettingsError::Invalid(problems)) => Err(problems
            .iter()
            .map(|problem| {
                let reason = problem
                    .split_once(": ")
                    .map_or(problem.as_str(), |(_, reason)| reason);
                (problem_path(problem), reason.to_owned())
            })
            .collect()),
        Err(SettingsError::Range(message)) => Err(vec![(Vec::new(), message)]),
    }
}

/// The settings of one layer, checked as `check_layer` does, or the keys from the layer's root of each place a problem was found.
pub fn check_layer_places(settings: &Value) -> Result<Value, Vec<Vec<String>>> {
    match check_layer(settings) {
        Ok(checked) => Ok(checked),
        Err(SettingsError::Invalid(problems)) => Err(problems
            .iter()
            .map(|problem| problem_path(problem))
            .collect()),
        Err(SettingsError::Range(_)) => Err(vec![Vec::new()]),
    }
}

/// The numbers a threshold message names, written as JavaScript writes a whole number.
fn written(value: &Value) -> String {
    value
        .as_f64()
        .map_or_else(|| value.to_string(), |number| format!("{number}"))
}

fn setting<'a>(resolved: &'a Value, group: &str, key: &str) -> &'a Value {
    resolved
        .get(group)
        .and_then(|members| members.get(key))
        .unwrap_or(&Value::Null)
}

/// The statusline's settings with the defaults filled in, or the reason the combination cannot be drawn: a warning threshold must sit below its critical one, a right-aligned row must be in a merge group, and a forced width needs a width.
pub fn resolve_statusline(settings: Option<&Value>) -> Result<Value, SettingsError> {
    let stripped = settings.map(|layer| merge_keys(None, layer));
    let merged = match &stripped {
        Some(layer) => merge_statusline_settings(Some(&DEFAULTS), layer),
        None => merge_statusline_settings(Some(&DEFAULTS), &Value::Object(Map::new())),
    };
    let mut problems = Vec::new();
    problems_against(&RESOLVED, &merged, &mut problems);
    rule_problems(&merged, &mut problems);
    if !problems.is_empty() {
        return Err(SettingsError::Invalid(problems));
    }
    let (bands_warn, bands_critical) = (
        setting(&merged, "bands", "warnAt"),
        setting(&merged, "bands", "criticalAt"),
    );
    if bands_warn.as_f64() >= bands_critical.as_f64() {
        return Err(SettingsError::Range(format!(
            "statusline bands.warnAt ({}) must be below bands.criticalAt ({})",
            written(bands_warn),
            written(bands_critical)
        )));
    }
    let (context_warn, context_critical) = (
        setting(&merged, "context", "warnAt"),
        setting(&merged, "context", "criticalAt"),
    );
    if context_warn.as_f64() >= context_critical.as_f64() {
        return Err(SettingsError::Range(format!(
            "statusline context.warnAt ({}) must be below context.criticalAt ({}); set both when moving one",
            written(context_warn),
            written(context_critical)
        )));
    }
    let merged_rows: Vec<&str> = setting(&merged, "layout", "merge")
        .as_array()
        .map(|groups| {
            groups
                .iter()
                .filter_map(Value::as_array)
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        })
        .unwrap_or_default();
    let unmerged: Vec<&str> = strings_at(&merged, "layout", "rightAlign")
        .unwrap_or_default()
        .into_iter()
        .filter(|row| !merged_rows.contains(row))
        .collect();
    if !unmerged.is_empty() {
        return Err(SettingsError::Range(format!(
            "statusline layout.rightAlign names {}, which no group in layout.merge contains",
            unmerged.join(", ")
        )));
    }
    if setting(&merged, "layout", "forceMaxWidth") == &Value::Bool(true)
        && setting(&merged, "layout", "maxWidth").as_f64() == Some(0.0)
    {
        return Err(SettingsError::Range(
            "statusline layout.forceMaxWidth needs layout.maxWidth to be set".to_owned(),
        ));
    }
    Ok(merged)
}
