//! Directory rules store (`~/.agent-shim/directory-rules.json`).

use std::path::Path;

use serde_json::{Value, json};

use crate::config_parse::parse_directory_rules;
use crate::config_store::{
    ConfigFs, ConfigStoreError, in_order_of, read_json_file, write_json_file_atomic,
};
use crate::directory_rules as rules_core;
use crate::paths::LayoutPaths;

use super::identities::{identity_not_found, read_identity};
use super::pools::{POOL_SELECTOR_PREFIX, require_pool};

/// Options for creating a new directory rule.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddDirectoryRuleOptions {
    pub config_profile: Option<String>,
    pub identity: Option<String>,
}

/// Options for updating an existing directory rule; `Some(None)` clears the field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateDirectoryRuleOptions {
    pub config_profile: Option<Option<String>>,
    pub identity: Option<Option<String>>,
}

/// Reads `~/.agent-shim/directory-rules.json`, or `{ "rules": [] }` when missing.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_directory_rules(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Value, ConfigStoreError> {
    Ok(read_json_file(
        fs,
        Path::new(&paths.directory_rules_file),
        &parse_directory_rules,
    )?
    .map_or_else(|| json!({ "rules": [] }), |outcome| outcome.value))
}

/// Validates and atomically writes `directory-rules.json`.
///
/// # Errors
///
/// Returns `Validation` or `Io`.
pub fn write_directory_rules(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    rules: &Value,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let path = Path::new(&paths.directory_rules_file);
    let validated =
        parse_directory_rules(rules).map_err(|issues| ConfigStoreError::Validation {
            file: path.to_path_buf(),
            issues,
        })?;
    let validated = in_order_of(rules, validated);
    write_json_file_atomic(fs, path, &validated, pid, token)?;
    Ok(validated)
}

/// Lists every directory rule in file order.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn list_directory_rules(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<Value>, ConfigStoreError> {
    let doc = read_directory_rules(fs, paths)?;
    Ok(doc
        .get("rules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Adds a directory rule for `rule_path`.
///
/// # Errors
///
/// Returns `MissingTarget`, `AlreadyExists`, `Validation`, `NotJson`, or `Io`.
pub fn add_directory_rule(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    rule_path: &str,
    options: &AddDirectoryRuleOptions,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    if options.config_profile.is_none() && options.identity.is_none() {
        return Err(ConfigStoreError::MissingTarget(
            "A directory rule must set at least one of --config-profile or --identity.".to_owned(),
        ));
    }
    let current = read_directory_rules(fs, paths)?;
    if current
        .get("rules")
        .and_then(Value::as_array)
        .is_some_and(|rules| {
            rules
                .iter()
                .any(|r| r.get("path").and_then(Value::as_str) == Some(rule_path))
        })
    {
        return Err(ConfigStoreError::AlreadyExists {
            kind: "directory rule",
            name: rule_path.to_owned(),
            detail: format!(
                "A directory rule for path \"{rule_path}\" already exists. Use `agent-shim rule set` to change it."
            ),
        });
    }
    let (updated, _) = rules_core::add_directory_rule(
        &current,
        rule_path,
        options.config_profile.as_deref(),
        options.identity.as_deref(),
    )
    .map_err(ConfigStoreError::Usage)?;
    let written = write_directory_rules(fs, paths, &updated, pid, token)?;
    Ok(written
        .get("rules")
        .and_then(Value::as_array)
        .and_then(|rules| rules.last())
        .cloned()
        .unwrap_or(Value::Null))
}

/// Updates an existing directory rule in place, preserving position and other fields.
///
/// # Errors
///
/// Returns `NotFound`, `MissingTarget`, `Validation`, `NotJson`, or `Io`.
pub fn update_directory_rule(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    rule_path: &str,
    options: &UpdateDirectoryRuleOptions,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let current = read_directory_rules(fs, paths)?;
    if !current
        .get("rules")
        .and_then(Value::as_array)
        .is_some_and(|rules| {
            rules
                .iter()
                .any(|r| r.get("path").and_then(Value::as_str) == Some(rule_path))
        })
    {
        return Err(ConfigStoreError::NotFound {
            kind: "directory rule",
            name: rule_path.to_owned(),
            detail: format!("No directory rule found for path \"{rule_path}\"."),
        });
    }
    fn to_change(opt: &Option<Option<String>>) -> Option<rules_core::Change<'_>> {
        match opt {
            None => None,
            Some(None) => Some(rules_core::Change::Clear),
            Some(Some(s)) => Some(rules_core::Change::Set(s.as_str())),
        }
    }
    let (updated, _) = rules_core::update_directory_rule(
        &current,
        rule_path,
        to_change(&options.config_profile),
        to_change(&options.identity),
    )
    .map_err(|msg| {
        if msg.contains("at least one") {
            ConfigStoreError::MissingTarget(msg)
        } else {
            ConfigStoreError::Usage(msg)
        }
    })?;
    let written = write_directory_rules(fs, paths, &updated, pid, token)?;
    Ok(written
        .get("rules")
        .and_then(Value::as_array)
        .and_then(|rules| {
            rules
                .iter()
                .find(|r| r.get("path").and_then(Value::as_str) == Some(rule_path))
        })
        .cloned()
        .unwrap_or(Value::Null))
}

/// Removes the directory rule matching `rule_path` exactly.
///
/// # Errors
///
/// Returns `NotFound`, `Validation`, `NotJson`, or `Io`.
pub fn remove_directory_rule(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    rule_path: &str,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let current = read_directory_rules(fs, paths)?;
    let updated = rules_core::remove_directory_rule(&current, rule_path).map_err(|detail| {
        ConfigStoreError::NotFound {
            kind: "directory rule",
            name: rule_path.to_owned(),
            detail,
        }
    })?;
    write_directory_rules(fs, paths, &updated, pid, token)?;
    Ok(())
}

/// Ensures a directory rule's identity selector references an existing pool or identity.
///
/// # Errors
///
/// Returns `NotFound` (`PoolNotFound` / `IdentityNotFound`), `DuplicateIdentityName`, or validation/IO errors.
pub fn require_rule_selector(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    selector: &str,
    is_time_zone: crate::config_schema::TimeZoneCheck<'_>,
) -> Result<(), ConfigStoreError> {
    if let Some(pool_name) = selector.strip_prefix(POOL_SELECTOR_PREFIX) {
        require_pool(fs, paths, pool_name, is_time_zone)?;
        return Ok(());
    }
    if read_identity(fs, paths, selector, is_time_zone)?.is_none() {
        return Err(identity_not_found(fs, paths, selector)?);
    }
    Ok(())
}
