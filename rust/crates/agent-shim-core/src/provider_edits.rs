//! The definition a `provider add` or `provider update` produces before it is validated and written: the refusals an option that does not fit the provider's kind raises, and the candidate object assembled from the input and, for an update, the existing definition. A setting that is absent is left out of the candidate, as the written file leaves it.

use serde_json::{Map, Value};

fn present<'a>(input: &'a Value, field: &str) -> Option<&'a Value> {
    input.get(field).filter(|value| !value.is_null())
}

fn is_empty_object(value: Option<&Value>) -> bool {
    value.is_none_or(|value| value.as_object().is_none_or(Map::is_empty))
}

/// Whether a codex settings block says nothing at all.
fn is_empty_codex(config: Option<&Value>) -> bool {
    let Some(config) = config.filter(|config| !config.is_null()) else {
        return true;
    };
    ["defaultModel", "effort", "login"]
        .iter()
        .all(|field| present(config, field).is_none())
        && is_empty_object(config.get("models"))
}

/// Whether an antigravity settings block says nothing at all.
fn is_empty_antigravity(config: Option<&Value>) -> bool {
    let Some(config) = config.filter(|config| !config.is_null()) else {
        return true;
    };
    [
        "mode",
        "defaultModel",
        "effort",
        "degradeDownTiers",
        "cloud",
        "local",
    ]
    .iter()
    .all(|field| present(config, field).is_none())
        && is_empty_object(config.get("models"))
}

fn is_empty_map(value: Option<&Value>) -> bool {
    value.is_none_or(|value| value.as_object().is_none_or(Map::is_empty))
}

fn is_empty_list(value: Option<&Value>) -> bool {
    value.is_none_or(|value| value.as_array().is_none_or(Vec::is_empty))
}

fn insert_if_present(into: &mut Map<String, Value>, input: &Value, field: &str) {
    if let Some(value) = present(input, field) {
        into.insert(field.to_owned(), value.clone());
    }
}

/// The definition `provider add` validates for `input`, or the refusal text of an option that does not fit the kind.
pub fn add_provider_candidate(input: &Value) -> Result<Value, String> {
    let kind = present(input, "kind")
        .and_then(Value::as_str)
        .unwrap_or("http");
    let has = |field: &str| present(input, field).is_some();
    let refuse = |text: &str| Err(text.to_owned());
    if kind == "codex" && has("baseUrl") {
        return refuse(
            "A codex provider has no base URL: the launcher points its sessions at the front-door daemon. Drop --base-url.",
        );
    }
    if kind == "antigravity" && has("baseUrl") {
        return refuse(
            "An antigravity provider has no base URL: the launcher points its sessions at the front-door daemon. Drop --base-url.",
        );
    }
    if kind == "router" && has("baseUrl") {
        return refuse(
            "A router provider has no base URL: it resolves each request's model name through the models block. Drop --base-url.",
        );
    }
    if kind == "http" && !has("baseUrl") {
        return refuse("An http provider needs --base-url.");
    }
    let sources_given = input
        .get("sources")
        .and_then(Value::as_array)
        .is_some_and(|sources| !sources.is_empty());
    if kind == "router" && (sources_given || has("target") || has("env") || has("pickerModels")) {
        return refuse(
            "A router provider has no credential, env or picker models of its own: the models block's targets carry their own.",
        );
    }
    if kind != "http" && kind != "router" && has("catalogue") {
        return refuse("A model catalogue applies only to an http provider.");
    }
    if kind != "http" && has("connectTimeoutMs") {
        return refuse(
            "A connect timeout applies only to an http provider, the one kind that dials a base URL.",
        );
    }
    if kind != "http" && has("serverTools") {
        return refuse("The server-tools setting applies only to an http provider.");
    }
    if kind != "http" && has("toolReferences") {
        return refuse("The tool-references setting applies only to an http provider.");
    }
    if kind != "codex" && !is_empty_codex(input.get("codex")) {
        return refuse("Codex settings apply only to a codex provider (--kind codex).");
    }
    if kind != "antigravity" && !is_empty_antigravity(input.get("antigravity")) {
        return refuse(
            "Antigravity settings apply only to an antigravity provider (--kind antigravity).",
        );
    }
    let display_name = input.get("displayName").cloned().unwrap_or(Value::Null);
    let mut shared = Map::new();
    shared.insert("displayName".to_owned(), display_name.clone());
    let mut credential = Map::new();
    credential.insert(
        "sources".to_owned(),
        input.get("sources").cloned().unwrap_or(Value::Null),
    );
    insert_if_present(&mut credential, input, "target");
    shared.insert("credential".to_owned(), Value::Object(credential));
    if !is_empty_map(input.get("env")) {
        shared.insert("env".to_owned(), input["env"].clone());
    }
    if !is_empty_list(input.get("pickerModels")) {
        shared.insert("pickerModels".to_owned(), input["pickerModels"].clone());
    }
    let mut candidate = Map::new();
    match kind {
        "router" => {
            candidate.insert("kind".to_owned(), json_text(kind));
            candidate.insert("displayName".to_owned(), display_name);
        }
        "codex" | "antigravity" => {
            candidate.insert("kind".to_owned(), json_text(kind));
            candidate.extend(shared);
            if !(if kind == "codex" {
                is_empty_codex(input.get("codex"))
            } else {
                is_empty_antigravity(input.get("antigravity"))
            }) {
                candidate.insert(kind.to_owned(), input[kind].clone());
            }
        }
        _ => {
            candidate.extend(shared);
            candidate.insert(
                "baseUrl".to_owned(),
                input.get("baseUrl").cloned().unwrap_or(Value::Null),
            );
            for field in [
                "connectTimeoutMs",
                "catalogue",
                "serverTools",
                "toolReferences",
            ] {
                insert_if_present(&mut candidate, input, field);
            }
        }
    }
    Ok(Value::Object(candidate))
}

/// Sets `key` to `value` where it stands, or puts it last when it is new, and takes it out when `value` is `None`.
fn set_or_remove(candidate: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    match value {
        Some(value) => {
            candidate.insert(key.to_owned(), value);
        }
        None => {
            candidate.shift_remove(key);
        }
    }
}

fn json_text(text: &str) -> Value {
    Value::String(text.to_owned())
}

/// The keys of `extra` laid over `base`, a `null` or absent value in `extra` leaving the base's.
fn laid_over(base: Option<&Value>, extra: Option<&Value>) -> Map<String, Value> {
    let mut merged = base.and_then(Value::as_object).cloned().unwrap_or_default();
    for (key, value) in extra.and_then(Value::as_object).into_iter().flatten() {
        merged.insert(key.clone(), value.clone());
    }
    merged
}

/// The settings block of a codex or antigravity provider after an update: the existing block with the input's fields laid over it, and the `models` entries merged per tier.
fn merged_settings(existing: Option<&Value>, input: Option<&Value>) -> Value {
    let mut merged = laid_over(existing, input);
    let had_models = existing.and_then(|block| block.get("models")).is_some()
        || input.and_then(|block| block.get("models")).is_some();
    if had_models {
        merged.insert(
            "models".to_owned(),
            Value::Object(laid_over(
                existing.and_then(|block| block.get("models")),
                input.and_then(|block| block.get("models")),
            )),
        );
    }
    Value::Object(merged)
}

fn names(list: Option<&Value>) -> Vec<String> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

/// The definition `provider update` validates for `existing` changed by `input`, or the refusal text of an option that does not fit the kind.
pub fn update_provider_candidate(
    existing: &Value,
    name: &str,
    input: &Value,
) -> Result<Value, String> {
    let kind = present(existing, "kind")
        .and_then(Value::as_str)
        .unwrap_or("http");
    let (codex, antigravity, router) = (kind == "codex", kind == "antigravity", kind == "router");
    let has = |field: &str| present(input, field).is_some();
    let refuse = |text: String| Err(text);
    if codex && has("baseUrl") {
        return refuse(format!(
            "Provider \"{name}\" is a codex provider, which has no base URL."
        ));
    }
    if antigravity && has("baseUrl") {
        return refuse(format!(
            "Provider \"{name}\" is an antigravity provider, which has no base URL."
        ));
    }
    if kind != "http" && has("connectTimeoutMs") {
        return refuse(format!(
            "Provider \"{name}\" is not an http provider; a connect timeout applies only to an http provider, the one kind that dials a base URL."
        ));
    }
    if (codex || antigravity) && has("catalogue") && input["catalogue"] != Value::Bool(false) {
        return refuse(format!(
            "Provider \"{name}\" is not an http provider; a model catalogue applies only to an http provider."
        ));
    }
    if (codex || antigravity || router) && has("serverTools") {
        return refuse(format!(
            "Provider \"{name}\" is not an http provider; the server-tools setting applies only to an http provider."
        ));
    }
    if (codex || antigravity || router) && has("toolReferences") {
        return refuse(format!(
            "Provider \"{name}\" is not an http provider; the tool-references setting applies only to an http provider."
        ));
    }
    if !codex && !is_empty_codex(input.get("codex")) {
        return refuse(format!(
            "Provider \"{name}\" is not a codex provider; codex settings apply only to a codex provider."
        ));
    }
    if !antigravity && !is_empty_antigravity(input.get("antigravity")) {
        return refuse(format!(
            "Provider \"{name}\" is not an antigravity provider; antigravity settings apply only to an antigravity provider."
        ));
    }
    let unset = names(input.get("unsetEnv"));
    let mut env = laid_over(
        if router { None } else { existing.get("env") },
        input.get("env"),
    );
    env.retain(|key, _| !unset.contains(key));
    let unset_picker = names(input.get("unsetPickerModels"));
    let added: Vec<&Value> = input
        .get("pickerModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let model_of = |entry: &Value| {
        entry
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    // The last entry given for a model wins, and keeps the position of the first.
    let mut added_unique: Vec<&Value> = Vec::new();
    for entry in &added {
        match added_unique
            .iter_mut()
            .find(|known| model_of(known) == model_of(entry))
        {
            Some(slot) => *slot = entry,
            None => added_unique.push(entry),
        }
    }
    let existing_picker: Vec<&Value> = if router {
        Vec::new()
    } else {
        existing
            .get("pickerModels")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .collect()
    };
    let mut picker: Vec<Value> = existing_picker
        .iter()
        .filter(|entry| !model_of(entry).is_some_and(|model| unset_picker.contains(&model)))
        .map(|entry| {
            added_unique
                .iter()
                .find(|new| model_of(new) == model_of(entry))
                .map_or_else(|| (*entry).clone(), |new| (*new).clone())
        })
        .collect();
    picker.extend(
        added_unique
            .iter()
            .filter(|entry| {
                !existing_picker
                    .iter()
                    .any(|kept| model_of(kept) == model_of(entry))
            })
            .map(|entry| (*entry).clone()),
    );
    let mut shared = Map::new();
    if let Some(display_name) = present(input, "displayName") {
        shared.insert("displayName".to_owned(), display_name.clone());
    }
    if !router {
        let existing_credential = existing.get("credential");
        let mut credential = Map::new();
        credential.insert(
            "sources".to_owned(),
            present(input, "sources")
                .or_else(|| existing_credential.and_then(|c| c.get("sources")))
                .cloned()
                .unwrap_or(Value::Null),
        );
        if let Some(target) = present(input, "target")
            .or_else(|| existing_credential.and_then(|c| present(c, "target")))
        {
            credential.insert("target".to_owned(), target.clone());
        }
        let cache = match input.get("cache") {
            None | Some(Value::Null) => existing_credential
                .and_then(|c| present(c, "cache"))
                .cloned(),
            Some(Value::Bool(false)) => None,
            Some(cache) => Some(cache.clone()),
        };
        if let Some(cache) = cache {
            credential.insert("cache".to_owned(), cache);
        }
        shared.insert("credential".to_owned(), Value::Object(credential));
    }
    let mut candidate: Map<String, Value> = if router {
        let mut base = Map::new();
        base.insert("kind".to_owned(), json_text("router"));
        base
    } else {
        existing.as_object().cloned().unwrap_or_default()
    };
    // A key the provider already holds keeps its place and a new one goes last, as the file is written from the existing definition with the changes laid over it.
    candidate.extend(shared);
    set_or_remove(
        &mut candidate,
        "env",
        (!env.is_empty()).then(|| Value::Object(env)),
    );
    set_or_remove(
        &mut candidate,
        "pickerModels",
        (!picker.is_empty()).then(|| Value::Array(picker)),
    );
    if codex {
        let block = merged_settings(existing.get("codex"), input.get("codex"));
        set_or_remove(
            &mut candidate,
            "codex",
            (!is_empty_codex(Some(&block))).then_some(block),
        );
    } else if antigravity {
        let block = merged_settings(existing.get("antigravity"), input.get("antigravity"));
        set_or_remove(
            &mut candidate,
            "antigravity",
            (!is_empty_antigravity(Some(&block))).then_some(block),
        );
    } else if !router {
        for (field, replaced) in [
            ("catalogue", "catalogue"),
            ("connectTimeoutMs", "connectTimeoutMs"),
        ] {
            match input.get(replaced) {
                None | Some(Value::Null) => {}
                Some(Value::Bool(false)) => {
                    candidate.shift_remove(field);
                }
                Some(value) => {
                    candidate.insert(field.to_owned(), value.clone());
                }
            }
        }
        for field in ["serverTools", "toolReferences", "baseUrl"] {
            insert_if_present(&mut candidate, input, field);
        }
    }
    Ok(Value::Object(candidate))
}
