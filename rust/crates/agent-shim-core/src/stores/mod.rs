//! Configuration and state stores over [`crate::config_store::ConfigFs`].
//!
//! Pure over injected filesystem, clock/timezone, URL-parsing, and lock traits so
//! every store runs identically in native binaries, in-memory unit tests, and `wasm32`.

pub mod directory_rules;
pub mod identities;
pub mod jobs;
pub mod models;
pub mod pools;
pub mod profiles;
pub mod providers;
pub mod route_overrides;

use std::path::Path;

use serde_json::Value;

use crate::config_parse::{UrlParser, parse_global_config, parse_portable_config};
use crate::config_schema::TimeZoneCheck;
use crate::config_store::{
    ConfigFs, ConfigStoreError, ReadJsonOutcome, patch_json_fields, read_json_file,
    write_json_file_atomic,
};
use crate::models::claude_name_tier;
use crate::models::without_context_marker;
use crate::paths::LayoutPaths;

/// Model name meaning "whichever model the provider's server serves right now".
pub const AUTO_MODEL: &str = "auto";

/// Provider name prefix selecting the direct Anthropic route in `<provider>/<model>` when no provider file claims `anthropic`.
pub const ANTHROPIC_ROUTE_NAME: &str = "anthropic";

/// Prefix for selector grammar names (`auto/<selector>[/<class>]`).
pub const SELECTOR_PREFIX: &str = "auto/";

/// Bare aliases Claude Code resolves itself beside the four tier names.
const CLAUDE_CODE_ALIASES: [&str; 3] = ["default", "best", "opusplan"];

/// Bundle of pure ports shared by store mutations.
#[derive(Clone, Copy)]
pub struct StoreEnv<'a> {
    pub fs: &'a dyn ConfigFs,
    pub paths: &'a LayoutPaths,
    pub is_time_zone: TimeZoneCheck<'a>,
    pub parse_url: UrlParser<'a>,
    pub pid: u32,
    pub token: &'a str,
}

/// Reason a provider may not be named `name`, or `None` when allowed.
#[must_use]
pub fn reserved_provider_name_reason(name: &str) -> Option<String> {
    let bare = without_context_marker(name);
    if bare == AUTO_MODEL {
        return Some(format!(
            "\"{AUTO_MODEL}\" is the model name that follows the server's live model"
        ));
    }
    let lower = bare.to_lowercase();
    if CLAUDE_CODE_ALIASES.iter().any(|alias| *alias == lower) {
        return Some(format!(
            "\"{name}\" is a model alias Claude Code resolves itself"
        ));
    }
    claude_name_tier(name)
        .map(|tier| format!("\"{name}\" is a Claude model name (the {tier} tier)"))
}

/// Refuses reserved bare model names when creating or renaming a provider.
///
/// # Errors
///
/// Returns `ConfigStoreError::UnsafeName` when `name` is reserved.
pub fn require_unreserved_provider_name(name: &str) -> Result<(), ConfigStoreError> {
    if let Some(reason) = reserved_provider_name_reason(name) {
        return Err(ConfigStoreError::UnsafeName {
            name: name.to_owned(),
            kind: "provider",
            message: crate::names::unsafe_name_message(
                name,
                "provider",
                &format!("must not be a bare model name, because {reason}"),
            ),
        });
    }
    Ok(())
}

/// Reason a virtual model may not be named `name`, or `None` when allowed.
#[must_use]
pub fn reserved_virtual_model_name_reason(name: &str) -> Option<String> {
    let bare = without_context_marker(name);
    if bare == AUTO_MODEL {
        return Some(format!(
            "\"{AUTO_MODEL}\" is the model name that follows the server's live model"
        ));
    }
    if bare.starts_with(SELECTOR_PREFIX) {
        return Some(format!(
            "a name starting \"{SELECTOR_PREFIX}\" is a selector ({SELECTOR_PREFIX}<selector>[/<class>]), which the door expands before any virtual model is looked up"
        ));
    }
    None
}

/// Reads and validates `~/.agent-shim/config.json`, or `Ok(None)` when absent/blank/null.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_global_config(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Option<ReadJsonOutcome>, ConfigStoreError> {
    read_json_file(fs, Path::new(&paths.global_config_file), &|v| {
        parse_global_config(v, is_time_zone)
    })
}

/// Writes a full global configuration object atomically after validating it.
///
/// # Errors
///
/// Returns `Validation` or `Io`.
pub fn write_global_config(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    config: &Value,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let path = Path::new(&paths.global_config_file);
    let parsed = parse_global_config(config, is_time_zone).map_err(|issues| {
        ConfigStoreError::Validation {
            file: path.to_path_buf(),
            issues,
        }
    })?;
    let parsed = crate::config_store::in_order_of(config, parsed);
    write_json_file_atomic(fs, path, &parsed, pid, token)?;
    Ok(parsed)
}

/// Shallow-patches top-level fields of `~/.agent-shim/config.json` atomically, preserving sibling fields and unknown keys.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn patch_global_config(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    fields: &[(&str, Option<&Value>)],
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    patch_json_fields(
        fs,
        Path::new(&paths.global_config_file),
        fields,
        &|v| parse_global_config(v, is_time_zone),
        pid,
        token,
    )
}

/// Reads and validates a project `.agent-shim.json` or `.agent-shim.local.json` file.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_portable_config(
    fs: &dyn ConfigFs,
    path: &Path,
) -> Result<Option<ReadJsonOutcome>, ConfigStoreError> {
    read_json_file(fs, path, &parse_portable_config)
}

#[cfg(test)]
mod tests;
