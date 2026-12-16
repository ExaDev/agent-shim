//! One-off `--category`, `--share`, `--hide`, and `AGENT_SHIM_*_OVERRIDE` cascade builder.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Map, Value};

use crate::check_report::parse_bool_word;
use crate::config_parse::{expand_categories, is_entry_key};
use crate::resolve::flatten::OVERRIDABLE_CATEGORIES;
use crate::resolve::walk::CliOverride;

/// Splits `input` on its first `=` into `(key, value)`.
///
/// # Errors
///
/// Returns a message when `input` has no `=` or has an empty key.
pub fn parse_pair(input: &str) -> Result<(String, String), String> {
    let Some((key, value)) = input.split_once('=') else {
        return Err(format!(
            "Expected \"<key>=<value>\", got \"{input}\" (no \"=\" found)"
        ));
    };
    if key.is_empty() {
        return Err(format!(
            "Expected a non-empty key before \"=\" in \"{input}\""
        ));
    }
    Ok((key.to_owned(), value.to_owned()))
}

/// Parses `"true"`, `"false"`, `"1"`, or `"0"`.
///
/// # Errors
///
/// Returns a descriptive error on any other string.
pub fn parse_bool(input: &str) -> Result<bool, String> {
    parse_bool_word(input)
        .ok_or_else(|| format!("Expected \"true\", \"false\", \"1\" or \"0\", got \"{input}\""))
}

/// Parses a comma-separated `<key>=<bool>` list in order (later keys overwrite earlier ones).
///
/// # Errors
///
/// Returns the first pair or boolean parse failure.
pub fn parse_bool_pair_list(input: &str) -> Result<Vec<(String, bool)>, String> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let mut pairs: Vec<(String, bool)> = Vec::new();
    for piece in input.split(',') {
        let (key, raw_val) = parse_pair(piece)?;
        let val = parse_bool(&raw_val)?;
        if let Some(existing) = pairs.iter_mut().find(|(k, _)| k == &key) {
            existing.1 = val;
        } else {
            pairs.push((key, val));
        }
    }
    Ok(pairs)
}

/// Error raised when constructing a `CliOverride` layer from flags or environment variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliOverrideError {
    InvalidCategory(String),
    InvalidEntryKey(String),
    Usage(String),
}

impl fmt::Display for CliOverrideError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCategory(cat) => write!(
                f,
                "\"{cat}\" is not a category this launch may toggle (runtime, history, knowledge, settings)."
            ),
            Self::InvalidEntryKey(key) => write!(
                f,
                "\"{key}\" is not a valid entries key — it must start with \"<category>/\", e.g. \"knowledge/skills/commit\"."
            ),
            Self::Usage(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for CliOverrideError {}

/// Inputs to [`build_cli_override`].
pub struct BuildCliOverrideParams<'a> {
    pub env: &'a BTreeMap<String, String>,
    pub provider_flag: Option<&'a str>,
    pub category_flags: &'a [String],
    pub share_flags: &'a [String],
    pub hide_flags: &'a [String],
}

fn upsert_pair(list: &mut Vec<(String, bool)>, key: String, value: bool) {
    if let Some(existing) = list.iter_mut().find(|(k, _)| k == &key) {
        existing.1 = value;
    } else {
        list.push((key, value));
    }
}

fn to_category_map(pairs: &[(String, bool)]) -> Result<Value, CliOverrideError> {
    let mut raw = Map::new();
    for (k, v) in pairs {
        raw.insert(k.clone(), Value::Bool(*v));
    }
    let expanded = expand_categories(&raw);
    if let Some(obj) = expanded.as_object() {
        for key in obj.keys() {
            if !OVERRIDABLE_CATEGORIES.contains(&key.as_str()) {
                return Err(CliOverrideError::InvalidCategory(key.clone()));
            }
        }
    }
    Ok(expanded)
}

fn to_entries(pairs: &[(String, bool)]) -> Result<(Value, Vec<String>), CliOverrideError> {
    let mut map = Map::new();
    let mut order = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        if !is_entry_key(key) {
            return Err(CliOverrideError::InvalidEntryKey(key.clone()));
        }
        map.insert(key.clone(), Value::Bool(*value));
        order.push(key.clone());
    }
    Ok((Value::Object(map), order))
}

/// Builds the `cliOverride` layer composed last in the resolution cascade, or `None` when no overrides were supplied.
///
/// # Errors
///
/// Returns [`CliOverrideError`] when a flag or environment override has malformed syntax, an invalid category, or an invalid entry key.
pub fn build_cli_override(
    params: &BuildCliOverrideParams<'_>,
) -> Result<Option<CliOverride>, CliOverrideError> {
    let mut category_pairs: Vec<(String, bool)> = Vec::new();
    if let Some(raw_cat) = params
        .env
        .get("AGENT_SHIM_CATEGORY_OVERRIDE")
        .filter(|s| !s.is_empty())
    {
        category_pairs = parse_bool_pair_list(raw_cat).map_err(|detail| {
            CliOverrideError::Usage(format!(
                "Invalid AGENT_SHIM_CATEGORY_OVERRIDE value \"{raw_cat}\": {detail}."
            ))
        })?;
    }
    for flag_value in params.category_flags {
        let (key, raw_val) = parse_pair(flag_value).map_err(|detail| {
            CliOverrideError::Usage(format!(
                "Invalid --category value \"{flag_value}\": {detail}."
            ))
        })?;
        let val = parse_bool(&raw_val).map_err(|detail| {
            CliOverrideError::Usage(format!(
                "Invalid --category value \"{flag_value}\": {detail}."
            ))
        })?;
        upsert_pair(&mut category_pairs, key, val);
    }

    let mut entry_pairs: Vec<(String, bool)> = Vec::new();
    if let Some(raw_entry) = params
        .env
        .get("AGENT_SHIM_ENTRY_OVERRIDE")
        .filter(|s| !s.is_empty())
    {
        entry_pairs = parse_bool_pair_list(raw_entry).map_err(|detail| {
            CliOverrideError::Usage(format!(
                "Invalid AGENT_SHIM_ENTRY_OVERRIDE value \"{raw_entry}\": {detail}."
            ))
        })?;
    }
    for path in params.share_flags {
        upsert_pair(&mut entry_pairs, path.clone(), true);
    }
    for path in params.hide_flags {
        upsert_pair(&mut entry_pairs, path.clone(), false);
    }

    let has_categories = !category_pairs.is_empty();
    let has_entries = !entry_pairs.is_empty();
    let has_provider = params.provider_flag.is_some_and(|p| !p.is_empty());
    if !has_categories && !has_entries && !has_provider {
        return Ok(None);
    }

    let categories = if has_categories {
        Some(to_category_map(&category_pairs)?)
    } else {
        None
    };
    let (entries, entry_order) = if has_entries {
        let (map, order) = to_entries(&entry_pairs)?;
        (Some(map), Some(order))
    } else {
        (None, None)
    };
    let launch = params.provider_flag.filter(|p| !p.is_empty()).map(|p| {
        Value::Object(Map::from_iter([(
            "provider".to_owned(),
            Value::String(p.to_owned()),
        )]))
    });

    Ok(Some(CliOverride {
        categories,
        entries,
        entry_order,
        launch,
    }))
}
