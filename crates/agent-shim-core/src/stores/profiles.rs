//! Configuration profiles store (`~/.agent-shim/profiles/<name>.json`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::config_parse::parse_config_profile;
use crate::config_store::{
    ConfigFs, ConfigStoreError, config_fault_of, patch_json_fields, read_json_file,
    write_json_file_atomic,
};
use crate::keys::{KEYS, StatuslineKey};
use crate::names::{
    file_name_rule, is_file_name, is_stored_name, profile_file_path, stored_name_rule,
    unsafe_name_message,
};
use crate::paths::LayoutPaths;
use crate::profile_edits;
use crate::statusline_settings::check_layer_issues;

const UNSET_WORD: &str = "none";

/// Validated profile listing entry.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileListEntry {
    pub name: String,
    pub profile: Value,
}

/// Change to a layer's statusline settings (`set` dotted paths and `unset` dotted paths).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatuslineChange {
    pub set: BTreeMap<String, Value>,
    pub unset: Vec<String>,
}

/// Partial update to a configuration profile (`Some(None)` clears an optional field).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileChange {
    pub category: Option<Map<String, Value>>,
    pub entry: Option<Map<String, Value>>,
    pub extends: Option<Option<Vec<String>>>,
    pub description: Option<Option<String>>,
    pub launch_skip_permissions: Option<bool>,
    pub launch_remote_control: Option<bool>,
    pub launch_headroom: Option<bool>,
    pub launch_track_usage: Option<bool>,
    pub launch_provider: Option<Option<String>>,
    pub launch_proxy_bypass: Option<Option<Vec<String>>>,
    pub launch_claude_version: Option<Option<String>>,
    pub launch_delay: Option<Option<String>>,
    pub launch_pause: Option<bool>,
    pub launch_explain: Option<bool>,
    pub launch_statusline: Option<StatuslineChange>,
}

/// Computes the filesystem path for profile `name`, validating it is a safe stored name.
///
/// # Errors
///
/// Returns `ConfigStoreError::UnsafeName` when `name` is invalid.
pub fn profile_json_path(paths: &LayoutPaths, name: &str) -> Result<PathBuf, ConfigStoreError> {
    if !is_stored_name(name) {
        return Err(ConfigStoreError::UnsafeName {
            name: name.to_owned(),
            kind: "profile",
            message: unsafe_name_message(name, "configuration profile", &stored_name_rule()),
        });
    }
    profile_file_path(&paths.config_profiles_dir, name, None)
        .map(PathBuf::from)
        .map_err(Into::into)
}

/// Ensures `name` follows the stricter naming rule for newly created profiles.
///
/// # Errors
///
/// Returns `ConfigStoreError::UnsafeName` when invalid.
pub fn require_new_profile_name(name: &str) -> Result<(), ConfigStoreError> {
    if !is_file_name(name) {
        return Err(ConfigStoreError::UnsafeName {
            name: name.to_owned(),
            kind: "profile",
            message: unsafe_name_message(name, "configuration profile", &file_name_rule()),
        });
    }
    Ok(())
}

/// Whether a file exists for profile `name` (only checking existence via `lstat_kind`/`stat_kind`).
///
/// # Errors
///
/// Returns `UnsafeName` or `Io`.
pub fn profile_exists(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<bool, ConfigStoreError> {
    let path = profile_json_path(paths, name)?;
    Ok(fs
        .stat_kind(&path)
        .map_err(|err| ConfigStoreError::Io {
            path: path.clone(),
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?
        .is_some())
}

/// Reads and validates a single configuration profile, or `Ok(None)` when absent.
///
/// # Errors
///
/// Returns `UnsafeName`, `NotJson`, `Validation`, or `Io`.
pub fn read_profile(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<Option<Value>, ConfigStoreError> {
    let path = profile_json_path(paths, name)?;
    Ok(read_json_file(fs, &path, &parse_config_profile)?.map(|outcome| outcome.value))
}

/// Reads a single configuration profile or fails with `NotFound`.
///
/// # Errors
///
/// Returns `NotFound`, `UnsafeName`, `NotJson`, `Validation`, or `Io`.
pub fn require_profile_exists(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<Value, ConfigStoreError> {
    read_profile(fs, paths, name)?.ok_or_else(|| ConfigStoreError::NotFound {
        kind: "profile",
        name: name.to_owned(),
        detail: format!(
            "No configuration profile named \"{name}\". Run `agent-shim profile add {name}` first."
        ),
    })
}

/// Sorted list of `.json` profile basenames under `config_profiles_dir`.
///
/// # Errors
///
/// Propagates transient directory-read failures; missing or inaccessible dirs list none.
pub fn list_profile_names(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<Vec<String>, ConfigStoreError> {
    let dir = Path::new(&paths.config_profiles_dir);
    let entries = match fs.list_dir(dir) {
        Ok(Some(entries)) => entries,
        Ok(None) => return Ok(Vec::new()),
        Err(err) => {
            let code = fs.fault_code(&err);
            if ConfigStoreError::is_transient_io_code(code.as_deref()) {
                return Err(ConfigStoreError::Io {
                    path: dir.to_path_buf(),
                    code,
                    message: err.to_string(),
                });
            }
            return Ok(Vec::new());
        }
    };
    let mut names: Vec<String> = entries
        .into_iter()
        .filter_map(|e| e.strip_suffix(".json").map(str::to_owned))
        .collect();
    names.sort();
    Ok(names)
}

/// Lists valid profiles in sorted order, skipping broken ones via `on_invalid` and propagating transient IO faults.
///
/// # Errors
///
/// Propagates transient IO errors.
pub fn list_profiles(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    on_invalid: &mut dyn FnMut(&str, &str),
) -> Result<Vec<ProfileListEntry>, ConfigStoreError> {
    let mut out = Vec::new();
    for name in list_profile_names(fs, paths)? {
        match read_profile(fs, paths, &name) {
            Ok(Some(profile)) => out.push(ProfileListEntry { name, profile }),
            Ok(None) => {}
            Err(err) => {
                if matches!(err, ConfigStoreError::Io { .. })
                    && ConfigStoreError::is_transient_io_code(err.io_code())
                {
                    return Err(err);
                }
                on_invalid(&name, &config_fault_of(&err));
            }
        }
    }
    Ok(out)
}

/// Creates a new empty configuration profile (`{}`).
///
/// # Errors
///
/// Returns `AlreadyExists`, `UnsafeName`, or `Io`.
pub fn add_profile(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    extends: &[String],
    description: Option<&str>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    require_new_profile_name(name)?;
    let path = profile_json_path(paths, name)?;
    if fs
        .stat_kind(&path)
        .map_err(|err| ConfigStoreError::Io {
            path: path.clone(),
            code: fs.fault_code(&err),
            message: err.to_string(),
        })?
        .is_some()
    {
        return Err(ConfigStoreError::AlreadyExists {
            kind: "profile",
            name: name.to_owned(),
            detail: format!("A configuration profile named \"{name}\" already exists."),
        });
    }
    let mut content = Map::new();
    if let Some(description) = description {
        content.insert("description".to_owned(), Value::from(description));
    }
    if !extends.is_empty() {
        content.insert("extends".to_owned(), Value::from(extends.to_vec()));
    }
    let content = Value::Object(content);
    parse_config_profile(&content).map_err(|issues| ConfigStoreError::Validation {
        file: path.clone(),
        issues,
    })?;
    write_json_file_atomic(fs, &path, &content, pid, token)?;
    Ok(content)
}

/// Deletes an existing configuration profile file.
///
/// # Errors
///
/// Returns `NotFound`, `UnsafeName`, or `Io`.
pub fn remove_profile(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<(), ConfigStoreError> {
    require_profile_exists(fs, paths, name)?;
    let path = profile_json_path(paths, name)?;
    fs.remove_file(&path).map_err(|err| ConfigStoreError::Io {
        path,
        code: fs.fault_code(&err),
        message: err.to_string(),
    })
}

fn patch_profile_from_map(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    patch: &Map<String, Value>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let path = profile_json_path(paths, name)?;
    let pairs: Vec<(&str, Option<&Value>)> = patch
        .iter()
        .map(|(k, v)| (k.as_str(), (!v.is_null()).then_some(v)))
        .collect();
    patch_json_fields(fs, &path, &pairs, &parse_config_profile, pid, token)
}

/// Merges `patch` into `profile`'s `categories` map.
///
/// # Errors
///
/// Returns `NotFound`, `Usage`, `Validation`, `NotJson`, or `Io`.
pub fn set_profile_categories(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    patch: &Map<String, Value>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let existing = require_profile_exists(fs, paths, name)?;
    let cat_patch =
        profile_edits::categories_patch(&existing, patch).map_err(ConfigStoreError::Refused)?;
    let map = cat_patch.as_object().cloned().unwrap_or_default();
    patch_profile_from_map(fs, paths, name, &map, pid, token)
}

/// Merges `patch` into `profile`'s `entries` map.
///
/// # Errors
///
/// Returns `NotFound`, `Validation`, `NotJson`, or `Io`.
pub fn set_profile_entries(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    patch: &Map<String, Value>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let existing = require_profile_exists(fs, paths, name)?;
    let ent_patch = profile_edits::entries_patch(&existing, patch);
    let map = ent_patch.as_object().cloned().unwrap_or_default();
    patch_profile_from_map(fs, paths, name, &map, pid, token)
}

/// Merges `patch` (`Value::Null` clears a key) into `profile`'s `launch` block.
///
/// # Errors
///
/// Returns `NotFound`, `Validation`, `NotJson`, or `Io`.
pub fn set_profile_launch_flags(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    patch: &Map<String, Value>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    let existing = require_profile_exists(fs, paths, name)?;
    let l_patch = profile_edits::launch_patch(&existing, patch);
    let map = l_patch.as_object().cloned().unwrap_or_default();
    patch_profile_from_map(fs, paths, name, &map, pid, token)
}

/// Replaces `profile`'s `extends` and/or `description` metadata.
///
/// # Errors
///
/// Returns `NotFound`, `Validation`, `NotJson`, or `Io`.
pub fn set_profile_metadata(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    extends: Option<&[String]>,
    description: Option<Option<&str>>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    require_profile_exists(fs, paths, name)?;
    let mut patch_map = Map::new();
    if let Some(ext) = extends {
        patch_map.insert(
            "extends".to_owned(),
            Value::Array(ext.iter().map(|s| Value::String(s.clone())).collect()),
        );
    }
    if let Some(desc) = description {
        patch_map.insert(
            "description".to_owned(),
            desc.map_or(Value::Null, |s| Value::String(s.to_owned())),
        );
    }
    let meta = profile_edits::metadata_patch(&patch_map);
    let map = meta.as_object().cloned().unwrap_or_default();
    patch_profile_from_map(fs, paths, name, &map, pid, token)
}

fn find_statusline_key(path: &str) -> Result<&'static StatuslineKey, ConfigStoreError> {
    KEYS.iter().find(|key| key.path == path).ok_or_else(|| {
        ConfigStoreError::Usage(format!(
            "\"{path}\" is not a statusline setting; `agent-shim statusline keys` lists them."
        ))
    })
}

fn parse_text_list(path: &str, raw: &str) -> Result<Value, ConfigStoreError> {
    if raw.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let err = || {
        ConfigStoreError::Usage(format!(
            "{path}: \"{raw}\" is not a JSON array of strings such as [\"git\",\"describe\"]."
        ))
    };
    let parsed: Value = serde_json::from_str(raw).map_err(|_| err())?;
    let Some(items) = parsed.as_array() else {
        return Err(err());
    };
    if !items.iter().all(Value::is_string) {
        return Err(err());
    }
    Ok(parsed)
}

/// Parses `<setting>=<value>` according to the schema-derived type of `<setting>`.
///
/// # Errors
///
/// Returns `ConfigStoreError::Usage` on malformed syntax, unknown key, or invalid literal type.
pub fn parse_statusline_assignment(text: &str) -> Result<(String, Value), ConfigStoreError> {
    let Some((path, raw)) = text.split_once('=') else {
        return Err(ConfigStoreError::Usage(format!(
            "\"{text}\" is not <setting>=<value>."
        )));
    };
    if path.is_empty() {
        return Err(ConfigStoreError::Usage(format!(
            "\"{text}\" is not <setting>=<value>."
        )));
    }
    let key = find_statusline_key(path)?;
    if key.unsettable && raw == UNSET_WORD {
        return Ok((path.to_owned(), Value::Null));
    }
    let val = match key.kind.as_str() {
        "integer" => {
            if raw.trim().is_empty() {
                return Err(ConfigStoreError::Usage(format!(
                    "{path}: \"{raw}\" is not a number."
                )));
            }
            let Ok(num) = raw.parse::<f64>() else {
                return Err(ConfigStoreError::Usage(format!(
                    "{path}: \"{raw}\" is not a number."
                )));
            };
            if !num.is_finite() {
                return Err(ConfigStoreError::Usage(format!(
                    "{path}: \"{raw}\" is not a number."
                )));
            }
            serde_json::Number::from_f64(num)
                .map(Value::Number)
                .ok_or_else(|| {
                    ConfigStoreError::Usage(format!("{path}: \"{raw}\" is not a number."))
                })?
        }
        "boolean" => match raw {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => {
                return Err(ConfigStoreError::Usage(format!(
                    "{path}: \"{raw}\" is not true or false."
                )));
            }
        },
        "text" | "choice" => Value::String(raw.to_owned()),
        "colour" => {
            if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
                let n: u64 = raw.parse().map_err(|_| {
                    ConfigStoreError::Usage(format!("{path}: \"{raw}\" is not a valid colour."))
                })?;
                Value::from(n)
            } else {
                Value::String(raw.to_owned())
            }
        }
        "list" => {
            if raw.is_empty() {
                Value::Array(Vec::new())
            } else {
                Value::Array(
                    raw.split(',')
                        .map(|s| Value::String(s.to_owned()))
                        .collect(),
                )
            }
        }
        "groups" => {
            if raw.is_empty() {
                Value::Array(Vec::new())
            } else {
                Value::Array(
                    raw.split(';')
                        .map(|group| {
                            Value::Array(
                                group
                                    .split(',')
                                    .map(|s| Value::String(s.to_owned()))
                                    .collect(),
                            )
                        })
                        .collect(),
                )
            }
        }
        "textList" => parse_text_list(path, raw)?,
        other => {
            return Err(ConfigStoreError::Usage(format!(
                "{path}: unknown setting kind \"{other}\"."
            )));
        }
    };
    Ok((path.to_owned(), val))
}

fn set_dotted(target: &mut Map<String, Value>, path: &[&str], value: Value) {
    let Some((&head, rest)) = path.split_first() else {
        return;
    };
    if rest.is_empty() {
        target.insert(head.to_owned(), value);
        return;
    }
    let child = target
        .entry(head.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !child.is_object() {
        *child = Value::Object(Map::new());
    }
    if let Some(map) = child.as_object_mut() {
        set_dotted(map, rest, value);
    }
}

fn remove_dotted(target: &mut Map<String, Value>, path: &[&str]) {
    let Some((&head, rest)) = path.split_first() else {
        return;
    };
    if rest.is_empty() {
        target.remove(head);
        return;
    }
    if let Some(Value::Object(child)) = target.get_mut(head) {
        remove_dotted(child, rest);
        if child.is_empty() {
            target.remove(head);
        }
    }
}

/// Applies `change` to an existing `launch.statusline` object and validates against `StatuslineLayer`.
///
/// # Errors
///
/// Returns `ConfigStoreError::Usage` naming unknown keys or schema errors.
pub fn apply_statusline_change(
    existing: Option<&Value>,
    change: &StatuslineChange,
) -> Result<Option<Value>, ConfigStoreError> {
    let mut draft = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (path, value) in &change.set {
        find_statusline_key(path)?;
        let parts: Vec<&str> = path.split('.').collect();
        set_dotted(&mut draft, &parts, value.clone());
    }
    for path in &change.unset {
        find_statusline_key(path)?;
        let parts: Vec<&str> = path.split('.').collect();
        remove_dotted(&mut draft, &parts);
    }
    let val = Value::Object(draft);
    let checked = check_layer_issues(&val).map_err(|issues| {
        let joined = issues
            .into_iter()
            .map(|(p, m)| format!("{}: {m}", p.join(".")))
            .collect::<Vec<_>>()
            .join("; ");
        ConfigStoreError::Usage(format!("statusline: {joined}."))
    })?;
    Ok(checked
        .as_object()
        .is_some_and(|m| !m.is_empty())
        .then_some(checked))
}

/// Applies every field in `change` to profile `name`, returning whether anything changed.
///
/// # Errors
///
/// Returns `NotFound`, `Usage`, `Validation`, `NotJson`, or `Io`.
pub fn apply_profile_change(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    change: &ProfileChange,
    pid: u32,
    token: &str,
) -> Result<bool, ConfigStoreError> {
    let mut touched = false;
    if let Some(cat) = &change.category {
        set_profile_categories(fs, paths, name, cat, pid, token)?;
        touched = true;
    }
    if let Some(ent) = &change.entry {
        set_profile_entries(fs, paths, name, ent, pid, token)?;
        touched = true;
    }
    if change.extends.is_some() || change.description.is_some() {
        let ext: Option<&[String]> = match &change.extends {
            Some(Some(v)) => Some(v.as_slice()),
            Some(None) => Some(&[]),
            None => None,
        };
        let desc: Option<Option<&str>> = change.description.as_ref().map(|opt| opt.as_deref());
        set_profile_metadata(fs, paths, name, ext, desc, pid, token)?;
        touched = true;
    }
    let mut launch_changes = Map::new();
    if let Some(v) = change.launch_skip_permissions {
        launch_changes.insert("skipPermissions".to_owned(), Value::Bool(v));
    }
    if let Some(v) = change.launch_remote_control {
        launch_changes.insert("remoteControl".to_owned(), Value::Bool(v));
    }
    if let Some(v) = change.launch_headroom {
        launch_changes.insert("headroom".to_owned(), Value::Bool(v));
    }
    if let Some(v) = change.launch_track_usage {
        launch_changes.insert("trackUsage".to_owned(), Value::Bool(v));
    }
    if let Some(opt) = &change.launch_proxy_bypass {
        launch_changes.insert(
            "proxyBypass".to_owned(),
            match opt {
                Some(list) => Value::Array(list.iter().map(|s| Value::String(s.clone())).collect()),
                None => Value::Null,
            },
        );
    }
    if let Some(opt) = &change.launch_provider {
        launch_changes.insert(
            "provider".to_owned(),
            opt.as_ref()
                .map_or(Value::Null, |s| Value::String(s.clone())),
        );
    }
    if let Some(opt) = &change.launch_claude_version {
        launch_changes.insert(
            "claudeVersion".to_owned(),
            opt.as_ref()
                .map_or(Value::Null, |s| Value::String(s.clone())),
        );
    }
    if let Some(opt) = &change.launch_delay {
        launch_changes.insert(
            "delay".to_owned(),
            opt.as_ref()
                .map_or(Value::Null, |s| Value::String(s.clone())),
        );
    }
    if let Some(v) = change.launch_pause {
        launch_changes.insert("pause".to_owned(), Value::Bool(v));
    }
    if let Some(v) = change.launch_explain {
        launch_changes.insert("explain".to_owned(), Value::Bool(v));
    }
    if let Some(sl_change) = &change.launch_statusline {
        let existing_profile = require_profile_exists(fs, paths, name)?;
        let existing_sl = existing_profile
            .get("launch")
            .and_then(|l| l.get("statusline"));
        let next_sl = apply_statusline_change(existing_sl, sl_change)?;
        launch_changes.insert("statusline".to_owned(), next_sl.unwrap_or(Value::Null));
    }
    if !launch_changes.is_empty() {
        set_profile_launch_flags(fs, paths, name, &launch_changes, pid, token)?;
        touched = true;
    }
    Ok(touched)
}
