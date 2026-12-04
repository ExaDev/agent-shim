//! Cascade phase one: the ordered layers folded into the categories, the sharing rules, the launch settings and the models block they leave.

use serde_json::{Map, Value, json};

use super::matching::{
    EntryKeyReason, Matcher, RankedRule, canonicalise_entry_key, compare_specificity,
    compile_matcher,
};
use super::types::{Diagnostic, Layer, Severity};
use crate::statusline_settings::{SettingsError, check_layer, merge_statusline_settings};

/// The categories a layer may open or close; `secret` is never one of them.
pub const OVERRIDABLE_CATEGORIES: [&str; 4] = ["runtime", "history", "knowledge", "settings"];

/// The tiers of Claude models a configuration may point at a model.
pub const CLAUDE_TIERS: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

/// An entries key compiled into a rule over paths relative to `~/.claude`.
pub struct CompiledRule {
    pub raw_key: String,
    pub declared_category: &'static str,
    pub canonical_pattern: String,
    pub value: bool,
    pub when: Option<Value>,
    pub layer: i64,
    pub ordinal: i64,
    pub is_exact: bool,
    pub literal_prefix: String,
    pub segment_count: usize,
    pub matcher: Matcher,
}

impl CompiledRule {
    pub fn ranked(&self) -> RankedRule<'_> {
        RankedRule {
            canonical_pattern: &self.canonical_pattern,
            layer: self.layer,
            ordinal: self.ordinal,
            is_exact: self.is_exact,
            literal_prefix: &self.literal_prefix,
            segment_count: self.segment_count,
        }
    }

    /// The rule as a case sees it: every member but the matcher.
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("rawKey".to_owned(), json!(self.raw_key));
        object.insert("declaredCategory".to_owned(), json!(self.declared_category));
        object.insert("canonicalPattern".to_owned(), json!(self.canonical_pattern));
        object.insert("value".to_owned(), json!(self.value));
        if let Some(when) = &self.when {
            object.insert("when".to_owned(), when.clone());
        }
        object.insert("layer".to_owned(), json!(self.layer));
        object.insert("ordinal".to_owned(), json!(self.ordinal));
        object.insert("isExact".to_owned(), json!(self.is_exact));
        object.insert("literalPrefix".to_owned(), json!(self.literal_prefix));
        object.insert("segmentCount".to_owned(), json!(self.segment_count));
        Value::Object(object)
    }
}

/// The result of folding the layers.
pub struct Flattened {
    /// The last value each overridable category was set to, in the order the categories were first set. Categories no layer touched are absent.
    pub categories: Vec<(String, bool)>,
    /// One rule per canonical pattern, a later layer having replaced an earlier rule for the same pattern where it first stood.
    pub rules: Vec<(String, CompiledRule)>,
    /// The launch flags, the last layer winning per field.
    pub launch: Map<String, Value>,
    pub models: Option<Value>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Flattened {
    /// What a case sees of the result: the maps as lists of pairs in insertion order.
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "categories".to_owned(),
            Value::Array(
                self.categories
                    .iter()
                    .map(|(name, value)| json!([name, value]))
                    .collect(),
            ),
        );
        object.insert(
            "rules".to_owned(),
            Value::Array(
                self.rules
                    .iter()
                    .map(|(pattern, rule)| json!([pattern, rule.to_json()]))
                    .collect(),
            ),
        );
        object.insert("launch".to_owned(), Value::Object(self.launch.clone()));
        if let Some(models) = &self.models {
            object.insert("models".to_owned(), models.clone());
        }
        object.insert(
            "diagnostics".to_owned(),
            Value::Array(self.diagnostics.iter().map(Diagnostic::to_json).collect()),
        );
        Value::Object(object)
    }
}

/// The launch flags a layer may set, each replacing what a shallower layer set. The statusline is the one that merges key by key instead.
const LAUNCH_FLAGS: [&str; 10] = [
    "skipPermissions",
    "remoteControl",
    "provider",
    "headroom",
    "trackUsage",
    "claudeVersion",
    "delay",
    "pause",
    "explain",
    "proxyBypass",
];

fn is_vacuous_when(when: Option<&Value>) -> bool {
    when.and_then(Value::as_object)
        .is_some_and(|object| !object.contains_key("kind") && object.is_empty())
}

/// The keys of a layer's entries in the order they were written: those `entry_order` names that are present first, then any that remain.
fn ordered_keys(layer: &Layer) -> Vec<String> {
    let Some(entries) = layer.entries.as_ref().and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut remaining: Vec<&String> = entries.keys().collect();
    let mut ordered: Vec<String> = Vec::new();
    for key in layer.entry_order.iter().flatten() {
        if let Some(at) = remaining.iter().position(|present| *present == key) {
            ordered.push(key.clone());
            remaining.remove(at);
        }
    }
    ordered.extend(remaining.into_iter().cloned());
    ordered
}

/// Folds the ordered layers once, each layer's categories, launch settings, models and entries over what the earlier ones left. The rules are keyed by the canonical pattern, so two spellings of one key collapse into one rule. A key written under `secret/` is refused with its own diagnostic and contributes no rule.
pub fn flatten_layers(layers: &[Layer], home: &str) -> Result<Flattened, SettingsError> {
    let mut flattened = Flattened {
        categories: Vec::new(),
        rules: Vec::new(),
        launch: Map::new(),
        models: None,
        diagnostics: Vec::new(),
    };
    for layer in layers {
        if let Some(categories) = layer.categories.as_ref().and_then(Value::as_object) {
            for (name, value) in categories {
                let Some(value) = value
                    .as_bool()
                    .filter(|_| OVERRIDABLE_CATEGORIES.contains(&name.as_str()))
                else {
                    continue;
                };
                match flattened
                    .categories
                    .iter_mut()
                    .find(|(known, _)| known == name)
                {
                    Some(entry) => entry.1 = value,
                    None => flattened.categories.push((name.clone(), value)),
                }
            }
        }
        if let Some(launch) = layer.launch.as_ref().and_then(Value::as_object) {
            for flag in LAUNCH_FLAGS {
                if let Some(value) = launch.get(flag) {
                    flattened.launch.insert(flag.to_owned(), value.clone());
                }
            }
            if let Some(statusline) = launch.get("statusline") {
                // Each key is its own setting: a layer that sets only the labels leaves a shallower layer's thresholds alone, in every group.
                let merged =
                    merge_statusline_settings(flattened.launch.get("statusline"), statusline);
                flattened
                    .launch
                    .insert("statusline".to_owned(), check_layer(&merged)?);
            }
        }
        if let Some(models) = &layer.models {
            flattened.models = merge_models(flattened.models.as_ref(), models);
        }
        let Some(entries) = layer.entries.as_ref().and_then(Value::as_object) else {
            continue;
        };
        for (ordinal, raw_key) in ordered_keys(layer).iter().enumerate() {
            let Some(value) = entries.get(raw_key) else {
                continue;
            };
            let canonical = match canonicalise_entry_key(raw_key, home) {
                Ok(canonical) => canonical,
                Err(error) => {
                    let code = if error.reason == EntryKeyReason::UnrootedProjectPath {
                        "UNROOTED_PROJECT_PATH"
                    } else {
                        "MALFORMED_ENTRY_KEY"
                    };
                    flattened.diagnostics.push(Diagnostic {
                        code,
                        severity: Severity::Error,
                        message: error.message,
                        subject: Some(raw_key.clone()),
                        layer: Some(layer.id),
                    });
                    continue;
                }
            };
            if canonical.declared_category == "secret" {
                flattened.diagnostics.push(Diagnostic {
                    code: "SECRET_ENTRY_KEY",
                    severity: Severity::Error,
                    message: format!("Entry key \"{raw_key}\" targets the secret category, which no configuration layer may override. Credentials and config backups are never shared with any identity, and this key is ignored entirely."),
                    subject: Some(raw_key.clone()),
                    layer: Some(layer.id),
                });
                continue;
            }
            let (rule_value, when) = match value {
                Value::Bool(flag) => (*flag, None),
                other => (
                    other.get("value").and_then(Value::as_bool).unwrap_or(false),
                    other.get("when").cloned(),
                ),
            };
            if is_vacuous_when(when.as_ref()) {
                flattened.diagnostics.push(Diagnostic {
                    code: "EMPTY_WHEN",
                    severity: Severity::Warning,
                    message: format!("Entry key \"{raw_key}\" carries an empty \"when\" object, which is vacuously true and has no effect."),
                    subject: Some(raw_key.clone()),
                    layer: Some(layer.id),
                });
            }
            let pattern = canonical.canonical_pattern;
            let rule = CompiledRule {
                raw_key: raw_key.clone(),
                declared_category: canonical.declared_category,
                canonical_pattern: pattern.clone(),
                value: rule_value,
                when,
                layer: layer.id,
                ordinal: i64::try_from(ordinal).unwrap_or(i64::MAX),
                is_exact: super::matching::is_exact_pattern(&pattern),
                literal_prefix: super::matching::literal_prefix_of(&pattern).to_owned(),
                segment_count: pattern
                    .split('/')
                    .filter(|segment| !segment.is_empty())
                    .count(),
                matcher: compile_matcher(&pattern),
            };
            match flattened
                .rules
                .iter_mut()
                .find(|(known, _)| *known == pattern)
            {
                Some(slot) => slot.1 = rule,
                None => flattened.rules.push((pattern, rule)),
            }
        }
    }
    Ok(flattened)
}

/// Every compiled rule that matches `relative_path`, most specific first.
pub fn matching_rules<'a>(flattened: &'a Flattened, relative_path: &str) -> Vec<&'a CompiledRule> {
    let mut matches: Vec<&CompiledRule> = flattened
        .rules
        .iter()
        .map(|(_, rule)| rule)
        .filter(|rule| rule.matcher.is_match(relative_path))
        .collect();
    matches.sort_by(|a, b| compare_specificity(&b.ranked(), &a.ranked()).cmp(&0));
    matches
}

fn object_of<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Map<String, Value>> {
    value?.get(key)?.as_object()
}

/// A map a layer edits: the inherited definitions its own names do not touch, then its own that are not null (a null removes an inherited one).
fn merged_definitions(
    current: Option<&Map<String, Value>>,
    layer: &Map<String, Value>,
) -> Map<String, Value> {
    let mut merged = Map::new();
    for (name, definition) in current.into_iter().flatten() {
        if !layer.contains_key(name) {
            merged.insert(name.clone(), definition.clone());
        }
    }
    for (name, definition) in layer {
        if !definition.is_null() {
            merged.insert(name.clone(), definition.clone());
        }
    }
    merged
}

fn list_of(value: Option<&Value>) -> Vec<Value> {
    value.and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Merges one layer's models into the accumulated block: every definition the layer names is set (or, when null, removed), `hide` and `show` replace what shallower layers listed, and identity assertions accumulate across layers.
fn merge_models(current: Option<&Value>, layer: &Value) -> Option<Value> {
    let mut pieces: Map<String, Value> = current
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(spaces) = layer.get("pickerLabelSpaces") {
        pieces.insert("pickerLabelSpaces".to_owned(), spaces.clone());
    }
    for key in ["virtual", "prices", "families"] {
        if let Some(edits) = layer.get(key).and_then(Value::as_object) {
            pieces.insert(
                key.to_owned(),
                Value::Object(merged_definitions(object_of(current, key), edits)),
            );
        }
    }
    if let Some(edits) = layer.get("tiers").and_then(Value::as_object) {
        let mut tiers = Map::new();
        for tier in CLAUDE_TIERS {
            let inherited = object_of(current, "tiers").and_then(|held| held.get(tier));
            match edits.get(tier) {
                Some(reference) if !reference.is_null() => {
                    tiers.insert(tier.to_owned(), reference.clone());
                }
                None => {
                    if let Some(inherited) = inherited {
                        tiers.insert(tier.to_owned(), inherited.clone());
                    }
                }
                Some(_) => {}
            }
        }
        pieces.insert("tiers".to_owned(), Value::Object(tiers));
    }
    for key in ["hide", "show"] {
        if let Some(list) = layer.get(key) {
            pieces.insert(key.to_owned(), list.clone());
        }
    }
    if let Some(groups) = layer.get("same").and_then(Value::as_array) {
        let mut same = list_of(current.and_then(|held| held.get("same")));
        let known = same.clone();
        same.extend(
            groups
                .iter()
                .filter(|group| !known.contains(group))
                .cloned(),
        );
        pieces.insert("same".to_owned(), Value::Array(same));
    }
    if let Some(pairs) = layer.get("distinct").and_then(Value::as_array) {
        let mut distinct = list_of(current.and_then(|held| held.get("distinct")));
        let known = distinct.clone();
        distinct.extend(pairs.iter().filter(|pair| !known.contains(pair)).cloned());
        pieces.insert("distinct".to_owned(), Value::Array(distinct));
    }
    // A block that holds nothing is dropped: an empty map or list stands for no setting.
    let merged: Map<String, Value> = pieces
        .into_iter()
        .filter(|(key, value)| match key.as_str() {
            "pickerLabelSpaces" => true,
            _ => match value {
                Value::Object(map) => !map.is_empty(),
                Value::Array(list) => !list.is_empty(),
                _ => true,
            },
        })
        .collect();
    (!merged.is_empty()).then_some(Value::Object(merged))
}
