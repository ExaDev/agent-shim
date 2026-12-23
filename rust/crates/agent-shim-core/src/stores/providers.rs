//! Providers store (`providers/<name>.json`), provider aliases (`provider-aliases.json`), and provider rename.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::config_parse::{UrlParser, parse_provider};
use crate::config_read::array_index;
use crate::config_schema::TimeZoneCheck;
use crate::config_store::{
    ConfigFs, ConfigStoreError, IgnoredKeys, config_fault_of, in_order_of, note_ignored_keys,
    read_json_file, read_raw_json, restore_ignored_keys, strip_unknown_keys_and_parse,
    write_json_file_atomic,
};
use crate::model_refs::map_model_refs;
use crate::names::{
    is_file_name, is_stored_name, provider_file_path, require_new_provider_name, stored_name_rule,
    unsafe_name_message,
};
use crate::paths::LayoutPaths;
use crate::provider_edits::{add_provider_candidate, update_provider_candidate};
use crate::provider_files::{legacy_provider_conversion, provider_names};
use crate::runtime_shapes::provider_aliases_result;

use super::directory_rules::{read_directory_rules, write_directory_rules};
use super::identities::{
    cache_file_name_for, list_identities, provider_cache_key, require_no_unreachable_identities,
    set_identity_provider,
};
use super::profiles::{list_profiles, profile_json_path};
use super::route_overrides::{
    read_route_overrides, route_overrides_renamed, write_route_overrides,
};
use super::{patch_global_config, read_global_config, require_unreserved_provider_name};

/// One valid provider entry returned by [`list_providers`].
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderListEntry {
    pub name: String,
    pub provider: Value,
}

/// One diagnostic finding on `provider-aliases.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AliasFinding {
    pub level: &'static str, // "pass" | "warn" | "fail"
    pub alias: String,
    pub message: String,
}

/// Summary returned by [`rename_provider`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameProviderReport {
    pub from: String,
    pub to: String,
    pub moved: Vec<String>,
    pub rewritten: Vec<String>,
}

/// Computes `providers/<name>.json`, validating `name` is a safe stored name.
///
/// # Errors
///
/// Returns `ConfigStoreError::UnsafeName` when invalid.
pub fn provider_json_path(paths: &LayoutPaths, name: &str) -> Result<PathBuf, ConfigStoreError> {
    if !is_stored_name(name) {
        return Err(ConfigStoreError::UnsafeName {
            name: name.to_owned(),
            kind: "provider",
            message: unsafe_name_message(name, "provider", &stored_name_rule()),
        });
    }
    provider_file_path(&paths.providers_dir, name, None)
        .map(PathBuf::from)
        .map_err(Into::into)
}

/// Validates and parses a raw provider JSON document, surfacing legacy token-file conversion errors cleanly.
///
/// # Errors
///
/// Returns `LegacyProvider` or `Validation`.
pub fn parse_provider_file(
    path: &Path,
    raw: &Value,
    parse_url: UrlParser<'_>,
) -> Result<Value, ConfigStoreError> {
    if let Ok(raw_str) = serde_json::to_string(raw)
        && let Some(conversion) = legacy_provider_conversion(&raw_str)
    {
        return Err(ConfigStoreError::LegacyProvider {
            file: path.to_path_buf(),
            message: format!(
                "{} uses legacy provider credential fields ({}); convert with: {}",
                path.display(),
                conversion.fields.join(", "),
                conversion.replacement
            ),
        });
    }
    let (value, _) =
        strip_unknown_keys_and_parse(raw, &|v| parse_provider(v, parse_url)).map_err(|issues| {
            ConfigStoreError::Validation {
                file: path.to_path_buf(),
                issues,
            }
        })?;
    Ok(value)
}

/// Whether `<providers_dir>/<name>.json` exists.
///
/// # Errors
///
/// Returns `UnsafeName` or `Io`.
pub fn provider_exists(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<bool, ConfigStoreError> {
    let path = provider_json_path(paths, name)?;
    Ok(fs
        .stat_kind(&path)
        .map_err(|err| ConfigStoreError::Io {
            path,
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?
        .is_some())
}

/// Reads and validates a single provider definition, or `Ok(None)` when absent.
///
/// # Errors
///
/// Returns `UnsafeName`, `NotJson`, `LegacyProvider`, `Validation`, or `Io`.
pub fn read_provider(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    parse_url: UrlParser<'_>,
) -> Result<Option<Value>, ConfigStoreError> {
    Ok(read_provider_with_ignored(fs, paths, name, parse_url)?.map(|(provider, _)| provider))
}

/// Reads and validates a single provider definition with the keys it holds that this release does not know, which a write must put back.
///
/// # Errors
///
/// Returns `UnsafeName`, `NotJson`, `LegacyProvider`, `Validation`, or `Io`.
pub fn read_provider_with_ignored(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    parse_url: UrlParser<'_>,
) -> Result<Option<(Value, Vec<IgnoredKeys>)>, ConfigStoreError> {
    let path = provider_json_path(paths, name)?;
    let Some((raw, raw_text)) = read_raw_json(fs, &path)? else {
        return Ok(None);
    };
    if let Some(conversion) = legacy_provider_conversion(&raw_text) {
        return Err(ConfigStoreError::LegacyProvider {
            file: path,
            message: format!(
                "Legacy provider configuration ({}): replace with {}",
                conversion.fields.join(", "),
                conversion.replacement
            ),
        });
    }
    let (value, ignored) = strip_unknown_keys_and_parse(&raw, &|v| parse_provider(v, parse_url))
        .map_err(|issues| ConfigStoreError::Validation {
            file: path.clone(),
            issues,
        })?;
    note_ignored_keys(&path.to_string_lossy(), &ignored);
    Ok(Some((value, ignored)))
}

/// Sorted provider names in `providers_dir`.
///
/// # Errors
///
/// Propagates transient directory-read failures.
pub fn list_provider_names(
    fs: &dyn ConfigFs,
    providers_dir: &Path,
) -> Result<Vec<String>, ConfigStoreError> {
    let entries = match fs.list_dir(providers_dir) {
        Ok(Some(entries)) => entries,
        Ok(None) => return Ok(Vec::new()),
        Err(err) => {
            let code = fs.fault_code(&err);
            if ConfigStoreError::is_transient_io_code(code.as_deref()) {
                return Err(ConfigStoreError::Io {
                    path: providers_dir.to_path_buf(),
                    code,
                    message: err.to_string(),
                });
            }
            return Ok(Vec::new());
        }
    };
    Ok(provider_names(&entries))
}

/// Lists all valid provider definitions in sorted order, skipping invalid ones via `on_invalid`.
///
/// # Errors
///
/// Propagates transient IO errors.
pub fn list_providers(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    parse_url: UrlParser<'_>,
    on_invalid: &mut dyn FnMut(&str, &str),
) -> Result<Vec<ProviderListEntry>, ConfigStoreError> {
    let mut out = Vec::new();
    for name in list_provider_names(fs, Path::new(&paths.providers_dir))? {
        match read_provider(fs, paths, &name, parse_url) {
            Ok(Some(provider)) => out.push(ProviderListEntry { name, provider }),
            Ok(None) => {}
            Err(err) => {
                if matches!(err, ConfigStoreError::Io { .. })
                    && ConfigStoreError::is_transient_io_code(err.io_code())
                {
                    return Err(err);
                }
                // A file that cannot be read says why by its code; any other fault says what is wrong in its own words, as the error describes it.
                let message = if matches!(err, ConfigStoreError::Io { .. }) {
                    format!("its file cannot be read ({})", config_fault_of(&err))
                } else {
                    err.to_string()
                };
                on_invalid(&name, &message);
            }
        }
    }
    Ok(out)
}

/// Human-readable summary of where a provider sends sessions.
#[must_use]
pub fn describe_provider_endpoint(provider: &Value) -> String {
    match provider
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http")
    {
        "codex" => "codex translation daemon".to_owned(),
        "antigravity" => {
            let mode = provider
                .get("antigravity")
                .and_then(|a| a.get("mode"))
                .and_then(Value::as_str)
                .unwrap_or("cloud");
            if mode == "local" {
                "antigravity local (ACP daemon)".to_owned()
            } else {
                "antigravity cloud (Gemini API)".to_owned()
            }
        }
        "router" => "the models block".to_owned(),
        _ => provider
            .get("baseUrl")
            .and_then(Value::as_str)
            .map_or_else(String::new, display_base_url),
    }
}

fn display_base_url(raw: &str) -> String {
    // Strip userinfo if embedded cleanly without requiring `url` crate inside core.
    if let Some((scheme, rest)) = raw.split_once("://")
        && let Some((authority, tail)) = rest.split_once('/')
    {
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        return format!("{scheme}://{host}/{tail}");
    }
    if let Some((scheme, rest)) = raw.split_once("://")
        && let Some((_, host)) = rest.rsplit_once('@')
    {
        return format!("{scheme}://{host}");
    }
    raw.to_owned()
}

/// Creates a new provider definition file from `input` JSON (shaped as `add_provider_candidate` expects).
///
/// # Errors
///
/// Returns `AlreadyExists`, `UnsafeName`, `KindMismatch`, `Validation`, or `Io`.
pub fn add_provider(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    input: &Value,
    parse_url: UrlParser<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    if provider_exists(fs, paths, name)? {
        return Err(ConfigStoreError::AlreadyExists {
            kind: "provider",
            name: name.to_owned(),
            detail: format!("A provider named \"{name}\" already exists."),
        });
    }
    require_new_provider_name(name)?;
    require_unreserved_provider_name(name)?;
    let candidate = add_provider_candidate(input).map_err(ConfigStoreError::KindMismatch)?;
    let path = provider_json_path(paths, name)?;
    let validated =
        parse_provider(&candidate, parse_url).map_err(|issues| ConfigStoreError::Validation {
            file: path.clone(),
            issues,
        })?;
    let validated = in_order_of(&candidate, validated);
    write_json_file_atomic(fs, &path, &validated, pid, token)?;
    Ok(validated)
}

/// Updates an existing provider definition in place.
///
/// # Errors
///
/// Returns `NotFound`, `KindMismatch`, `Validation`, `NotJson`, or `Io`.
pub fn update_provider(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    input: &Value,
    parse_url: UrlParser<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let (existing, ignored) =
        read_provider_with_ignored(fs, paths, name, parse_url)?.ok_or_else(|| {
            ConfigStoreError::NotFound {
                kind: "provider",
                name: name.to_owned(),
                detail: format!(
                    "No provider named \"{name}\". Run `agent-shim provider add {name}` first."
                ),
            }
        })?;
    let candidate = update_provider_candidate(&existing, name, input)
        .map_err(ConfigStoreError::KindMismatch)?;
    let path = provider_json_path(paths, name)?;
    let validated =
        parse_provider(&candidate, parse_url).map_err(|issues| ConfigStoreError::Validation {
            file: path.clone(),
            issues,
        })?;
    let validated = in_order_of(&candidate, validated);
    // What the file held that this release does not read is written back with the change.
    let written = restore_ignored_keys(validated.clone(), &ignored);
    write_json_file_atomic(fs, &path, &written, pid, token)?;
    Ok(validated)
}

fn provider_cache_file_path(paths: &LayoutPaths, provider_name: &str) -> PathBuf {
    Path::new(&paths.root)
        .join("credential-cache")
        .join(cache_file_name_for(&provider_cache_key(provider_name)))
}

/// Deletes a provider definition and any matching file credential-cache entry.
///
/// # Errors
///
/// Returns `NotFound`, `UnsafeName`, or `Io`.
pub fn remove_provider(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<(), ConfigStoreError> {
    if !provider_exists(fs, paths, name)? {
        return Err(ConfigStoreError::NotFound {
            kind: "provider",
            name: name.to_owned(),
            detail: format!(
                "No provider named \"{name}\". Run `agent-shim provider add {name}` first."
            ),
        });
    }
    let path = provider_json_path(paths, name)?;
    fs.remove_file(&path).map_err(|err| ConfigStoreError::Io {
        path,
        code: fs.fault_code(&err),
        message: err.to_string(),
    })?;
    let cache_path = provider_cache_file_path(paths, name);
    if let Ok(Some(text)) = fs.read_utf8(&cache_path)
        && let Ok(val) = serde_json::from_str::<Value>(&text)
    {
        let owner = val.get("owner").and_then(Value::as_str);
        if owner.is_none() || owner == Some(provider_cache_key(name).as_str()) {
            let _ = fs.remove_file(&cache_path);
        }
    }
    Ok(())
}

/// Reads `provider-aliases.json` or returns an empty map when absent.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_provider_aliases(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<BTreeMap<String, String>, ConfigStoreError> {
    Ok(read_aliases_in_order(fs, paths)?.into_iter().collect())
}

/// The aliases in the order the file records them, which a rewrite keeps.
fn read_aliases_in_order(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<(String, String)>, ConfigStoreError> {
    let path = Path::new(&paths.provider_aliases_file);
    let Some(outcome) = read_json_file(fs, path, &provider_aliases_result)? else {
        return Ok(Vec::new());
    };
    Ok(ordered_aliases(&outcome.value))
}

/// The aliases of a parsed aliases file in the order `Object.entries` lists them: names that are array indexes first, ascending, then the rest as the file records them.
pub(crate) fn ordered_aliases(document: &Value) -> Vec<(String, String)> {
    let mut aliases: Vec<(String, String)> = document
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
        .collect();
    aliases.sort_by_key(|(name, _)| array_index(name).map_or((true, 0), |index| (false, index)));
    aliases
}

/// Writes `provider-aliases.json`, removing it when empty.
///
/// # Errors
///
/// Returns `Io`.
pub fn write_provider_aliases(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    aliases: &BTreeMap<String, String>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let ordered: Vec<(String, String)> = aliases
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    write_aliases_in_order(fs, paths, &ordered, pid, token)
}

fn write_aliases_in_order(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    aliases: &[(String, String)],
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let path = Path::new(&paths.provider_aliases_file);
    if aliases.is_empty() {
        match fs.remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if fs.fault_code(&err).as_deref() == Some("ENOENT") => return Ok(()),
            Err(err) => {
                return Err(ConfigStoreError::Io {
                    path: path.to_path_buf(),
                    code: fs.fault_code(&err),
                    message: err.to_string(),
                });
            }
        }
    }
    let obj: Map<String, Value> = aliases
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    write_json_file_atomic(fs, path, &Value::Object(obj), pid, token)
}

/// Resolves `name` via defined provider predicate first, falling back to `aliases`.
pub fn canonical_provider_name(
    name: &str,
    defined: &dyn Fn(&str) -> bool,
    aliases: &dyn Fn() -> BTreeMap<String, String>,
) -> String {
    if defined(name) {
        return name.to_owned();
    }
    aliases()
        .get(name)
        .cloned()
        .unwrap_or_else(|| name.to_owned())
}

/// Computes the next aliases after provider `from` is renamed to `to`, keeping the order of the ones already recorded and adding a new one last.
#[must_use]
pub fn aliases_after_rename(
    aliases: &[(String, String)],
    from: &str,
    to: &str,
) -> Vec<(String, String)> {
    let mut next: Vec<(String, String)> = aliases
        .iter()
        .filter(|(alias, _)| alias != to)
        .map(|(alias, target)| {
            let new_target = if target == from { to } else { target };
            (alias.clone(), new_target.to_owned())
        })
        .collect();
    match next.iter_mut().find(|(alias, _)| alias == from) {
        Some((_, target)) => to.clone_into(target),
        None => next.push((from.to_owned(), to.to_owned())),
    }
    next
}

/// Sorted list of former names recorded for `name`.
#[must_use]
pub fn aliases_of(aliases: &BTreeMap<String, String>, name: &str) -> Vec<String> {
    let mut list: Vec<String> = aliases
        .iter()
        .filter(|(_, target)| target.as_str() == name)
        .map(|(alias, _)| alias.clone())
        .collect();
    list.sort();
    list
}

/// Removes former name `alias` from `provider-aliases.json`.
///
/// # Errors
///
/// Returns `NotFound`, `NotJson`, `Validation`, or `Io`.
pub fn remove_provider_alias(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    alias: &str,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut aliases = read_aliases_in_order(fs, paths)?;
    let recorded = aliases.len();
    aliases.retain(|(name, _)| name != alias);
    if aliases.len() == recorded {
        return Err(ConfigStoreError::NotFound {
            kind: "provider alias",
            name: alias.to_owned(),
            detail: format!(
                "\"{alias}\" is not a former provider name. `agent-shim provider list` shows the ones recorded."
            ),
        });
    }
    write_aliases_in_order(fs, paths, &aliases, pid, token)
}

/// Doctor findings for `provider-aliases.json` given currently defined providers.
#[must_use]
pub fn alias_findings(
    aliases: &[(String, String)],
    provider_names: &BTreeSet<String>,
) -> Vec<AliasFinding> {
    aliases
        .iter()
        .map(|(alias, target)| {
            if !provider_names.contains(target) {
                AliasFinding {
                    level: "fail",
                    alias: alias.clone(),
                    message: format!(
                        "{alias} is recorded as a former name of {target}, which is not a provider. Run `agent-shim provider unalias {alias}`."
                    ),
                }
            } else if provider_names.contains(alias) {
                AliasFinding {
                    level: "warn",
                    alias: alias.clone(),
                    message: format!(
                        "{alias} is both a provider and a recorded former name of {target}; the provider wins. Run `agent-shim provider unalias {alias}`."
                    ),
                }
            } else {
                AliasFinding {
                    level: "pass",
                    alias: alias.clone(),
                    message: format!(
                        "{alias} is a former name of {target}, still honoured for sessions launched under it. Run `agent-shim provider unalias {alias}` once none is running."
                    ),
                }
            }
        })
        .collect()
}

/// Rewrites `launch.provider` when it names `from`.
#[must_use]
pub fn renamed_launch(launch: Option<&Value>, from: &str, to: &str) -> Option<Value> {
    let obj = launch?.as_object()?;
    if obj.get("provider").and_then(Value::as_str) != Some(from) {
        return None;
    }
    let mut next = obj.clone();
    next.insert("provider".to_owned(), Value::String(to.to_owned()));
    Some(Value::Object(next))
}

fn rename_provider_ref(reference: &str, from: &str, to: &str) -> String {
    if let Some(rest) = reference.strip_prefix(&format!("{from}/")) {
        format!("{to}/{rest}")
    } else if reference == from {
        to.to_owned()
    } else {
        reference.to_owned()
    }
}

/// Rewrites every `<from>/...` or bare `<from>` reference inside a `models` block.
#[must_use]
pub fn renamed_models(models: &Value, from: &str, to: &str) -> Option<Value> {
    let renamed = map_model_refs(models, &|r| rename_provider_ref(r, from, to));
    (renamed != *models).then_some(renamed)
}

/// Renames provider `from` to `to`, recording an alias and updating all config, profile, identity, rule, route-override, and route references.
///
/// # Errors
///
/// Returns `Usage`, `UnsafeName`, `NotFound`, `AlreadyExists`, `Validation`, `NotJson`, or `Io`.
#[allow(clippy::too_many_arguments)]
pub fn rename_provider(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    from: &str,
    to: &str,
    is_time_zone: TimeZoneCheck<'_>,
    parse_url: UrlParser<'_>,
    pid: u32,
    token: &str,
) -> Result<RenameProviderReport, ConfigStoreError> {
    if from == to {
        return Err(ConfigStoreError::Usage(format!(
            "\"{from}\" is already the provider's name."
        )));
    }
    if !is_file_name(to) {
        require_new_provider_name(to)?;
    }
    require_unreserved_provider_name(to)?;
    if !provider_exists(fs, paths, from)? {
        return Err(ConfigStoreError::NotFound {
            kind: "provider",
            name: from.to_owned(),
            detail: format!(
                "No provider named \"{from}\". Run `agent-shim provider add {from}` first."
            ),
        });
    }
    if provider_exists(fs, paths, to)? {
        return Err(ConfigStoreError::AlreadyExists {
            kind: "provider",
            name: to.to_owned(),
            detail: format!("A provider named \"{to}\" already exists."),
        });
    }
    require_no_unreachable_identities(
        fs,
        paths,
        &format!("rename provider \"{from}\" to \"{to}\""),
        "an identity there that names the provider could not be updated",
    )?;

    let from_path = provider_json_path(paths, from)?;
    let to_path = provider_json_path(paths, to)?;
    // The alias is recorded before the file moves, so a session launched under the old name is served throughout.
    let previous = read_aliases_in_order(fs, paths)?;
    let next = aliases_after_rename(&previous, from, to);
    write_aliases_in_order(fs, paths, &next, pid, token)?;
    if let Err(err) = fs.rename(&from_path, &to_path) {
        write_aliases_in_order(fs, paths, &previous, pid, token)?;
        return Err(ConfigStoreError::Io {
            path: from_path,
            code: fs.fault_code(&err),
            message: err.to_string(),
        });
    }
    // The credential cached under the old name moves with the provider, through the cache's own port.
    let moved = vec![format!("providers/{from}.json -> providers/{to}.json")];

    let mut rewritten = Vec::new();
    if let Some(global) = read_global_config(fs, paths, is_time_zone)? {
        let g_launch = renamed_launch(global.value.get("launch"), from, to);
        let g_models = global
            .value
            .get("models")
            .and_then(|m| renamed_models(m, from, to));
        if g_launch.is_some() || g_models.is_some() {
            let mut fields: Vec<(&str, Option<&Value>)> = Vec::new();
            if let Some(ref l) = g_launch {
                fields.push(("launch", Some(l)));
            }
            if let Some(ref m) = g_models {
                fields.push(("models", Some(m)));
            }
            patch_global_config(fs, paths, &fields, is_time_zone, pid, token)?;
            rewritten.push("config.json".to_owned());
        }
    }

    let mut skipped_profiles = |_n: &str, _msg: &str| {};
    for entry in list_profiles(fs, paths, &mut skipped_profiles)? {
        let p_launch = renamed_launch(entry.profile.get("launch"), from, to);
        let p_models = entry
            .profile
            .get("models")
            .and_then(|m| renamed_models(m, from, to));
        if p_launch.is_some() || p_models.is_some() {
            let mut fields: Vec<(&str, Option<&Value>)> = Vec::new();
            if let Some(ref l) = p_launch {
                fields.push(("launch", Some(l)));
            }
            if let Some(ref m) = p_models {
                fields.push(("models", Some(m)));
            }
            let path = profile_json_path(paths, &entry.name)?;
            crate::config_store::patch_json_fields(
                fs,
                &path,
                &fields,
                &crate::config_parse::parse_config_profile,
                pid,
                token,
            )?;
            rewritten.push(format!("profile {}", entry.name));
        }
    }

    for entry in list_identities(fs, paths, is_time_zone)? {
        if let Some(id_val) = entry.identity
            && id_val.get("provider").and_then(Value::as_str) == Some(from)
        {
            set_identity_provider(fs, paths, &entry.name, Some(to), is_time_zone, pid, token)?;
            rewritten.push(format!("identity {}", entry.name));
        }
    }

    let rules_doc = read_directory_rules(fs, paths)?;
    if let Some(rules) = rules_doc.get("rules").and_then(Value::as_array) {
        let mut next_rules = Vec::with_capacity(rules.len());
        let mut any_changed = false;
        for rule in rules {
            let r_launch = renamed_launch(rule.get("launch"), from, to);
            let r_models = rule.get("models").and_then(|m| renamed_models(m, from, to));
            if r_launch.is_none() && r_models.is_none() {
                next_rules.push(rule.clone());
            } else {
                any_changed = true;
                let mut updated = rule.as_object().cloned().unwrap_or_default();
                if let Some(l) = r_launch {
                    updated.insert("launch".to_owned(), l);
                }
                if let Some(m) = r_models {
                    updated.insert("models".to_owned(), m);
                }
                if let Some(rule_path) = rule.get("path").and_then(Value::as_str) {
                    rewritten.push(format!("rule {rule_path}"));
                }
                next_rules.push(Value::Object(updated));
            }
        }
        if any_changed {
            let mut next_doc = rules_doc.as_object().cloned().unwrap_or_default();
            next_doc.insert("rules".to_owned(), Value::Array(next_rules));
            write_directory_rules(fs, paths, &Value::Object(next_doc), pid, token)?;
        }
    }

    let overrides = read_route_overrides(fs, paths)?;
    if let Some((next_overrides, _)) = route_overrides_renamed(&overrides, "provider", from, to) {
        write_route_overrides(fs, paths, &next_overrides, pid, token)?;
        rewritten.push("route overrides".to_owned());
    }

    let mut skipped_providers = |_n: &str, _msg: &str| {};
    for entry in list_providers(fs, paths, parse_url, &mut skipped_providers)? {
        if entry
            .provider
            .get("kind")
            .and_then(Value::as_str)
            .is_none_or(|k| k == "http")
            && let Some(routes) = entry.provider.get("routes").and_then(Value::as_array)
            && routes
                .iter()
                .any(|r| r.get("provider").and_then(Value::as_str) == Some(from))
        {
            let updated_routes: Vec<Value> = routes
                .iter()
                .map(|r| {
                    if r.get("provider").and_then(Value::as_str) == Some(from) {
                        let mut obj = r.as_object().cloned().unwrap_or_default();
                        obj.insert("provider".to_owned(), Value::String(to.to_owned()));
                        Value::Object(obj)
                    } else {
                        r.clone()
                    }
                })
                .collect();
            let mut next_prov = entry.provider.as_object().cloned().unwrap_or_default();
            next_prov.insert("routes".to_owned(), Value::Array(updated_routes));
            let path = provider_json_path(paths, &entry.name)?;
            write_json_file_atomic(fs, &path, &Value::Object(next_prov), pid, token)?;
            rewritten.push(format!("provider {} routes", entry.name));
        }
    }

    Ok(RenameProviderReport {
        from: from.to_owned(),
        to: to.to_owned(),
        moved,
        rewritten,
    })
}

/// Resolves the canonical provider name from CLI override, cascade `launch.provider`, or identity `provider`.
#[must_use]
pub fn selected_provider_name(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    cli_provider: Option<&str>,
    cascade_provider: Option<&str>,
    identity_provider: Option<&str>,
    parse_url: UrlParser<'_>,
) -> Option<String> {
    let named = cli_provider
        .filter(|s| !s.is_empty())
        .or(cascade_provider)
        .or(identity_provider)?;
    Some(canonical_provider_name(
        named,
        &|candidate| {
            read_provider(fs, paths, candidate, parse_url)
                .ok()
                .flatten()
                .is_some()
        },
        &|| read_provider_aliases(fs, paths).unwrap_or_default(),
    ))
}
