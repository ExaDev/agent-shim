//! Models configuration store (`config.json` `models` section).

use serde_json::{Map, Value};

use crate::config_schema::TimeZoneCheck;
use crate::config_shapes::models_config_result;
use crate::config_store::{ConfigFs, ConfigStoreError};
use crate::paths::LayoutPaths;

use super::{patch_global_config, read_global_config, reserved_virtual_model_name_reason};

/// Drops empty sub-maps/lists from a `models` configuration block, returning `None` when nothing remains: what is kept is written in the order `virtual`, `tiers`, `prices`, `hide`, `show`, `same`, `distinct`, `families`.
#[must_use]
pub fn strip_empty_models(models: &Value) -> Option<Value> {
    let obj = models.as_object()?;
    let mut out = Map::new();
    for key in ["virtual", "tiers", "prices"] {
        keep_non_empty_map(&mut out, obj, key);
    }
    for key in ["hide", "show", "same", "distinct"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array)
            && !arr.is_empty()
        {
            out.insert(key.to_owned(), Value::Array(arr.clone()));
        }
    }
    keep_non_empty_map(&mut out, obj, "families");
    (!out.is_empty()).then_some(Value::Object(out))
}

fn keep_non_empty_map(out: &mut Map<String, Value>, from: &Map<String, Value>, key: &str) {
    if let Some(sub) = from.get(key).and_then(Value::as_object)
        && !sub.is_empty()
    {
        out.insert(key.to_owned(), Value::Object(sub.clone()));
    }
}

/// Validates and normalizes a `models` config block standalone.
///
/// # Errors
///
/// Returns `ConfigStoreError::Validation` when invalid.
pub fn parse_models_config(
    models: &Value,
    file: &std::path::Path,
) -> Result<Value, ConfigStoreError> {
    models_config_result(models).map_err(|issues| ConfigStoreError::Validation {
        file: file.to_path_buf(),
        issues,
    })
}

/// Reads the global `models` configuration block, or `Ok(None)` when absent.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_models(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Option<Value>, ConfigStoreError> {
    Ok(read_global_config(fs, paths, is_time_zone)?
        .and_then(|outcome| outcome.value.get("models").cloned()))
}

/// Writes or clears (`models: None`) the global `models` section of `config.json`.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn write_models(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    models: Option<&Value>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let cleaned = models.and_then(strip_empty_models);
    write_models_as_given(fs, paths, cleaned.as_ref(), is_time_zone, pid, token)
}

/// Writes `models` as it is, or removes the block when it is absent or has no key (`writeModels`): the caller has put it in the shape it is written in.
fn write_models_as_given(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    models: Option<&Value>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let written = models.filter(|block| block.as_object().is_some_and(|keys| !keys.is_empty()));
    patch_global_config(fs, paths, &[("models", written)], is_time_zone, pid, token)?;
    Ok(())
}

/// Sets or removes (`reference: None`) a tier mapping in `models.tiers`.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn set_tier_model(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    tier: &str,
    reference: Option<&str>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut current = read_models(fs, paths, is_time_zone)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut tiers = current
        .get("tiers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match reference {
        Some(r) => {
            tiers.insert(tier.to_owned(), Value::String(r.to_owned()));
        }
        None => {
            tiers.shift_remove(tier);
        }
    }
    if tiers.is_empty() {
        current.shift_remove("tiers");
    } else {
        current.insert("tiers".to_owned(), Value::Object(tiers));
    }
    write_models(
        fs,
        paths,
        Some(&Value::Object(current)),
        is_time_zone,
        pid,
        token,
    )
}

/// Sets (`definition: Some`) or removes (`None`) a virtual model in `models.virtual`. A new virtual model may not take a reserved name; one already defined under such a name can still be changed or removed.
///
/// # Errors
///
/// Returns `Usage` when a new name is reserved, or `Validation`/`NotJson`/`Io`.
pub fn set_virtual_model(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    definition: Option<&Value>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut current = read_models(fs, paths, is_time_zone)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut virt = current
        .get("virtual")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(def) = definition else {
        virt.shift_remove(name);
        if virt.is_empty() {
            current.shift_remove("virtual");
        } else {
            current.insert("virtual".to_owned(), Value::Object(virt));
        }
        let kept = strip_empty_models(&Value::Object(current));
        return write_models_as_given(fs, paths, kept.as_ref(), is_time_zone, pid, token);
    };
    if !virt.contains_key(name)
        && let Some(reason) = reserved_virtual_model_name_reason(name)
    {
        return Err(ConfigStoreError::Usage(format!(
            "A virtual model cannot be called {}: {reason}. Choose another name.",
            super::route_overrides::json_quoted(name)
        )));
    }
    virt.insert(name.to_owned(), def.clone());
    current.insert("virtual".to_owned(), Value::Object(virt));
    write_models_as_given(
        fs,
        paths,
        Some(&Value::Object(current)),
        is_time_zone,
        pid,
        token,
    )
}

/// Sets or removes per-million token prices for `model_name` in `models.prices`.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn set_model_prices(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    model_name: &str,
    prices: Option<&Value>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut current = read_models(fs, paths, is_time_zone)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut all_prices = current
        .get("prices")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match prices {
        Some(p) => {
            // A ref priced again moves to the end, as the table is rebuilt without it and the ref appended.
            all_prices.shift_remove(model_name);
            all_prices.insert(model_name.to_owned(), p.clone());
        }
        None => {
            all_prices.shift_remove(model_name);
        }
    }
    if all_prices.is_empty() {
        current.shift_remove("prices");
    } else {
        current.insert("prices".to_owned(), Value::Object(all_prices));
    }
    write_models(
        fs,
        paths,
        Some(&Value::Object(current)),
        is_time_zone,
        pid,
        token,
    )
}

/// Adds or merges a `same` model-identity group into `models.same`.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn add_same_group(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    refs: &[String],
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut current = read_models(fs, paths, is_time_zone)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let existing: Vec<Vec<String>> = current
        .get("same")
        .and_then(Value::as_array)
        .map(|groups| {
            groups
                .iter()
                .filter_map(|g| {
                    g.as_array().map(|items| {
                        items
                            .iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut untouched = Vec::new();
    let mut merged: Vec<String> = Vec::new();
    for group in existing {
        if group.iter().any(|member| refs.contains(member)) {
            for member in group {
                if !merged.contains(&member) {
                    merged.push(member);
                }
            }
        } else {
            untouched.push(group);
        }
    }
    for member in refs {
        if !merged.contains(member) {
            merged.push(member.clone());
        }
    }
    untouched.push(merged);
    let next_same = untouched
        .into_iter()
        .map(|g| Value::Array(g.into_iter().map(Value::String).collect()))
        .collect();
    current.insert("same".to_owned(), Value::Array(next_same));
    write_models(
        fs,
        paths,
        Some(&Value::Object(current)),
        is_time_zone,
        pid,
        token,
    )
}

/// Asserts that `left` and `right` are distinct models in `models.distinct`.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn add_distinct_pair(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    left: &str,
    right: &str,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut current = read_models(fs, paths, is_time_zone)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut distinct = current
        .get("distinct")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let known = distinct.iter().any(|pair| {
        let Some(items) = pair.as_array() else {
            return false;
        };
        let a = items.first().and_then(Value::as_str);
        let b = items.get(1).and_then(Value::as_str);
        (a == Some(left) && b == Some(right)) || (a == Some(right) && b == Some(left))
    });
    if !known {
        distinct.push(Value::Array(vec![
            Value::String(left.to_owned()),
            Value::String(right.to_owned()),
        ]));
        current.insert("distinct".to_owned(), Value::Array(distinct));
        write_models(
            fs,
            paths,
            Some(&Value::Object(current)),
            is_time_zone,
            pid,
            token,
        )?;
    }
    Ok(())
}

/// Removes every `same` group or `distinct` pair naming `reference`, returning how many entries were removed.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn remove_assertions_naming(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    reference: &str,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<usize, ConfigStoreError> {
    let Some(mut current) =
        read_models(fs, paths, is_time_zone)?.and_then(|v| v.as_object().cloned())
    else {
        return Ok(0);
    };
    let old_same = current
        .get("same")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let new_same: Vec<Value> = old_same
        .iter()
        .filter(|g| {
            !g.as_array()
                .is_some_and(|items| items.iter().any(|s| s.as_str() == Some(reference)))
        })
        .cloned()
        .collect();
    let old_distinct = current
        .get("distinct")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let new_distinct: Vec<Value> = old_distinct
        .iter()
        .filter(|pair| {
            let Some(items) = pair.as_array() else {
                return true;
            };
            items.first().and_then(Value::as_str) != Some(reference)
                && items.get(1).and_then(Value::as_str) != Some(reference)
        })
        .cloned()
        .collect();
    let removed = (old_same.len() - new_same.len()) + (old_distinct.len() - new_distinct.len());
    if removed > 0 {
        if new_same.is_empty() {
            current.shift_remove("same");
        } else {
            current.insert("same".to_owned(), Value::Array(new_same));
        }
        if new_distinct.is_empty() {
            current.shift_remove("distinct");
        } else {
            current.insert("distinct".to_owned(), Value::Array(new_distinct));
        }
        write_models(
            fs,
            paths,
            Some(&Value::Object(current)),
            is_time_zone,
            pid,
            token,
        )?;
    }
    Ok(removed)
}

/// Sets or removes settings for one family key in `models.families`.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn set_family(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    key: &str,
    settings: Option<&Value>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut current = read_models(fs, paths, is_time_zone)?
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut families = current
        .get("families")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match settings {
        Some(s) => {
            // A family set again moves to the end, as the table is rebuilt without it and the key appended.
            families.shift_remove(key);
            families.insert(key.to_owned(), s.clone());
        }
        None => {
            families.shift_remove(key);
        }
    }
    if families.is_empty() {
        current.shift_remove("families");
    } else {
        current.insert("families".to_owned(), Value::Object(families));
    }
    write_models(
        fs,
        paths,
        Some(&Value::Object(current)),
        is_time_zone,
        pid,
        token,
    )
}
