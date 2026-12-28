//! Loading the configuration files a launch's cascade is built from, and resolving the statusline's settings through it.
//!
//! Every file is read as the TypeScript reads it and accepted only when its schema accepts it exactly. A file the TypeScript would read with a warning (a key this version does not know), or fail on, is not read here: the caller is told to hand the call to the TypeScript, so a call is never answered differently.

use std::cell::RefCell;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::config_parse::{
    Parsed, parse_config_profile, parse_directory_rules, parse_global_config, parse_identity,
    parse_portable_config,
};
use crate::config_read::{ConfigRead, read_config_text};
use crate::config_schema::{
    category_map, config_profile_accepted, directory_rules_accepted, global_config_accepted,
    identity_accepted, portable_config_accepted,
};
use crate::config_store::{ConfigStoreError, note_ignored_keys, strip_unknown_keys_and_parse};
use crate::enrich::identity_of;
use crate::path_join::join_path;
use crate::path_norm::{expand_tilde, normalise_rule_path};
use crate::paths::LayoutPaths;
use crate::ports::{EntryKind, Ports};
use crate::resolve::extends::ProfileSource;
use crate::resolve::flatten::flatten_layers;
use crate::resolve::types::Severity;
use crate::resolve::walk::{
    CascadeInput, ConfigSource, DirectoryLevel, assemble_cascade, walk_directory_ancestors,
};
use crate::statusline_settings::check_layer;

const PORTABLE_CONFIG_FILENAME: &str = ".agent-shim.json";
const PORTABLE_LOCAL_CONFIG_FILENAME: &str = ".agent-shim.local.json";
const LEGACY_PORTABLE_CONFIG_FILENAME: &str = ".claude-use.json";
const LEGACY_PORTABLE_LOCAL_CONFIG_FILENAME: &str = ".claude-use.local.json";

/// Why the cascade was not resolved here: the caller hands the call to the TypeScript, which reads the same files and reports whatever is wrong with them in its own words.
#[derive(Debug, PartialEq, Eq)]
pub struct NotExact(pub String);

fn not_exact<T>(reason: impl Into<String>) -> Result<T, NotExact> {
    Err(NotExact(reason.into()))
}

/// The settings of a configuration file, with the category maps the schemas expand (`all`) already expanded, as the TypeScript's parsed files hold them.
fn parsed(config: &Value) -> Value {
    let mut config = config.clone();
    expand_categories(&mut config);
    if let Some(rules) = config.get_mut("rules").and_then(Value::as_array_mut) {
        rules.iter_mut().for_each(expand_categories);
    }
    config
}

fn expand_categories(config: &mut Value) {
    if let Some(expanded) = config.get("categories").and_then(category_map) {
        config["categories"] = expanded;
    }
}

/// A file read and accepted: its settings and the orders its entries were written in.
struct Loaded {
    config: Value,
    entry_order: Vec<String>,
    rule_entry_orders: Vec<Vec<String>>,
    filepath: String,
}

/// Reads a file the way a configuration file is read. None when it holds nothing or is not there; an error when it is there and cannot be read, is not JSON, or is not exactly what `accepts` takes.
fn load(
    ports: &dyn Ports,
    filepath: &str,
    accepts: &dyn Fn(&Value) -> bool,
) -> Result<Option<Loaded>, NotExact> {
    let Some(text) = ports.read_text(filepath) else {
        return if ports.entry_kind(filepath).is_some() {
            not_exact(format!("{filepath} cannot be read"))
        } else {
            Ok(None)
        };
    };
    match read_config_text(&text) {
        ConfigRead::Absent => Ok(None),
        ConfigRead::NotJson => not_exact(format!("{filepath} is not JSON")),
        ConfigRead::Value {
            value,
            entry_order,
            rule_entry_orders,
        } => {
            if !accepts(&value) {
                return not_exact(format!(
                    "{filepath} is not exactly the shape this build reads"
                ));
            }
            Ok(Some(Loaded {
                config: parsed(&value),
                entry_order,
                rule_entry_orders,
                filepath: filepath.to_owned(),
            }))
        }
    }
}

fn source_of(loaded: &Loaded) -> ConfigSource {
    ConfigSource {
        config: loaded.config.clone(),
        entry_order: Some(loaded.entry_order.clone()),
        filepath: loaded.filepath.clone(),
    }
}

/// Everything the cascade of one directory is built from, read once.
struct Files {
    global: Option<Loaded>,
    rules_file: Option<Loaded>,
    portable: Vec<(String, Option<Loaded>, Option<Loaded>)>,
}

fn portable_in(
    ports: &dyn Ports,
    dir: &str,
    current: &str,
    legacy: &str,
) -> Result<Option<Loaded>, NotExact> {
    match load(ports, &join_path(dir, current), &portable_config_accepted)? {
        Some(found) => Ok(Some(found)),
        None => load(ports, &join_path(dir, legacy), &portable_config_accepted),
    }
}

/// The deepest directory-level `identity` pin and `configProfile` selection that apply, without resolving the cascade.
fn directory_config_profile(levels: &[DirectoryLevel]) -> Option<String> {
    let mut selected = None;
    for level in levels {
        for source in level
            .portable
            .iter()
            .chain(level.rules.iter())
            .chain(level.portable_local.iter())
        {
            if let Some(profile) = source.config.get("configProfile").and_then(Value::as_str) {
                selected = Some(profile.to_owned());
            }
        }
    }
    selected
}

fn is_non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

/// The statusline settings one render draws with, resolved through the cascade a launch in this session would assemble: the settings its `launch.statusline` holds after every layer is folded, or None when no layer sets any.
pub fn statusline_settings_from_cascade(
    ports: &dyn Ports,
    paths: &LayoutPaths,
    env: &std::collections::BTreeMap<String, String>,
    cwd: &str,
    home: &str,
    is_time_zone: &dyn Fn(&str) -> bool,
) -> Result<Option<Value>, NotExact> {
    let global = load(ports, &paths.global_config_file, &|value| {
        global_config_accepted(value, is_time_zone)
    })?;
    let rules_file = load(
        ports,
        &paths.directory_rules_file,
        &directory_rules_accepted,
    )?;
    let limit = global
        .as_ref()
        .and_then(|global| global.config.get("walkUpLimit"))
        .and_then(Value::as_str)
        .map(|limit| expand_tilde(limit, home));
    let mut files = Files {
        global,
        rules_file,
        portable: Vec::new(),
    };
    let directories = walk_directory_ancestors(cwd, home, limit.as_deref(), &|_| true);
    let mut levels: Vec<DirectoryLevel> = Vec::new();
    for dir in &directories {
        let portable = portable_in(
            ports,
            dir,
            PORTABLE_CONFIG_FILENAME,
            LEGACY_PORTABLE_CONFIG_FILENAME,
        )?;
        let local = portable_in(
            ports,
            dir,
            PORTABLE_LOCAL_CONFIG_FILENAME,
            LEGACY_PORTABLE_LOCAL_CONFIG_FILENAME,
        )?;
        let mut rules = Vec::new();
        if let Some(file) = &files.rules_file {
            for (index, rule) in file
                .config
                .get("rules")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                let path = rule.get("path").and_then(Value::as_str).unwrap_or("");
                let expanded = expand_tilde(path, home);
                if !expanded.starts_with('/') {
                    return not_exact(
                        "a directory rule names a path relative to the working directory",
                    );
                }
                if normalise_rule_path(path, home) == *dir {
                    rules.push(ConfigSource {
                        config: rule.clone(),
                        entry_order: file.rule_entry_orders.get(index).cloned(),
                        filepath: paths.directory_rules_file.clone(),
                    });
                }
            }
        }
        if portable.is_none() && local.is_none() && rules.is_empty() {
            continue;
        }
        levels.push(DirectoryLevel {
            dir: dir.clone(),
            portable: portable.as_ref().map(source_of),
            rules,
            portable_local: local.as_ref().map(source_of),
        });
        files.portable.push((dir.clone(), portable, local));
    }
    let identity = identity_of(env);
    if let Some(id) = &identity
        && !crate::usage_store::is_identity_directory_id(id)
    {
        return not_exact("the identity id could not name a directory");
    }
    let identity_default = match &identity {
        Some(id) => load(
            ports,
            &join_path(&join_path(&paths.identities_dir, id), "identity.json"),
            &|value| identity_accepted(value, is_time_zone),
        )?
        .and_then(|loaded| {
            loaded
                .config
                .get("defaultConfigProfile")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        None => None,
    };
    let profile = is_non_empty(env.get("AGENT_SHIM_CONFIG_PROFILE").map(String::as_str))
        .map(str::to_owned)
        .or_else(|| directory_config_profile(&levels).filter(|name| !name.is_empty()))
        .or_else(|| identity_default.filter(|name| !name.is_empty()))
        .or_else(|| {
            files
                .global
                .as_ref()
                .and_then(|global| global.config.get("defaultConfigProfile"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        });
    let unreadable: RefCell<Option<NotExact>> = RefCell::new(None);
    let load_profile = |name: &str| -> Option<ProfileSource> {
        let path = match crate::names::profile_file_path(&paths.config_profiles_dir, name, None) {
            Ok(path) => path,
            Err(error) => {
                unreadable
                    .borrow_mut()
                    .get_or_insert(NotExact(error.message));
                return None;
            }
        };
        match load(ports, &path, &config_profile_accepted) {
            Ok(Some(loaded)) => Some(ProfileSource {
                profile: loaded.config,
                entry_order: Some(loaded.entry_order),
                filepath: Some(loaded.filepath),
            }),
            Ok(None) => None,
            Err(error) => {
                unreadable.borrow_mut().get_or_insert(error);
                None
            }
        }
    };
    let input = CascadeInput {
        global_config: files.global.as_ref().map(source_of),
        base_config_profile: profile,
        load_profile: &load_profile,
        levels,
        cli_override: None,
    };
    let assembled = assemble_cascade(&input);
    if let Some(error) = unreadable.into_inner() {
        return Err(error);
    }
    if !assembled.diagnostics.is_empty() {
        return not_exact("the cascade has a broken profile chain");
    }
    let flattened =
        flatten_layers(&assembled.layers, home).map_err(|error| NotExact(error.message()))?;
    let Some(statusline) = flattened.launch.get("statusline") else {
        return Ok(None);
    };
    check_layer(statusline)
        .map(Some)
        .map_err(|error| NotExact(error.message()))
}

/// The directory entries kind, used by callers deciding whether a path is a file.
pub fn is_file(ports: &dyn Ports, path: &str) -> bool {
    ports.entry_kind(path) == Some(EntryKind::File)
}

/// An object of no members, for the places a settings document is optional.
pub fn empty_settings() -> Value {
    Value::Object(Map::new())
}

fn load_tolerant(
    ports: &dyn Ports,
    filepath: &str,
    parse: &dyn Fn(&Value) -> Parsed,
) -> Result<Option<Loaded>, String> {
    let Some(text) = ports.read_text(filepath) else {
        return if ports.entry_kind(filepath).is_some() {
            Err(format!("{filepath} cannot be read"))
        } else {
            Ok(None)
        };
    };
    match read_config_text(&text) {
        ConfigRead::Absent => Ok(None),
        ConfigRead::NotJson => Err(format!("{filepath} is not valid JSON.")),
        ConfigRead::Value {
            value,
            entry_order,
            rule_entry_orders,
        } => {
            let (stripped, ignored) =
                strip_unknown_keys_and_parse(&value, parse).map_err(|issues| {
                    ConfigStoreError::Validation {
                        file: PathBuf::from(filepath),
                        issues,
                    }
                    .to_string()
                })?;
            note_ignored_keys(filepath, &ignored);
            Ok(Some(Loaded {
                config: parsed(&stripped),
                entry_order,
                rule_entry_orders,
                filepath: filepath.to_owned(),
            }))
        }
    }
}

fn portable_in_tolerant(
    ports: &dyn Ports,
    dir: &str,
    current: &str,
    legacy: &str,
) -> Result<Option<Loaded>, String> {
    match load_tolerant(ports, &join_path(dir, current), &parse_portable_config)? {
        Some(found) => Ok(Some(found)),
        None => load_tolerant(ports, &join_path(dir, legacy), &parse_portable_config),
    }
}

/// Reads `config.json`'s `models` section over [`Ports`], ignoring unknown keys.
#[must_use]
pub fn read_global_models_over_ports(
    ports: &dyn Ports,
    global_config_file: &str,
    is_time_zone: &dyn Fn(&str) -> bool,
) -> Option<Value> {
    load_tolerant(ports, global_config_file, &|v| {
        parse_global_config(v, is_time_zone)
    })
    .ok()
    .flatten()
    .and_then(|loaded| loaded.config.get("models").cloned())
}

/// Native statusline cascade loader tolerating newer unknown keys in stored files.
///
/// # Errors
///
/// Returns an explanatory string if a config file is invalid JSON, fails validation,
/// has a broken profile chain, or invalid `launch.statusline`.
pub fn statusline_settings_from_cascade_tolerant(
    ports: &dyn Ports,
    paths: &LayoutPaths,
    env: &std::collections::BTreeMap<String, String>,
    cwd: &str,
    home: &str,
    is_time_zone: &dyn Fn(&str) -> bool,
) -> Result<Option<Value>, String> {
    let global = load_tolerant(ports, &paths.global_config_file, &|v| {
        parse_global_config(v, is_time_zone)
    })?;
    let rules_file = load_tolerant(ports, &paths.directory_rules_file, &parse_directory_rules)?;
    let limit = global
        .as_ref()
        .and_then(|g| g.config.get("walkUpLimit"))
        .and_then(Value::as_str)
        .map(|lim| expand_tilde(lim, home));
    let directories = walk_directory_ancestors(cwd, home, limit.as_deref(), &|_| true);
    let mut levels: Vec<DirectoryLevel> = Vec::new();
    for dir in &directories {
        let portable = portable_in_tolerant(
            ports,
            dir,
            PORTABLE_CONFIG_FILENAME,
            LEGACY_PORTABLE_CONFIG_FILENAME,
        )?;
        let local = portable_in_tolerant(
            ports,
            dir,
            PORTABLE_LOCAL_CONFIG_FILENAME,
            LEGACY_PORTABLE_LOCAL_CONFIG_FILENAME,
        )?;
        let mut rules = Vec::new();
        if let Some(file) = &rules_file {
            for (index, rule) in file
                .config
                .get("rules")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
            {
                let path = rule.get("path").and_then(Value::as_str).unwrap_or("");
                if ports.absolute_path(&expand_tilde(path, home)) == *dir {
                    rules.push(ConfigSource {
                        config: rule.clone(),
                        entry_order: file.rule_entry_orders.get(index).cloned(),
                        filepath: file.filepath.clone(),
                    });
                }
            }
        }
        levels.push(DirectoryLevel {
            dir: dir.clone(),
            portable: portable.as_ref().map(source_of),
            rules,
            portable_local: local.as_ref().map(source_of),
        });
    }
    let identity = identity_of(env);
    if let Some(id) = &identity
        && !crate::usage_store::is_identity_directory_id(id)
    {
        return Err("the identity id could not name a directory".to_owned());
    }
    let identity_default = match &identity {
        Some(id) => load_tolerant(
            ports,
            &join_path(&join_path(&paths.identities_dir, id), "identity.json"),
            &|v| parse_identity(v, is_time_zone),
        )?
        .and_then(|loaded| {
            loaded
                .config
                .get("defaultConfigProfile")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }),
        None => None,
    };
    let profile = is_non_empty(env.get("AGENT_SHIM_CONFIG_PROFILE").map(String::as_str))
        .map(str::to_owned)
        .or_else(|| directory_config_profile(&levels).filter(|name| !name.is_empty()))
        .or_else(|| identity_default.filter(|name| !name.is_empty()))
        .or_else(|| {
            global
                .as_ref()
                .and_then(|g| g.config.get("defaultConfigProfile"))
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        });
    let file_err: RefCell<Option<String>> = RefCell::new(None);
    let load_profile = |name: &str| -> Option<ProfileSource> {
        let path = match crate::names::profile_file_path(&paths.config_profiles_dir, name, None) {
            Ok(p) => p,
            Err(error) => {
                file_err.borrow_mut().get_or_insert(error.message);
                return None;
            }
        };
        match load_tolerant(ports, &path, &parse_config_profile) {
            Ok(Some(loaded)) => Some(ProfileSource {
                profile: loaded.config,
                entry_order: Some(loaded.entry_order),
                filepath: Some(loaded.filepath),
            }),
            Ok(None) => None,
            Err(err) => {
                file_err.borrow_mut().get_or_insert(err);
                None
            }
        }
    };
    let input = CascadeInput {
        global_config: global.as_ref().map(source_of),
        base_config_profile: profile,
        load_profile: &load_profile,
        levels,
        cli_override: None,
    };
    let assembled = assemble_cascade(&input);
    if let Some(err) = file_err.into_inner() {
        return Err(err);
    }
    let broken: Vec<String> = assembled
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| format!("{}: {}", d.code, d.message))
        .collect();
    if !broken.is_empty() {
        return Err(broken.join("; "));
    }
    let flattened = flatten_layers(&assembled.layers, home).map_err(|error| error.message())?;
    let Some(statusline) = flattened.launch.get("statusline") else {
        return Ok(None);
    };
    check_layer(statusline)
        .map(Some)
        .map_err(|error| error.message())
}
