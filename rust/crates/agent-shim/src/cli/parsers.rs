//! Shared CLI argument/environment parsers and validation helpers matching
//! `src/cli/{bool,envBool,pairs,parsers,credentialOption}.ts`.

use std::collections::BTreeMap;

use agent_shim_core::config_parse::parse_credential_source as parse_credential_source_shape;
use agent_shim_core::credentials::cache::{
    CacheMergeOutcome, CredentialCacheConfig, CredentialCacheRequest, CredentialCacheStore,
    merge_credential_cache,
};
use agent_shim_core::resolve::conditions::parse_duration;
pub use agent_shim_core::stores::identities::{GRANT_FEATURES, TOOL_SURFACES};
use agent_shim_host::anchor::{Anchor, parse_anchor, zone_offset_ms};
use serde_json::{Map, Value, json};

use super::error::CliError;

/// Help/error text summarizing supported `--credential` specifications (`CREDENTIAL_SOURCE_SYNTAX`).
pub const CREDENTIAL_SOURCE_SYNTAX: &str = "env:<VAR>, file:<path>, command:<program and arguments>, op:<op://reference>, keychain:<service>[:<account>], literal:<placeholder>, or a JSON source object";

/// Validation rule text for identity display labels (`IDENTITY_LABEL_RULE`).
pub const IDENTITY_LABEL_RULE: &str = "must be non-empty single-line text of at most 197 characters, with no control characters and no leading or trailing whitespace";

/// Parses `"true"`, `"false"`, `"1"`, or `"0"` strictly (case-sensitive, no whitespace trimming).
#[must_use]
pub fn parse_bool_word(value: &str) -> Option<bool> {
    match value {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Parses a CLI boolean value, returning [`CliError::Usage`] on anything outside `"true"`, `"false"`, `"1"`, `"0"`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `value` is not an accepted boolean literal.
pub fn parse_bool(value: &str) -> Result<bool, CliError> {
    parse_bool_word(value).ok_or_else(|| {
        CliError::Usage(format!(
            "Invalid boolean \"{value}\". Expected \"true\", \"false\", \"1\" or \"0\"."
        ))
    })
}

/// Parses a boolean environment variable (`None` or `Some("")` => `Ok(None)`).
///
/// # Errors
///
/// Returns [`CliError::Usage`] naming `name` when a non-empty value is not one of `"true"`, `"false"`, `"1"`, `"0"`.
pub fn parse_env_bool(name: &str, value: Option<&str>) -> Result<Option<bool>, CliError> {
    match value {
        None | Some("") => Ok(None),
        Some(raw) => parse_bool_word(raw).map(Some).ok_or_else(|| {
            CliError::Usage(format!(
                "Invalid boolean value \"{raw}\" in {name}. Expected \"true\", \"false\", \"1\" or \"0\"."
            ))
        }),
    }
}

/// Splits `<key>=<value>` on the first `=`, allowing an empty value and preserving extra `=` in `value`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when `=` is absent or the key half is empty.
pub fn parse_pair(spec: &str) -> Result<(&str, &str), CliError> {
    let Some((key, value)) = spec.split_once('=') else {
        return Err(CliError::Usage(format!(
            "Invalid pair \"{spec}\": no \"=\" found."
        )));
    };
    if key.is_empty() {
        return Err(CliError::Usage(format!(
            "Invalid pair \"{spec}\": expected a non-empty key before \"=\"."
        )));
    }
    Ok((key, value))
}

/// Parses a comma-separated list of `<key>=<bool>` pairs (used for env override variables).
///
/// An empty string returns an empty map; later duplicate keys overwrite earlier ones.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any item is not a valid `<key>=<bool>` pair.
pub fn parse_bool_pair_list(spec: &str) -> Result<BTreeMap<String, bool>, CliError> {
    let mut out = BTreeMap::new();
    if spec.is_empty() {
        return Ok(out);
    }
    for item in spec.split(',') {
        let (key, raw_val) = parse_pair(item)?;
        let flag = parse_bool(raw_val)?;
        out.insert(key.to_owned(), flag);
    }
    Ok(out)
}

/// Collects repeated `<key>=<bool>` options (commas are part of the value and not split).
///
/// # Errors
///
/// Returns [`CliError::Usage`] on any malformed pair or non-boolean value.
pub fn collect_bool_pairs(values: &[String]) -> Result<BTreeMap<String, bool>, CliError> {
    let mut out = BTreeMap::new();
    for item in values {
        let (key, raw_val) = parse_pair(item)?;
        let flag = parse_bool(raw_val)?;
        out.insert(key.to_owned(), flag);
    }
    Ok(out)
}

/// Collects repeated `<KEY>=<VALUE>` string pairs (later duplicates win).
///
/// # Errors
///
/// Returns [`CliError::Usage`] when `=` is absent or the key is empty.
pub fn collect_string_pairs(values: &[String]) -> Result<BTreeMap<String, String>, CliError> {
    let mut out = BTreeMap::new();
    for item in values {
        let (key, val) = parse_pair(item)?;
        out.insert(key.to_owned(), val.to_owned());
    }
    Ok(out)
}

/// Parses repeated `--anchor <days>@<HH:MM>[/<time zone>]` specs using `agent-shim-host`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any anchor specification or IANA time zone is invalid.
pub fn collect_anchors(values: &[String]) -> Result<Vec<Anchor>, CliError> {
    values
        .iter()
        .map(|raw| parse_anchor(raw).map_err(|err| CliError::Usage(err.0)))
        .collect()
}

/// Converts a parsed [`Anchor`] to the JSON object shape stored in `identity.json`.
#[must_use]
pub fn anchor_to_json(anchor: &Anchor) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "days".to_owned(),
        Value::Array(anchor.days.iter().cloned().map(Value::String).collect()),
    );
    obj.insert("time".to_owned(), Value::String(anchor.time.clone()));
    if let Some(ref tz) = anchor.time_zone {
        obj.insert("timeZone".to_owned(), Value::String(tz.clone()));
    }
    Value::Object(obj)
}

/// Parses repeated `--tool-login <surface>=<lender>` assignments against [`TOOL_SURFACES`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `=` is absent, the key is empty, or `<surface>` is unsupported.
pub fn collect_tool_login_assignments(
    values: &[String],
) -> Result<Vec<(String, String)>, CliError> {
    let mut out = Vec::with_capacity(values.len());
    for raw in values {
        let (key, lender) = parse_pair(raw)?;
        if !TOOL_SURFACES.contains(&key) {
            return Err(CliError::Usage(format!(
                "\"{key}\" is not one of {}",
                TOOL_SURFACES.join(", ")
            )));
        }
        out.push((key.to_owned(), lender.to_owned()));
    }
    Ok(out)
}

/// Parses repeated `--clear-tool-login <surface>` options against [`TOOL_SURFACES`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any surface is outside [`TOOL_SURFACES`].
pub fn collect_tool_login_surfaces(values: &[String]) -> Result<Vec<String>, CliError> {
    let mut out = Vec::with_capacity(values.len());
    for raw in values {
        if !TOOL_SURFACES.contains(&raw.as_str()) {
            return Err(CliError::Usage(format!(
                "\"{raw}\" is not one of {}",
                TOOL_SURFACES.join(", ")
            )));
        }
        out.push(raw.clone());
    }
    Ok(out)
}

/// Parses repeated `--feature <name>` options against [`GRANT_FEATURES`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any feature is outside [`GRANT_FEATURES`].
pub fn collect_grant_features(values: &[String]) -> Result<Vec<String>, CliError> {
    let mut out = Vec::with_capacity(values.len());
    for raw in values {
        if !GRANT_FEATURES.contains(&raw.as_str()) {
            return Err(CliError::Usage(format!(
                "\"{raw}\" is not one of {}",
                GRANT_FEATURES.join(", ")
            )));
        }
        out.push(raw.clone());
    }
    Ok(out)
}

/// Parses repeated `--session <id>` options matching `^[A-Za-z0-9_-]+$`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any session ID is empty or contains disallowed characters.
pub fn collect_session_ids(values: &[String]) -> Result<Vec<String>, CliError> {
    let mut out = Vec::with_capacity(values.len());
    for raw in values {
        let valid = !raw.is_empty()
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !valid {
            return Err(CliError::Usage(format!(
                "\"{raw}\" is not a session id (the cse_... ids `agent-shim frontdoor rc list` shows)"
            )));
        }
        out.push(raw.clone());
    }
    Ok(out)
}

/// Parses `--compact-at-utilisation` as a whole percentage in `1..=100`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when `raw` does not evaluate to an integer in `1..=100`.
pub fn parse_utilisation_percent(raw: &str) -> Result<u64, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::Usage(format!(
            "\"{raw}\" is not a whole percent from 1 to 100"
        )));
    }
    let Ok(num) = trimmed.parse::<f64>() else {
        return Err(CliError::Usage(format!(
            "\"{raw}\" is not a whole percent from 1 to 100"
        )));
    };
    if !num.is_finite() || num.fract() != 0.0 || !(1.0..=100.0).contains(&num) {
        return Err(CliError::Usage(format!(
            "\"{raw}\" is not a whole percent from 1 to 100"
        )));
    }
    (1..=100_u64)
        .find(|&candidate| f64::from(u32::try_from(candidate).unwrap_or(0)) == num)
        .ok_or_else(|| CliError::Usage(format!("\"{raw}\" is not a whole percent from 1 to 100")))
}

/// Validates a configuration duration literal (e.g. `30m`, `5h`, `90d`) and preserves it as written.
///
/// # Errors
///
/// Returns [`CliError::Usage`] on invalid duration syntax.
pub fn parse_duration_literal(raw: &str) -> Result<String, CliError> {
    parse_duration(raw).map_err(CliError::Usage)?;
    Ok(raw.to_owned())
}

/// Parses a CLI duration literal into milliseconds.
///
/// # Errors
///
/// Returns [`CliError::Usage`] on invalid duration syntax.
pub fn parse_duration_option(raw: &str) -> Result<f64, CliError> {
    parse_duration(raw).map_err(CliError::Usage)
}

/// Parses a single `--credential` specification into a validated schema JSON value.
///
/// Never echoes `spec` in any error message, because a mistyped argument may be a pasted secret token.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `spec` is malformed JSON, has an unknown scheme, or fails schema validation.
pub fn parse_credential_source(spec: &str) -> Result<Value, CliError> {
    let candidate = if spec.starts_with('{') {
        serde_json::from_str::<Value>(spec).map_err(|err| {
            CliError::Usage(format!("a JSON credential source is not valid JSON: {err}"))
        })?
    } else {
        let Some((kind, value)) = spec.split_once(':') else {
            return Err(CliError::Usage(format!(
                "the credential source names no kind. Expected {CREDENTIAL_SOURCE_SYNTAX}."
            )));
        };
        match kind {
            "env" | "file" | "op" | "literal" => json!({ kind: value }),
            "keychain" => match value.split_once(':') {
                None => json!({ "keychain": { "service": value } }),
                Some((service, account)) => {
                    json!({ "keychain": { "service": service, "account": account } })
                }
            },
            "command" => {
                let words: Vec<&str> = value.split_whitespace().collect();
                json!({ "command": words })
            }
            _ => {
                return Err(CliError::Usage(format!(
                    "the credential source's kind is not one of env, file, command, op, keychain or literal. Expected {CREDENTIAL_SOURCE_SYNTAX}."
                )));
            }
        }
    };
    parse_credential_source_shape(&candidate).map_err(|issues| {
        let details: Vec<&str> = issues.iter().map(|issue| issue.message.as_str()).collect();
        CliError::Usage(format!(
            "not a valid credential source: {}",
            details.join("; ")
        ))
    })
}

/// Parses repeated `--credential` flags in declaration order.
///
/// # Errors
///
/// Returns [`CliError::Usage`] on the first invalid credential source.
pub fn collect_credential_sources(values: &[String]) -> Result<Vec<Value>, CliError> {
    values
        .iter()
        .map(|spec| parse_credential_source(spec))
        .collect()
}

/// Parsed credential cache flags shared by `identity set` and `provider set`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CredentialCacheOpts {
    pub ttl: Option<String>,
    pub store: Option<String>,
    pub enabled: Option<bool>,
}

/// Merges `--credential-cache*` flags over an existing cache block.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when `--credential-cache-store` is unknown or the resulting TTL is invalid.
pub fn cache_change(
    opts: &CredentialCacheOpts,
    existing: Option<&CredentialCacheConfig>,
) -> Result<CacheMergeOutcome, CliError> {
    let store = match opts.store.as_deref() {
        None => None,
        Some("file") => Some(CredentialCacheStore::File),
        Some("keychain") => Some(CredentialCacheStore::Keychain),
        Some(other) => {
            return Err(CliError::Usage(format!(
                "Invalid credential cache store \"{other}\". Expected \"keychain\" or \"file\"."
            )));
        }
    };
    let req = CredentialCacheRequest {
        enabled: opts.enabled,
        ttl: opts.ttl.clone(),
        store,
    };
    merge_credential_cache(&req, existing).map_err(CliError::Usage)
}

/// Validates whether `tz` is a known IANA time zone name on this host.
#[must_use]
pub fn is_time_zone(tz: &str) -> bool {
    zone_offset_ms(0, tz).is_ok()
}
