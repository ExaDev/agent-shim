//! The model refs a `models` block names: `acct:<identity>/<model>` refs of an account, rewritten when an identity is renamed. Maps are as `serde_json` holds them, so a map's members come out in key order and a rename that makes two keys one keeps the later key's value.

use serde_json::{Map, Value};

/// The prefix of a model ref that names a model of an account (an identity).
const ACCOUNT_REF_PREFIX: &str = "acct:";

/// A model ref `acct:<from>/<model>` rewritten to `acct:<to>/<model>`. Any other ref is returned as it was.
fn rename_account_ref(reference: &str, from: &str, to: &str) -> String {
    let prefix = format!("{ACCOUNT_REF_PREFIX}{from}/");
    match reference.strip_prefix(&prefix) {
        Some(model) => format!("{ACCOUNT_REF_PREFIX}{to}/{model}"),
        None => reference.to_owned(),
    }
}

fn map_list(value: &Value, rename: &dyn Fn(&str) -> String) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map_or_else(|| item.clone(), |text| Value::String(rename(text)))
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The `models` block with every model ref in it replaced by `rename(ref)`: virtual models' members, tier pointers, prices, the visibility lists, the same and distinct assertions, and the names pinned into families. Anything else is returned as it was.
pub fn map_model_refs(models: &Value, rename: &dyn Fn(&str) -> String) -> Value {
    let Value::Object(block) = models else {
        return models.clone();
    };
    let mut renamed: Map<String, Value> = block.clone();
    if let Some(Value::Object(virtuals)) = block.get("virtual") {
        renamed.insert(
            "virtual".to_owned(),
            Value::Object(
                virtuals
                    .iter()
                    .map(|(name, definition)| {
                        let mapped = match definition {
                            Value::Object(fields) => {
                                let mut next = fields.clone();
                                if let Some(members) = fields.get("members") {
                                    next.insert("members".to_owned(), map_list(members, rename));
                                }
                                Value::Object(next)
                            }
                            other => other.clone(),
                        };
                        (name.clone(), mapped)
                    })
                    .collect(),
            ),
        );
    }
    if let Some(Value::Object(tiers)) = block.get("tiers") {
        renamed.insert(
            "tiers".to_owned(),
            Value::Object(
                tiers
                    .iter()
                    .map(|(tier, reference)| {
                        (
                            tier.clone(),
                            reference.as_str().map_or_else(
                                || reference.clone(),
                                |text| Value::String(rename(text)),
                            ),
                        )
                    })
                    .collect(),
            ),
        );
    }
    if let Some(Value::Object(prices)) = block.get("prices") {
        renamed.insert(
            "prices".to_owned(),
            Value::Object(
                prices
                    .iter()
                    .map(|(reference, price)| (rename(reference), price.clone()))
                    .collect(),
            ),
        );
    }
    for list in ["hide", "show"] {
        if let Some(refs) = block.get(list) {
            renamed.insert(list.to_owned(), map_list(refs, rename));
        }
    }
    if let Some(Value::Array(groups)) = block.get("same") {
        renamed.insert(
            "same".to_owned(),
            Value::Array(groups.iter().map(|group| map_list(group, rename)).collect()),
        );
    }
    if let Some(Value::Array(pairs)) = block.get("distinct") {
        renamed.insert(
            "distinct".to_owned(),
            Value::Array(pairs.iter().map(|pair| map_list(pair, rename)).collect()),
        );
    }
    if let Some(Value::Object(families)) = block.get("families") {
        renamed.insert(
            "families".to_owned(),
            Value::Object(
                families
                    .iter()
                    .map(|(key, settings)| {
                        let mapped = match settings {
                            Value::Object(fields) if fields.contains_key("names") => {
                                let mut next = fields.clone();
                                next.insert("names".to_owned(), map_list(&fields["names"], rename));
                                Value::Object(next)
                            }
                            other => other.clone(),
                        };
                        (key.clone(), mapped)
                    })
                    .collect(),
            ),
        );
    }
    Value::Object(renamed)
}

/// The `models` block with every `acct:<from>/...` ref requalified as `acct:<to>/...`, or nothing when no ref in it names `from`.
pub fn rename_account_model_refs(models: &Value, from: &str, to: &str) -> Option<Value> {
    let renamed = map_model_refs(models, &|reference| rename_account_ref(reference, from, to));
    (renamed != *models).then_some(renamed)
}
