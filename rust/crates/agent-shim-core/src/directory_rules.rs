//! Directory rules: the rules file as data, and the edits made to it. Each edit takes the whole rules document and returns the whole document it would write, or the text of the refusal.

use serde_json::{Map, Value};

use crate::model_refs::rename_account_model_refs;

fn rules_of(document: &Value) -> &[Value] {
    document
        .get("rules")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn with_rules(document: &Value, rules: Vec<Value>) -> Value {
    let mut next: Map<String, Value> = document.as_object().cloned().unwrap_or_default();
    next.insert("rules".to_owned(), Value::Array(rules));
    Value::Object(next)
}

fn path_of(rule: &Value) -> Option<&str> {
    rule.get("path").and_then(Value::as_str)
}

fn missing_target() -> String {
    "A directory rule must set at least one of --config-profile or --identity.".to_owned()
}

/// The rules with a new rule for `rule_path` added at the end, and that rule. Refused when neither a configuration profile nor an identity is given, and when a rule for that exact path exists.
pub fn add_directory_rule(
    current: &Value,
    rule_path: &str,
    config_profile: Option<&str>,
    identity: Option<&str>,
) -> Result<(Value, Value), String> {
    if config_profile.is_none() && identity.is_none() {
        return Err(missing_target());
    }
    if rules_of(current)
        .iter()
        .any(|rule| path_of(rule) == Some(rule_path))
    {
        return Err(format!(
            "A directory rule for path \"{rule_path}\" already exists. Use `agent-shim rule set` to change it."
        ));
    }
    let mut created = Map::new();
    created.insert("path".to_owned(), Value::String(rule_path.to_owned()));
    if let Some(profile) = config_profile {
        created.insert(
            "configProfile".to_owned(),
            Value::String(profile.to_owned()),
        );
    }
    if let Some(identity) = identity {
        created.insert("identity".to_owned(), Value::String(identity.to_owned()));
    }
    let created = Value::Object(created);
    let mut rules = rules_of(current).to_vec();
    rules.push(created.clone());
    Ok((with_rules(current, rules), created))
}

/// What an update does to one field of a rule: sets it, or removes it.
pub enum Change<'a> {
    Set(&'a str),
    Clear,
}

/// Whether `rule` still does anything: pins a profile or identity, or carries its own categories, entries or launch settings.
fn rule_has_effect(rule: &Value) -> bool {
    [
        "configProfile",
        "identity",
        "categories",
        "entries",
        "launch",
    ]
    .iter()
    .any(|field| rule.get(*field).is_some())
}

/// The rules with the rule for `rule_path` updated in place, keeping its position and every field not named, and that rule. Refused when no rule has that exact path, and when the update would leave a rule that does nothing.
pub fn update_directory_rule(
    current: &Value,
    rule_path: &str,
    config_profile: Option<Change>,
    identity: Option<Change>,
) -> Result<(Value, Value), String> {
    let Some(index) = rules_of(current)
        .iter()
        .position(|rule| path_of(rule) == Some(rule_path))
    else {
        return Err(not_found(rule_path));
    };
    let mut updated: Map<String, Value> = rules_of(current)[index]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (field, change) in [("configProfile", config_profile), ("identity", identity)] {
        match change {
            None => {}
            Some(Change::Set(value)) => {
                updated.insert(field.to_owned(), Value::String(value.to_owned()));
            }
            Some(Change::Clear) => {
                updated.shift_remove(field);
            }
        }
    }
    let updated = Value::Object(updated);
    if !rule_has_effect(&updated) {
        return Err(missing_target());
    }
    let mut rules = rules_of(current).to_vec();
    rules[index] = updated.clone();
    Ok((with_rules(current, rules), updated))
}

fn not_found(rule_path: &str) -> String {
    format!("No directory rule found for path \"{rule_path}\".")
}

/// The rules without the rule for `rule_path`. Refused when no rule has that exact path.
pub fn remove_directory_rule(current: &Value, rule_path: &str) -> Result<Value, String> {
    let kept: Vec<Value> = rules_of(current)
        .iter()
        .filter(|rule| path_of(rule) != Some(rule_path))
        .cloned()
        .collect();
    if kept.len() == rules_of(current).len() {
        return Err(not_found(rule_path));
    }
    Ok(with_rules(current, kept))
}

/// The rules with every pin to identity `from` pinned to `to` instead and every `acct:<from>/...` model ref in a rule's `models` block requalified, and the paths of the rules that changed. Nothing when no rule names `from`.
pub fn rename_identity_in_rules(
    document: &Value,
    from: &str,
    to: &str,
) -> Option<(Value, Vec<String>)> {
    let mut renamed_at: Vec<String> = Vec::new();
    let next: Vec<Value> = rules_of(document)
        .iter()
        .map(|rule| {
            let models = rule
                .get("models")
                .and_then(|models| rename_account_model_refs(models, from, to));
            let pinned = rule.get("identity").and_then(Value::as_str) == Some(from);
            if !pinned && models.is_none() {
                return rule.clone();
            }
            renamed_at.push(path_of(rule).unwrap_or_default().to_owned());
            let mut next: Map<String, Value> = rule.as_object().cloned().unwrap_or_default();
            if pinned {
                next.insert("identity".to_owned(), Value::String(to.to_owned()));
            }
            if let Some(models) = models {
                next.insert("models".to_owned(), models);
            }
            Value::Object(next)
        })
        .collect();
    (!renamed_at.is_empty()).then(|| (with_rules(document, next), renamed_at))
}
