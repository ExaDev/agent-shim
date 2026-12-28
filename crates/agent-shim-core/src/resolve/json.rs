//! How the resolver reads its inputs from JSON and writes its results as JSON, in one place: the conformance harness and the wasm binding both call these, so the two cannot disagree on what a cascade input, a set of entry facts or a profile loader is.

use serde_json::Value;

use crate::statusline_settings::SettingsError;

use super::{decide, extends, flatten, pipeline, reconcile, types, walk, walk_policy};

/// A configuration source as a case gives it: `{ config, entryOrder?, filepath }`, or `{ rule, entryOrder?, filepath }` for a directory rule.
pub fn config_source(value: &Value, key: &str) -> Option<walk::ConfigSource> {
    Some(walk::ConfigSource {
        config: value.get(key)?.clone(),
        entry_order: value
            .get("entryOrder")
            .and_then(Value::as_array)
            .map(|order| {
                order
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect()
            }),
        filepath: value.get("filepath")?.as_str()?.to_owned(),
    })
}

/// The cascade input a case gives, over the loader for its profiles.
pub fn cascade_input<'a>(spec: &Value, load: extends::ProfileLoader<'a>) -> walk::CascadeInput<'a> {
    walk::CascadeInput {
        global_config: spec
            .get("globalConfig")
            .and_then(|global| config_source(global, "config")),
        base_config_profile: spec["baseConfigProfile"].as_str().map(str::to_owned),
        load_profile: load,
        levels: spec["levels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|level| {
                Some(walk::DirectoryLevel {
                    dir: level["dir"].as_str()?.to_owned(),
                    portable: level
                        .get("portable")
                        .and_then(|source| config_source(source, "config")),
                    rules: level["rules"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|rule| config_source(rule, "rule"))
                        .collect(),
                    portable_local: level
                        .get("portableLocal")
                        .and_then(|source| config_source(source, "config")),
                })
            })
            .collect(),
        cli_override: spec.get("cliOverride").map(|overrides| walk::CliOverride {
            categories: overrides.get("categories").cloned(),
            entries: overrides.get("entries").cloned(),
            entry_order: overrides
                .get("entryOrder")
                .and_then(Value::as_array)
                .map(|order| {
                    order
                        .iter()
                        .filter_map(|name| name.as_str().map(str::to_owned))
                        .collect()
                }),
            launch: overrides.get("launch").cloned(),
        }),
    }
}

/// The entry facts a case gives: the clock, the repository, the environment and the entries in the order listed.
pub fn entry_facts(value: &Value) -> Option<decide::EntryFacts> {
    Some(decide::EntryFacts {
        now_ms: value["nowMs"].as_f64()?,
        home: value["home"].as_str()?.to_owned(),
        branch: value["branch"].as_str().map(str::to_owned),
        branch_detached: value["branchDetached"].as_bool(),
        env: value["env"]
            .as_object()?
            .iter()
            .filter_map(|(name, text)| Some((name.clone(), text.as_str()?.to_owned())))
            .collect(),
        entries: value["entries"]
            .as_array()?
            .iter()
            .map(|pair| {
                let fact = pair.get(1)?;
                Some((
                    pair.get(0)?.as_str()?.to_owned(),
                    decide::EntryFact {
                        latest_mtime_ms: fact["latestMtimeMs"].as_f64()?,
                        total_size_bytes: fact["totalSizeBytes"].as_f64()?,
                        value: fact.clone(),
                    },
                ))
            })
            .collect::<Option<_>>()?,
    })
}

/// One profile as the JSON `{ profile, entryOrder?, filepath? }` gives it, or None without a `profile`.
pub fn profile_source(entry: &Value) -> Option<extends::ProfileSource> {
    Some(extends::ProfileSource {
        profile: entry.get("profile")?.clone(),
        entry_order: entry
            .get("entryOrder")
            .and_then(Value::as_array)
            .map(|order| {
                order
                    .iter()
                    .filter_map(|key| key.as_str().map(str::to_owned))
                    .collect()
            }),
        filepath: entry
            .get("filepath")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// A loader over the profiles a case holds, each as `{ profile, entryOrder?, filepath? }` under its name.
pub fn profile_loader(held: &Value) -> impl Fn(&str) -> Option<extends::ProfileSource> + '_ {
    move |name| profile_source(held.get(name)?)
}

/// The assembled cascade as JSON: `{ layers, diagnostics, identityPin?, directoryConfigProfile? }`.
pub fn assembled_cascade_json(assembled: &walk::AssembledCascade) -> Value {
    let mut result = serde_json::json!({
        "layers": assembled.layers.iter().map(types::Layer::to_json).collect::<Vec<_>>(),
        "diagnostics": assembled.diagnostics.iter().map(types::Diagnostic::to_json).collect::<Vec<_>>(),
    });
    if let Some(pin) = &assembled.identity_pin {
        result["identityPin"] = serde_json::json!(pin);
    }
    if let Some(profile) = &assembled.directory_config_profile {
        result["directoryConfigProfile"] = serde_json::json!(profile);
    }
    result
}

/// The layers a JSON list gives, or None when the list or one of its layers is malformed.
pub fn layers_from_json(value: &Value) -> Option<Vec<types::Layer>> {
    value
        .as_array()?
        .iter()
        .map(types::Layer::from_json)
        .collect()
}

/// Runs the whole pipeline over the JSON a caller gives and returns the state, or None when `spec` or `facts` is malformed.
///
/// `spec` is the cascade (`globalConfig`, `baseConfigProfile`, `levels`, `cliOverride`), `facts` the entry facts with the `claudeHome` the farm links into, and `classification` the `{ defaults, overlay? }` the entries are classified against, the shipped map when absent.
pub fn resolve_decisions_state(
    spec: &Value,
    facts: &Value,
    classification: Option<&Value>,
    load: extends::ProfileLoader<'_>,
) -> Option<Result<pipeline::ResolvedState, SettingsError>> {
    let cascade = cascade_input(spec, load);
    let facts_held = entry_facts(facts)?;
    let shipped = crate::classify::shipped_map();
    let defaults =
        classification.map_or(&shipped, |given| given.get("defaults").unwrap_or(&shipped));
    let overlay = classification.and_then(|given| given.get("overlay"));
    let input = pipeline::ResolveDecisionsInput {
        facts: &facts_held,
        claude_home: facts.get("claudeHome")?.as_str()?,
        cascade: &cascade,
        defaults,
        overlay,
    };
    Some(pipeline::resolve_decisions(&input))
}

/// The reconciliation plan for the farm and canonical listings a case gives, or None when a listing is malformed.
///
/// `given` is `{ manifest?, farmListing, canonicalListing }`; only the manifest's `materialised` list is read, and a manifest that is absent means the previous resync's was missing or unusable.
pub fn reconciliation_plan(given: &Value) -> Option<reconcile::ReconciliationPlan> {
    let listing = |key: &str| -> Option<Vec<reconcile::ListingEntry>> {
        given
            .get(key)?
            .as_array()?
            .iter()
            .map(reconcile::ListingEntry::from_json)
            .collect()
    };
    let recorded: Option<Vec<String>> = given
        .get("manifest")
        .filter(|manifest| !manifest.is_null())
        .map(|manifest| {
            manifest["materialised"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|rel| rel.as_str().map(str::to_owned))
                .collect()
        });
    Some(reconcile::plan_reconciliation(
        recorded.as_deref(),
        &listing("farmListing")?,
        &listing("canonicalListing")?,
    ))
}

/// The linearised `extends` chain of `root` as `{ order, diagnostics }`.
pub fn linearised_profiles_json(root: &str, load: extends::ProfileLoader<'_>) -> Value {
    let linearised = extends::linearise_profile(root, load);
    serde_json::json!({
        "order": linearised.order,
        "diagnostics": linearised.diagnostics.iter().map(types::Diagnostic::to_json).collect::<Vec<_>>(),
    })
}

/// The walk policy a cascade gives: the cascade assembled and flattened inside the crate, its rules handed to the policy, so no rule crosses a boundary. `spec` is the cascade input as for `cascade_input`.
pub fn descend_policy_for(
    spec: &Value,
    home: &str,
    load: extends::ProfileLoader<'_>,
) -> Result<walk_policy::DescendPolicy, SettingsError> {
    let assembled = walk::assemble_cascade(&cascade_input(spec, load));
    let flattened = flatten::flatten_layers(&assembled.layers, home)?;
    Ok(walk_policy::descend_policy(
        flattened.rules.into_iter().map(|(_, rule)| rule).collect(),
    ))
}

/// The classification of `names` as JSON: `{ classification, unclassified }`, the classification as `[name, category or null]` pairs in the order the names were given.
///
/// `options` is `{ defaults?, overlay? }`: the category map the names are classified against, the shipped one when absent, and a local overlay of the user's own answers.
pub fn classification_json(names: &[String], options: &Value) -> Value {
    let shipped = crate::classify::shipped_map();
    let defaults = options.get("defaults").unwrap_or(&shipped);
    let overlay = options.get("overlay").filter(|overlay| !overlay.is_null());
    let classified = crate::classify::classify_entries(names, defaults, overlay);
    serde_json::json!({
        "classification": classified
            .classification
            .iter()
            .map(|(name, category)| serde_json::json!([name, category]))
            .collect::<Vec<_>>(),
        "unclassified": classified.unclassified,
    })
}
