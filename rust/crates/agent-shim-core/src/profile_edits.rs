//! The edits a `profile set` makes to a configuration profile, each as the change to the profile's own fields: the object that is merged over the profile before it is validated and written. A field a change maps to `null` is removed by the write.

use serde_json::{Map, Value};

/// The categories a configuration layer may toggle: `secret` is absent by design.
const OVERRIDABLE_CATEGORIES: [&str; 4] = ["runtime", "history", "knowledge", "settings"];

/// Expands the `all` pseudo-category key, dropping `all` itself. `all: true` opens every overridable category except `runtime`, which holds live per-process state that must never be pooled; `all: false` closes every one, `runtime` included. A category named explicitly wins over the expansion.
pub fn expand_all_category_key(pairs: &Map<String, Value>) -> Map<String, Value> {
    let mut rest = pairs.clone();
    let Some(all) = rest.shift_remove("all") else {
        return rest;
    };
    let opens = all.as_bool().unwrap_or(false);
    let mut expanded = Map::new();
    for category in OVERRIDABLE_CATEGORIES {
        if !opens || category != "runtime" {
            expanded.insert(category.to_owned(), all.clone());
        }
    }
    expanded.extend(rest);
    expanded
}

fn object_of(profile: &Value, field: &str) -> Map<String, Value> {
    profile
        .get(field)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn change_of(field: &str, value: Value) -> Value {
    let mut change = Map::new();
    change.insert(field.to_owned(), value);
    Value::Object(change)
}

/// The `categories` change for `patch`, or the refusal when a key is not an overridable category.
pub fn categories_patch(existing: &Value, patch: &Map<String, Value>) -> Result<Value, String> {
    let expanded = expand_all_category_key(patch);
    for key in expanded.keys() {
        if !OVERRIDABLE_CATEGORIES.contains(&key.as_str()) {
            return Err(format!(
                "\"{key}\" is not a category a configuration profile may toggle (runtime, history, knowledge, settings)."
            ));
        }
    }
    let mut merged = object_of(existing, "categories");
    merged.extend(expanded);
    Ok(change_of("categories", Value::Object(merged)))
}

/// The `entries` change for `patch`: the profile's own entries with `patch` merged over them.
pub fn entries_patch(existing: &Value, patch: &Map<String, Value>) -> Value {
    let mut merged = object_of(existing, "entries");
    merged.extend(patch.clone());
    change_of("entries", Value::Object(merged))
}

/// The `launch` change for `patch`: the profile's own `launch` with `patch` merged over it, a `null` in `patch` removing that setting, and no `launch` at all (`null`) when every setting is cleared.
pub fn launch_patch(existing: &Value, patch: &Map<String, Value>) -> Value {
    let mut merged = object_of(existing, "launch");
    for (name, value) in patch {
        merged.insert(name.clone(), value.clone());
    }
    merged.retain(|_, value| !value.is_null());
    change_of(
        "launch",
        if merged.is_empty() {
            Value::Null
        } else {
            Value::Object(merged)
        },
    )
}

/// The `extends` and `description` change: a field left out of `patch` is kept, an empty list or `false` removes its field.
pub fn metadata_patch(patch: &Map<String, Value>) -> Value {
    let mut change = Map::new();
    if let Some(list) = patch.get("extends") {
        change.insert(
            "extends".to_owned(),
            match list.as_array() {
                Some(items) if items.is_empty() => Value::Null,
                _ => list.clone(),
            },
        );
    }
    if let Some(description) = patch.get("description") {
        change.insert(
            "description".to_owned(),
            if *description == Value::Bool(false) {
                Value::Null
            } else {
                description.clone()
            },
        );
    }
    Value::Object(change)
}

/// `profile` with `change` merged over its top-level fields, a `null` removing its field: what `applyPatch` writes.
pub fn merged(profile: &Value, change: &Value) -> Value {
    let mut next = profile.as_object().cloned().unwrap_or_default();
    for (field, value) in change.as_object().into_iter().flatten() {
        if value.is_null() {
            next.shift_remove(field);
        } else {
            next.insert(field.clone(), value.clone());
        }
    }
    Value::Object(next)
}
