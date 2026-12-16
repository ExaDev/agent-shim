//! `/model` picker row generation for single providers (`http`, `codex`, `antigravity`) and multi-provider routing.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::antigravity_core::translate::{AUTO_ALIAS, resolve_antigravity_config};
use crate::codex_core::translate::resolve_codex_config;
use crate::doctor::checks::expand_members;
use crate::families::{
    FAMILY_PREFIX, account_refs_of, build_families, expand_family_members, family_mode,
    shared_families,
};
use crate::models::{
    CLAUDE_TIERS, CONTEXT_MARKER_1M, IdentityAssertions, tier_env_variable, without_context_marker,
};

use super::catalogue::{CatalogueModel, filter_catalogue};

fn label_of(model: &str) -> String {
    without_context_marker(model)
}

fn described_as(model: &str, description: &str) -> String {
    if model.to_ascii_lowercase().ends_with(CONTEXT_MARKER_1M) {
        format!("{description}; 1M context")
    } else {
        description.to_owned()
    }
}

fn behaves_as_for_tier(tier: &str) -> &'static str {
    match tier {
        "fable" => "claude-fable-5-1",
        "opus" => "claude-opus-5-5",
        "sonnet" => "claude-sonnet-5-5",
        "haiku" => "claude-haiku-5-5",
        _ => "claude-sonnet-5-5",
    }
}

/// One row rendered in Claude Code's `/model` picker settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerRow {
    pub model: String,
    pub label: String,
    pub description: String,
    pub behaves_as: String,
}

impl ModelPickerRow {
    /// Serializes this row to JSON matching Claude Code's `modelPicker.options` schema.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "model": self.model,
            "label": self.label,
            "description": self.description,
            "behavesAs": self.behaves_as,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    First,
    Fallback,
}

struct Reach {
    tier: &'static str,
    standing: Standing,
}

fn join_tiers(parts: &[&'static str]) -> String {
    match parts {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

fn row_of(model: &str, reaches: &[Reach]) -> Option<ModelPickerRow> {
    let lead = reaches
        .iter()
        .find(|r| r.standing == Standing::First)
        .or_else(|| reaches.first())?;
    let firsts: Vec<&'static str> = reaches
        .iter()
        .filter(|r| r.standing == Standing::First)
        .map(|r| r.tier)
        .collect();
    let fallbacks: Vec<&'static str> = reaches
        .iter()
        .filter(|r| r.standing == Standing::Fallback)
        .map(|r| r.tier)
        .collect();
    let mut clauses = Vec::new();
    if !firsts.is_empty() {
        let plural = if firsts.len() == 1 { "" } else { "s" };
        clauses.push(format!("Serves the {} tier{plural}", join_tiers(&firsts)));
    }
    if !fallbacks.is_empty() {
        let prefix = if clauses.is_empty() {
            "Fallback"
        } else {
            "fallback"
        };
        clauses.push(format!("{prefix} for {}", join_tiers(&fallbacks)));
    }
    Some(ModelPickerRow {
        model: model.to_owned(),
        label: label_of(model),
        description: described_as(model, &clauses.join("; ")),
        behaves_as: behaves_as_for_tier(lead.tier).to_owned(),
    })
}

fn rows_of_table(table: &[(&'static str, Vec<String>)]) -> Vec<ModelPickerRow> {
    let mut order: Vec<String> = Vec::new();
    let mut by_model: BTreeMap<String, Vec<Reach>> = BTreeMap::new();
    for (tier, candidates) in table {
        for (index, model) in candidates.iter().enumerate() {
            if !by_model.contains_key(model) {
                order.push(model.clone());
            }
            let reaches = by_model.entry(model.clone()).or_default();
            if !reaches.iter().any(|r| r.tier == *tier) {
                reaches.push(Reach {
                    tier,
                    standing: if index == 0 {
                        Standing::First
                    } else {
                        Standing::Fallback
                    },
                });
            }
        }
    }
    order
        .into_iter()
        .filter_map(|model| by_model.get(&model).and_then(|r| row_of(&model, r)))
        .collect()
}

fn antigravity_rows(provider: &Value) -> Vec<ModelPickerRow> {
    let config = resolve_antigravity_config(provider.get("antigravity"));
    let table: Vec<(&'static str, Vec<String>)> = CLAUDE_TIERS
        .into_iter()
        .map(|tier| (tier, config.models.for_tier(tier).to_vec()))
        .collect();
    let tiers = rows_of_table(&table);
    let behaves_as_of: BTreeMap<String, String> = tiers
        .iter()
        .map(|row| (row.model.clone(), row.behaves_as.clone()))
        .collect();

    let mut auto_rows = Vec::new();
    let mut other_aliases = Vec::new();
    for (alias, candidates) in &config.aliases {
        let Some(first) = candidates.first() else {
            continue;
        };
        let Some(behaves_as) = behaves_as_of.get(first) else {
            continue;
        };
        let description = if alias == AUTO_ALIAS {
            format!(
                "Routes each request to a backend model with quota left, best first ({} models)",
                candidates.len()
            )
        } else {
            format!("Alias for {}", candidates.join(", then "))
        };
        let row = ModelPickerRow {
            model: alias.clone(),
            label: label_of(alias),
            description,
            behaves_as: behaves_as.clone(),
        };
        if alias == AUTO_ALIAS {
            auto_rows.push(row);
        } else {
            other_aliases.push(row);
        }
    }
    auto_rows.extend(tiers);
    auto_rows.extend(other_aliases);
    auto_rows
}

fn codex_rows(provider: &Value) -> Vec<ModelPickerRow> {
    let config = resolve_codex_config(provider.get("codex"));
    let table: Vec<(&'static str, Vec<String>)> = CLAUDE_TIERS
        .into_iter()
        .filter_map(|tier| {
            config
                .models
                .for_tier(tier)
                .map(|m| (tier, vec![m.to_owned()]))
        })
        .collect();
    rows_of_table(&table)
}

fn http_rows(provider: &Value) -> Vec<ModelPickerRow> {
    let Some(env) = provider.get("env").and_then(Value::as_object) else {
        return Vec::new();
    };
    let table: Vec<(&'static str, Vec<String>)> = CLAUDE_TIERS
        .into_iter()
        .filter_map(|tier| {
            let var = tier_env_variable(tier)?;
            let model = env
                .get(var)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some((tier, vec![model.to_owned()]))
        })
        .collect();
    rows_of_table(&table)
}

fn declared_rows(provider: &Value) -> Vec<ModelPickerRow> {
    let Some(items) = provider.get("pickerModels").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;
            let model = obj.get("model")?.as_str()?.to_owned();
            let tier = obj.get("tier")?.as_str()?;
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .map_or_else(|| label_of(&model), str::to_owned);
            let description = obj.get("description").and_then(Value::as_str).map_or_else(
                || {
                    described_as(
                        &model,
                        &format!("Declared by the provider for the {tier} tier"),
                    )
                },
                str::to_owned,
            );
            Some(ModelPickerRow {
                model,
                label,
                description,
                behaves_as: behaves_as_for_tier(tier).to_owned(),
            })
        })
        .collect()
}

fn catalogue_rows(provider: &Value, models: &[CatalogueModel]) -> Vec<ModelPickerRow> {
    let kind = provider.get("kind").and_then(Value::as_str);
    if kind.is_some_and(|k| k != "http") {
        return Vec::new();
    }
    let Some(cat) = provider.get("catalogue").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(tier) = cat.get("tier").and_then(Value::as_str) else {
        return Vec::new();
    };
    let include: Option<Vec<String>> = cat.get("include").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    let exclude: Option<Vec<String>> = cat.get("exclude").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    let behaves_as = behaves_as_for_tier(tier).to_owned();
    let mut rows: Vec<ModelPickerRow> =
        filter_catalogue(models, include.as_deref(), exclude.as_deref())
            .into_iter()
            .map(|model| {
                let base_desc = model.name.as_ref().map_or_else(
                    || "Listed by the provider".to_owned(),
                    |name| format!("Listed by the provider as {name}"),
                );
                ModelPickerRow {
                    label: label_of(&model.id),
                    description: described_as(&model.id, &base_desc),
                    model: model.id,
                    behaves_as: behaves_as.clone(),
                }
            })
            .collect();
    rows.sort_by(|left, right| left.model.cmp(&right.model));
    rows
}

/// Real `/model` picker rows for a single provider and its optional cached catalogue.
#[must_use]
pub fn provider_model_rows(
    provider: &Value,
    catalogue: Option<&[CatalogueModel]>,
) -> Vec<ModelPickerRow> {
    let kind = provider
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http");
    let derived = match kind {
        "codex" => codex_rows(provider),
        "antigravity" => antigravity_rows(provider),
        "router" => Vec::new(),
        _ => http_rows(provider),
    };
    if kind == "codex"
        && let Some(cat_models) = catalogue
    {
        return cat_models
            .iter()
            .map(|m| {
                derived
                    .iter()
                    .find(|row| row.model == m.id)
                    .cloned()
                    .unwrap_or_else(|| ModelPickerRow {
                        model: m.id.clone(),
                        label: label_of(&m.id),
                        description: "Listed by Codex".to_owned(),
                        behaves_as: behaves_as_for_tier("sonnet").to_owned(),
                    })
            })
            .collect();
    }
    if kind == "router" {
        return Vec::new();
    }
    let declared = declared_rows(provider);
    let declared_models: BTreeSet<String> = declared.iter().map(|r| r.model.clone()).collect();
    let mut named: Vec<ModelPickerRow> = derived
        .into_iter()
        .filter(|r| !declared_models.contains(&r.model))
        .collect();
    named.extend(declared);

    let Some(cat_models) = catalogue else {
        return named;
    };
    let taken: BTreeSet<String> = named.iter().map(|r| label_of(&r.model)).collect();
    for row in catalogue_rows(provider, cat_models) {
        if !taken.contains(&label_of(&row.model)) {
            named.push(row);
        }
    }
    named
}

fn string_pairs_of(arr: Option<&Value>) -> Vec<(String, String)> {
    arr.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|pair| {
                    let list = pair.as_array()?;
                    Some((
                        list.first()?.as_str()?.to_owned(),
                        list.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn string_groups_of(arr: Option<&Value>) -> Vec<Vec<String>> {
    arr.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|group| {
                    group.as_array().map(|list| {
                        list.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn safe_expand(name: &str, models: &Value) -> Vec<String> {
    if let Ok(expanded) = expand_members(name, Some(models)) {
        return expanded;
    }
    models
        .get("virtual")
        .and_then(|v| v.get(name))
        .and_then(|d| d.get("members"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Model picker rows offered across virtual models, shared families, and provider-qualified targets.
#[must_use]
pub fn routed_model_rows(
    models: &Value,
    providers: &[(&str, &Value, &[CatalogueModel])],
) -> Vec<ModelPickerRow> {
    let hidden: BTreeSet<String> = models
        .get("hide")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let shown: Option<BTreeSet<String>> = models.get("show").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    let visible = |model: &str| -> bool {
        match &shown {
            Some(set) => set.contains(model),
            None => !hidden.contains(model),
        }
    };
    let separator = if models.get("pickerLabelSpaces").and_then(Value::as_bool) == Some(false) {
        "/"
    } else {
        " / "
    };

    let mut concrete = Vec::new();
    for (name, provider, catalogue) in providers {
        for row in provider_model_rows(provider, Some(catalogue)) {
            concrete.push(ModelPickerRow {
                model: format!("{name}/{}", row.model),
                label: format!("{name}{separator}{}", row.label),
                description: format!("{name}: {}", row.description),
                behaves_as: row.behaves_as,
            });
        }
    }
    let concrete_by_ref: BTreeMap<String, ModelPickerRow> = concrete
        .iter()
        .map(|r| (r.model.clone(), r.clone()))
        .collect();

    let assertions = IdentityAssertions {
        same: string_groups_of(models.get("same")),
        distinct: string_pairs_of(models.get("distinct")),
    };
    let family_settings: Vec<(String, Value)> = models
        .get("families")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    let mut refs: Vec<String> = concrete.iter().map(|r| r.model.clone()).collect();
    refs.extend(account_refs_of(&assertions.same, &family_settings));
    let families = build_families(&refs, &assertions, &family_settings);

    let handling_of = |targets: &[String]| -> String {
        targets
            .iter()
            .find_map(|target| concrete_by_ref.get(target).map(|r| r.behaves_as.clone()))
            .unwrap_or_else(|| behaves_as_for_tier("sonnet").to_owned())
    };

    let mut out = Vec::new();
    if let Some(virtual_map) = models.get("virtual").and_then(Value::as_object) {
        for (name, def) in virtual_map {
            if !visible(name) {
                continue;
            }
            let mode = def.get("mode").and_then(Value::as_str).unwrap_or("ordered");
            let targets = expand_family_members(&safe_expand(name, models), &families);
            out.push(ModelPickerRow {
                model: name.clone(),
                label: name.clone(),
                description: format!("Virtual ({mode})"),
                behaves_as: handling_of(&targets),
            });
        }
    }
    for family in shared_families(&families) {
        let member = format!("{FAMILY_PREFIX}{}", family.key);
        if visible(&member) {
            out.push(ModelPickerRow {
                model: member,
                label: family.key.clone(),
                description: format!(
                    "Family ({}): {}",
                    family_mode(&family.settings),
                    family.refs.join(", ")
                ),
                behaves_as: handling_of(&family.refs),
            });
        }
    }
    for row in concrete {
        if visible(&row.model) {
            out.push(row);
        }
    }
    out
}

/// JSON string passed to `--settings` from built rows, or `None` when `options` is empty.
#[must_use]
pub fn model_picker_settings_from_rows(
    options: &[ModelPickerRow],
    replace_built_in_options: bool,
) -> Option<String> {
    if options.is_empty() {
        return None;
    }
    let val = json!({
        "modelPicker": {
            "options": options.iter().map(ModelPickerRow::to_json).collect::<Vec<_>>(),
            "replaceBuiltInOptions": replace_built_in_options,
        }
    });
    serde_json::to_string(&val).ok()
}

/// JSON string passed to `--settings` for a single provider session, replacing Claude Code's built-in options.
#[must_use]
pub fn model_picker_settings(
    provider: &Value,
    catalogue: Option<&[CatalogueModel]>,
) -> Option<String> {
    model_picker_settings_from_rows(&provider_model_rows(provider, catalogue), true)
}
