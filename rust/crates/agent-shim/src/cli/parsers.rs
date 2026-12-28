//! Shared CLI argument/environment parsers and validation helpers matching
//! `src/cli/{bool,envBool,pairs,parsers,credentialOption}.ts`.

use std::collections::BTreeMap;

use agent_shim_core::config_parse::parse_credential_source as parse_credential_source_shape;
use agent_shim_core::credentials::cache::{
    CacheMergeOutcome, CredentialCacheConfig, CredentialCacheRequest, CredentialCacheStore,
    merge_credential_cache,
};
use agent_shim_core::json_fault::parse_as_javascript;
use agent_shim_core::resolve::conditions::parse_duration;
pub use agent_shim_core::stores::identities::{GRANT_FEATURES, TOOL_SURFACES};
use agent_shim_host::anchor::{Anchor, parse_anchor, zone_offset_ms};
use serde_json::{Map, Value, json};

use super::error::{CliError, EXIT_USAGE};

/// Help/error text summarizing supported `--credential` specifications (`CREDENTIAL_SOURCE_SYNTAX`).
pub const CREDENTIAL_SOURCE_SYNTAX: &str = "env:<VAR>, file:<path>, command:<program and arguments>, op:<op://reference>, keychain:<service>[:<account>], literal:<placeholder>, or a JSON source object";

/// Validation rule text for identity display labels (`IDENTITY_LABEL_RULE`).
pub const IDENTITY_LABEL_RULE: &str = "must be non-empty single-line text of at most 197 characters, with no control characters and no leading or trailing whitespace";

/// The error commander reports when the parser of an option rejects its value: `flags` is the option as its help names it (`--anchor <spec>`), `value` what was given and `detail` why the parser refused it. Commander prints it itself, without the `agent-shim: ` prefix, and the process exits as for any usage error.
#[must_use]
pub fn invalid_argument(flags: &str, value: &str, detail: &str) -> CliError {
    CliError::InvalidOptionArgument {
        flags: flags.to_owned(),
        value: value.to_owned(),
        message: detail.to_owned(),
    }
}

/// Refuses `value` for an option whose command reads it further, as commander does while it reads the command line: before it looks for a required option that is missing. `command` is the command's noun and verb. An option not named here is checked by the command that reads it.
///
/// # Errors
///
/// Returns [`CliError::InvalidOptionArgument`] naming `flags` and `value` when the option's parser rejects it.
pub fn check_option_value(
    command: (&str, &str),
    long: &str,
    flags: &str,
    value: &str,
) -> Result<(), CliError> {
    match (command, long) {
        (("identity", "grant" | "revoke"), "--feature") => {
            parse_value(flags, value, parse_grant_feature).map(drop)
        }
        (("identity", "grant" | "revoke"), "--session") => {
            parse_value(flags, value, parse_session_id).map(drop)
        }
        (("provider", "add" | "set"), "--connect-timeout") => {
            parse_value(flags, value, parse_duration_option).map(drop)
        }
        (("provider", "add" | "set"), "--credential") => {
            parse_value(flags, value, parse_credential_source).map(drop)
        }
        (
            ("provider", "add" | "set"),
            "--env" | "--picker-model" | "--codex-model" | "--antigravity-model",
        ) => ordered_string_pairs(flags, &[value.to_owned()]).map(drop),
        _ => Ok(()),
    }
}

/// Runs `parse` over each value of a repeatable option in the order given, as commander runs the option's collector while it reads the command line, and reports the first value `parse` refuses in commander's form (see [`invalid_argument`]).
///
/// # Errors
///
/// Returns [`CliError::InvalidOptionArgument`] naming `flags` and the first value `parse` rejects.
pub fn parse_each<T>(
    flags: &str,
    values: &[String],
    parse: impl Fn(&str) -> Result<T, CliError>,
) -> Result<Vec<T>, CliError> {
    values
        .iter()
        .map(|value| parse_value(flags, value, &parse))
        .collect()
}

/// Runs `parse` over the value of the option `flags`, reporting a refusal in commander's form (see [`invalid_argument`]).
///
/// # Errors
///
/// Returns [`CliError::InvalidOptionArgument`] naming `flags` and `value` when `parse` rejects it.
pub fn parse_value<T>(
    flags: &str,
    value: &str,
    parse: impl Fn(&str) -> Result<T, CliError>,
) -> Result<T, CliError> {
    parse(value).map_err(|error| match error {
        CliError::Usage(detail) | CliError::Failure(detail) => {
            invalid_argument(flags, value, &detail)
        }
        other => other,
    })
}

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
            "Expected \"true\", \"false\", \"1\" or \"0\", got \"{value}\""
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
            "Expected \"<key>=<value>\", got \"{spec}\" (no \"=\" found)"
        )));
    };
    if key.is_empty() {
        return Err(CliError::Usage(format!(
            "Expected a non-empty key before \"=\" in \"{spec}\""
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

/// Collects repeated `<key>=<bool>` occurrences of the option `flags` (commas are part of the value and not split), in the order the keys were first given, a later occurrence of a key replacing its value where the key stood.
///
/// # Errors
///
/// Returns [`CliError::InvalidOptionArgument`] naming the first occurrence that is not a `<key>=<bool>` pair.
pub fn collect_bool_pairs(flags: &str, values: &[String]) -> Result<Vec<(String, bool)>, CliError> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for item in values {
        let (key, flag) = parse_value(flags, item, |spec| {
            let (key, raw_val) = parse_pair(spec)?;
            Ok((key.to_owned(), parse_bool(raw_val)?))
        })?;
        match out.iter_mut().find(|(known, _)| *known == key) {
            Some(slot) => slot.1 = flag,
            None => out.push((key, flag)),
        }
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
    values.iter().map(|raw| parse_one_anchor(raw)).collect()
}

/// Parses one `--anchor <days>@<HH:MM>[/<time zone>]` spec.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the specification or its IANA time zone is invalid.
pub fn parse_one_anchor(raw: &str) -> Result<Anchor, CliError> {
    parse_anchor(raw).map_err(|err| CliError::Usage(err.0))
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
    values
        .iter()
        .map(|raw| parse_tool_login_assignment(raw))
        .collect()
}

/// Parses one `--tool-login <surface>=<lender>` assignment against [`TOOL_SURFACES`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `=` is absent, the key is empty, or `<surface>` is unsupported.
pub fn parse_tool_login_assignment(raw: &str) -> Result<(String, String), CliError> {
    let (key, lender) = parse_pair(raw)?;
    if !TOOL_SURFACES.contains(&key) {
        return Err(CliError::Usage(format!(
            "\"{key}\" is not one of {}",
            TOOL_SURFACES.join(", ")
        )));
    }
    Ok((key.to_owned(), lender.to_owned()))
}

/// Parses repeated `--clear-tool-login <surface>` options against [`TOOL_SURFACES`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any surface is outside [`TOOL_SURFACES`].
pub fn collect_tool_login_surfaces(values: &[String]) -> Result<Vec<String>, CliError> {
    values
        .iter()
        .map(|raw| parse_tool_login_surface(raw))
        .collect()
}

/// Parses one `--clear-tool-login <surface>` option against [`TOOL_SURFACES`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the surface is outside [`TOOL_SURFACES`].
pub fn parse_tool_login_surface(raw: &str) -> Result<String, CliError> {
    if !TOOL_SURFACES.contains(&raw) {
        return Err(CliError::Usage(format!(
            "\"{raw}\" is not one of {}",
            TOOL_SURFACES.join(", ")
        )));
    }
    Ok(raw.to_owned())
}

/// Parses repeated `--feature <name>` options against [`GRANT_FEATURES`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any feature is outside [`GRANT_FEATURES`].
pub fn collect_grant_features(values: &[String]) -> Result<Vec<String>, CliError> {
    values.iter().map(|raw| parse_grant_feature(raw)).collect()
}

/// Parses one `--feature <name>` option against [`GRANT_FEATURES`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the feature is outside [`GRANT_FEATURES`].
pub fn parse_grant_feature(raw: &str) -> Result<String, CliError> {
    if !GRANT_FEATURES.contains(&raw) {
        return Err(CliError::Usage(format!(
            "\"{raw}\" is not one of {}",
            GRANT_FEATURES.join(", ")
        )));
    }
    Ok(raw.to_owned())
}

/// Parses repeated `--session <id>` options matching `^[A-Za-z0-9_-]+$`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if any session ID is empty or contains disallowed characters.
pub fn collect_session_ids(values: &[String]) -> Result<Vec<String>, CliError> {
    values.iter().map(|raw| parse_session_id(raw)).collect()
}

/// Parses one `--session <id>` option matching `^[A-Za-z0-9_-]+$`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the session ID is empty or contains disallowed characters.
pub fn parse_session_id(raw: &str) -> Result<String, CliError> {
    let valid = !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid {
        return Err(CliError::Usage(format!(
            "\"{raw}\" is not a session id (the cse_... ids `agent-shim frontdoor rc list` shows)"
        )));
    }
    Ok(raw.to_owned())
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
        parse_as_javascript(spec).map_err(|detail| {
            CliError::Usage(format!(
                "a JSON credential source is not valid JSON: {detail}"
            ))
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

/// Parses repeated `--credential` flags as commander does: a source that cannot be parsed is reported as an invalid argument of `flags` (see [`invalid_argument`]), and never repeats the value.
///
/// # Errors
///
/// Returns [`CliError::InvalidOptionArgument`] naming the first value that is not a credential source.
pub fn collect_credential_sources_for(
    flags: &str,
    values: &[String],
) -> Result<Vec<Value>, CliError> {
    parse_each(flags, values, parse_credential_source)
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
/// Returns [`CliError::Usage`] when `--credential-cache-store` is unknown, and a silent usage exit ([`CliError::SilentExit`]) when the resulting TTL is invalid.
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
    // The TypeScript raises commander's own invalid-argument error here, from inside the command's action, where commander has printed nothing: the process says nothing and exits as for any usage error.
    merge_credential_cache(&req, existing).map_err(|_| CliError::SilentExit(EXIT_USAGE))
}

/// Validates whether `tz` is a known IANA time zone name on this host.
#[must_use]
pub fn is_time_zone(tz: &str) -> bool {
    zone_offset_ms(0, tz).is_ok()
}

/// Collects repeated `<KEY>=<VALUE>` occurrences of the option `flags` in the order the keys were first given, a later occurrence of a key replacing its value where the key stood (a JavaScript object built by spreading the previous one).
///
/// # Errors
///
/// Returns [`CliError::InvalidOptionArgument`] when an occurrence has no `=` or an empty key.
pub fn ordered_string_pairs(
    flags: &str,
    values: &[String],
) -> Result<Vec<(String, String)>, CliError> {
    let mut out: Vec<(String, String)> = Vec::new();
    for item in values {
        let Some((key, value)) = item.split_once('=') else {
            return Err(invalid_argument(
                flags,
                item,
                &format!("Expected \"<key>=<value>\", got \"{item}\" (no \"=\" found)"),
            ));
        };
        if key.is_empty() {
            return Err(invalid_argument(
                flags,
                item,
                &format!("Expected a non-empty key before \"=\" in \"{item}\""),
            ));
        }
        match out.iter_mut().find(|(known, _)| known == key) {
            Some(slot) => slot.1 = value.to_owned(),
            None => out.push((key.to_owned(), value.to_owned())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::error::{EXIT_USAGE, report_fatal_error};

    fn words(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_refused_option_value_is_reported_as_commander_reports_it() {
        let error = parse_each(
            "--anchor <spec>",
            &words(&["mon@08:00", "bogus", "nonsense"]),
            parse_one_anchor,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "error: option '--anchor <spec>' argument 'bogus' is invalid. \"bogus\" is not an anchor: write <days>@<HH:MM>[/<time zone>], such as mon-fri@06:00 or sat,sun@08:30/Europe/London"
        );
        // Commander has worded the line itself: it carries no prefix, and the status is a usage error's.
        let mut lines = Vec::new();
        assert_eq!(
            report_fatal_error(&error, &mut |line| lines.push(line.to_owned())),
            EXIT_USAGE
        );
        assert_eq!(lines, [error.to_string()]);
    }

    #[test]
    fn every_value_of_a_repeated_option_is_kept_in_the_order_given() {
        let anchors = parse_each(
            "--anchor <spec>",
            &words(&["mon@08:00", "sat,sun@09:30/UTC"]),
            parse_one_anchor,
        )
        .expect("both parse");
        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[1].time_zone.as_deref(), Some("UTC"));
        assert!(
            parse_each("--feature <feature>", &[], parse_grant_feature)
                .expect("none")
                .is_empty()
        );
    }

    #[test]
    fn a_pair_refused_says_what_the_typescript_says() {
        assert_eq!(
            parse_pair("history").unwrap_err().to_string(),
            "Expected \"<key>=<value>\", got \"history\" (no \"=\" found)"
        );
        assert_eq!(
            parse_pair("=true").unwrap_err().to_string(),
            "Expected a non-empty key before \"=\" in \"=true\""
        );
    }

    #[test]
    fn a_json_credential_that_ends_early_is_told_in_the_words_of_the_runtime() {
        assert_eq!(
            parse_credential_source("{\"env\":")
                .unwrap_err()
                .to_string(),
            "a JSON credential source is not valid JSON: Unexpected end of JSON input"
        );
    }

    #[test]
    fn an_invalid_cache_lifetime_ends_the_process_silently_with_the_usage_status() {
        let options = CredentialCacheOpts {
            ttl: Some("5x".to_owned()),
            store: None,
            enabled: None,
        };
        assert_eq!(
            cache_change(&options, None).unwrap_err(),
            CliError::SilentExit(EXIT_USAGE)
        );
    }
}
