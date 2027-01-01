//! Identity/config-profile precedence decisions, cascade loading over `ConfigFs`,
//! directory selections, and pool-member provider resolution.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use crate::config_parse::{
    UrlParser, parse_config_profile, parse_directory_rules, parse_global_config,
    parse_portable_config,
};
use crate::config_schema::{TimeZoneCheck, is_pool_name};
use crate::config_store::{ConfigFs, ConfigStoreError, ReadJsonOutcome, read_cascade_file};
use crate::names::{file_name_rule, is_file_name, unsafe_name_message};
use crate::path_join::join_path;
use crate::path_norm::expand_tilde;
use crate::paths::LayoutPaths;
use crate::resolve::extends::{ProfileLoader, ProfileSource};
use crate::resolve::walk::{
    CascadeInput, CliOverride, ConfigSource, DirectoryLevel, assemble_cascade,
    walk_directory_ancestors,
};
use crate::stores::identities::read_identity;
use crate::stores::pools::POOL_SELECTOR_PREFIX;
use crate::stores::profiles::profile_json_path;
use crate::stores::providers::{read_provider, read_provider_aliases};

/// Committed, team-shared portable config file name.
pub const PORTABLE_CONFIG_FILENAME: &str = ".agent-shim.json";
/// Gitignored, per-clone personal portable config file name.
pub const PORTABLE_LOCAL_CONFIG_FILENAME: &str = ".agent-shim.local.json";
/// Former committed portable config file name read as fallback.
pub const LEGACY_PORTABLE_CONFIG_FILENAME: &str = ".claude-use.json";
/// Former personal local portable config file name read as fallback.
pub const LEGACY_PORTABLE_LOCAL_CONFIG_FILENAME: &str = ".claude-use.local.json";

/// Precedence source that produced an [`IdentityDecision`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityDecisionSource {
    ConfigDirEscapeHatch,
    Argv,
    Env,
    DirectoryPin,
    ActiveIdentityFile,
    None,
}

impl IdentityDecisionSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfigDirEscapeHatch => "config-dir-escape-hatch",
            Self::Argv => "argv",
            Self::Env => "env",
            Self::DirectoryPin => "directory-pin",
            Self::ActiveIdentityFile => "active-identity-file",
            Self::None => "none",
        }
    }

    #[must_use]
    const fn label(self) -> &'static str {
        match self {
            Self::ConfigDirEscapeHatch => "CLAUDE_CONFIG_DIR",
            Self::Argv => "the identity named on the command line",
            Self::Env => "AGENT_SHIM_IDENTITY",
            Self::DirectoryPin => "a directory rule",
            Self::ActiveIdentityFile => "the active-identity file",
            Self::None => "nothing",
        }
    }
}

/// Resolved launch identity or pool selector.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdentityDecision {
    pub name: Option<String>,
    pub pool: Option<String>,
    pub source: Option<IdentityDecisionSource>,
    pub config_dir_escape_hatch: bool,
    pub superseded_config_dir: Option<String>,
}

/// Inputs to [`decide_identity`].
pub struct DecideIdentityParams<'a> {
    pub env: &'a BTreeMap<String, String>,
    pub argv0_identity: Option<&'a str>,
    pub directory_pinned_identity: Option<&'a str>,
    pub read_active_identity_file: &'a dyn Fn() -> Option<String>,
}

/// Returns the pool name inside a `pool:<name>` selector, or `None` for a plain identity name.
#[must_use]
pub fn pool_name_of(selector: &str) -> Option<&str> {
    selector.strip_prefix(POOL_SELECTOR_PREFIX)
}

/// Validates whether `selector` is either a valid identity filename or `pool:<valid_pool_name>`.
#[must_use]
pub fn is_identity_selector(selector: &str) -> bool {
    if let Some(pool) = pool_name_of(selector) {
        is_pool_name(pool)
    } else {
        is_file_name(selector)
    }
}

fn non_empty_opt(val: Option<&str>) -> Option<&str> {
    val.filter(|s| !s.is_empty())
}

fn selected(
    selector: &str,
    source: IdentityDecisionSource,
    superseded_config_dir: Option<&str>,
) -> Result<IdentityDecision, ConfigStoreError> {
    if !is_identity_selector(selector) {
        return Err(ConfigStoreError::UnsafeName {
            name: selector.to_owned(),
            kind: "identity",
            message: format!(
                "{}: {}",
                source.label(),
                unsafe_name_message(
                    selector,
                    "identity",
                    &format!("{}, or be pool:<name> for a pool", file_name_rule()),
                ),
            ),
        });
    }
    let superseded = superseded_config_dir.map(str::to_owned);
    if let Some(pool) = pool_name_of(selector) {
        Ok(IdentityDecision {
            name: None,
            pool: Some(pool.to_owned()),
            source: Some(source),
            config_dir_escape_hatch: false,
            superseded_config_dir: superseded,
        })
    } else {
        Ok(IdentityDecision {
            name: Some(selector.to_owned()),
            pool: None,
            source: Some(source),
            config_dir_escape_hatch: false,
            superseded_config_dir: superseded,
        })
    }
}

/// Decides which identity or pool applies to this launch in strict CLI precedence order.
///
/// # Errors
///
/// Returns [`ConfigStoreError::UnsafeName`] if a selected identity/pool selector violates naming rules.
pub fn decide_identity(
    params: &DecideIdentityParams<'_>,
) -> Result<IdentityDecision, ConfigStoreError> {
    let inherited_config_dir = params
        .env
        .get("CLAUDE_CONFIG_DIR")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    if let Some(argv_id) = non_empty_opt(params.argv0_identity) {
        return selected(argv_id, IdentityDecisionSource::Argv, inherited_config_dir);
    }
    if inherited_config_dir.is_some() {
        return Ok(IdentityDecision {
            name: None,
            pool: None,
            source: Some(IdentityDecisionSource::ConfigDirEscapeHatch),
            config_dir_escape_hatch: true,
            superseded_config_dir: None,
        });
    }
    if let Some(env_id) = params
        .env
        .get("AGENT_SHIM_IDENTITY")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    {
        return selected(env_id, IdentityDecisionSource::Env, None);
    }
    if let Some(pinned) = non_empty_opt(params.directory_pinned_identity) {
        return selected(pinned, IdentityDecisionSource::DirectoryPin, None);
    }
    if let Some(persisted) = (params.read_active_identity_file)()
        && !persisted.is_empty()
    {
        return selected(&persisted, IdentityDecisionSource::ActiveIdentityFile, None);
    }
    Ok(IdentityDecision {
        name: None,
        pool: None,
        source: Some(IdentityDecisionSource::None),
        config_dir_escape_hatch: false,
        superseded_config_dir: None,
    })
}

/// Precedence source that produced a [`ConfigProfileDecision`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigProfileDecisionSource {
    CliFlag,
    Env,
    DirectoryRule,
    IdentityDefault,
    GlobalDefault,
    None,
}

impl ConfigProfileDecisionSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CliFlag => "cli-flag",
            Self::Env => "env",
            Self::DirectoryRule => "directory-rule",
            Self::IdentityDefault => "identity-default",
            Self::GlobalDefault => "global-default",
            Self::None => "none",
        }
    }
}

/// Resolved configuration profile decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigProfileDecision {
    pub name: Option<String>,
    pub source: ConfigProfileDecisionSource,
}

/// Inputs to [`decide_config_profile`].
pub struct DecideConfigProfileParams<'a> {
    pub env: &'a BTreeMap<String, String>,
    pub cli_flag_config_profile: Option<&'a str>,
    pub directory_rule_config_profile: Option<&'a str>,
    pub identity_default_config_profile: Option<&'a str>,
    pub global_default_config_profile: Option<&'a str>,
}

/// Decides which configuration profile applies to this launch in strict CLI precedence order.
#[must_use]
pub fn decide_config_profile(params: &DecideConfigProfileParams<'_>) -> ConfigProfileDecision {
    if let Some(name) = non_empty_opt(params.cli_flag_config_profile) {
        return ConfigProfileDecision {
            name: Some(name.to_owned()),
            source: ConfigProfileDecisionSource::CliFlag,
        };
    }
    if let Some(name) = params
        .env
        .get("AGENT_SHIM_CONFIG_PROFILE")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    {
        return ConfigProfileDecision {
            name: Some(name.to_owned()),
            source: ConfigProfileDecisionSource::Env,
        };
    }
    if let Some(name) = non_empty_opt(params.directory_rule_config_profile) {
        return ConfigProfileDecision {
            name: Some(name.to_owned()),
            source: ConfigProfileDecisionSource::DirectoryRule,
        };
    }
    if let Some(name) = non_empty_opt(params.identity_default_config_profile) {
        return ConfigProfileDecision {
            name: Some(name.to_owned()),
            source: ConfigProfileDecisionSource::IdentityDefault,
        };
    }
    if let Some(name) = non_empty_opt(params.global_default_config_profile) {
        return ConfigProfileDecision {
            name: Some(name.to_owned()),
            source: ConfigProfileDecisionSource::GlobalDefault,
        };
    }
    ConfigProfileDecision {
        name: None,
        source: ConfigProfileDecisionSource::None,
    }
}

/// Deepest directory-level `identity` pin and `configProfile` found in the cascade levels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectorySelections {
    pub identity: Option<String>,
    pub config_profile: Option<String>,
}

/// Reads deepest `identity` and `configProfile` pins across `levels` without resolving the full cascade.
#[must_use]
pub fn read_directory_selections(levels: &[DirectoryLevel]) -> DirectorySelections {
    let mut out = DirectorySelections::default();
    for level in levels {
        for source in level
            .portable
            .iter()
            .chain(level.rules.iter())
            .chain(level.portable_local.iter())
        {
            if let Some(identity) = source.config.get("identity").and_then(Value::as_str) {
                out.identity = Some(identity.to_owned());
            }
            if let Some(profile) = source.config.get("configProfile").and_then(Value::as_str) {
                out.config_profile = Some(profile.to_owned());
            }
        }
    }
    out
}

/// Owned cascade configuration sources loaded from [`ConfigFs`], ready to construct [`CascadeInput`].
pub struct LoadedCascadeSources {
    pub global_config_source: Option<ConfigSource>,
    pub global_config: Option<Value>,
    pub base_config_profile: Option<String>,
    pub levels: Vec<DirectoryLevel>,
    pub cli_override: Option<CliOverride>,
}

impl LoadedCascadeSources {
    /// Borrows a [`CascadeInput`] parameterized by `load_profile`.
    #[must_use]
    pub fn as_cascade_input<'a>(&'a self, load_profile: ProfileLoader<'a>) -> CascadeInput<'a> {
        CascadeInput {
            global_config: self.global_config_source.as_ref().map(|g| ConfigSource {
                config: g.config.clone(),
                entry_order: g.entry_order.clone(),
                filepath: g.filepath.clone(),
            }),
            base_config_profile: self.base_config_profile.clone(),
            load_profile,
            levels: self
                .levels
                .iter()
                .map(|l| DirectoryLevel {
                    dir: l.dir.clone(),
                    portable: l.portable.as_ref().map(clone_config_source),
                    rules: l.rules.iter().map(clone_config_source).collect(),
                    portable_local: l.portable_local.as_ref().map(clone_config_source),
                })
                .collect(),
            cli_override: self.cli_override.as_ref().map(|c| CliOverride {
                categories: c.categories.clone(),
                entries: c.entries.clone(),
                entry_order: c.entry_order.clone(),
                launch: c.launch.clone(),
            }),
        }
    }

    /// Deepest directory-level `identity` pin and `configProfile` selection met across loaded levels.
    #[must_use]
    pub fn directory_selections(&self) -> DirectorySelections {
        read_directory_selections(&self.levels)
    }
}

fn clone_config_source(src: &ConfigSource) -> ConfigSource {
    ConfigSource {
        config: src.config.clone(),
        entry_order: src.entry_order.clone(),
        filepath: src.filepath.clone(),
    }
}

fn outcome_to_source(outcome: ReadJsonOutcome, filepath: String) -> ConfigSource {
    ConfigSource {
        config: outcome.value,
        entry_order: Some(outcome.entry_order),
        filepath,
    }
}

fn read_portable_pair(
    fs: &dyn ConfigFs,
    dir: &str,
    primary: &str,
    legacy: &str,
) -> Result<Option<ConfigSource>, ConfigStoreError> {
    let primary_path = join_path(dir, primary);
    if let Some(outcome) = read_cascade_file(fs, Path::new(&primary_path), &parse_portable_config)?
    {
        return Ok(Some(outcome_to_source(outcome, primary_path)));
    }
    let legacy_path = join_path(dir, legacy);
    if let Some(outcome) = read_cascade_file(fs, Path::new(&legacy_path), &parse_portable_config)? {
        return Ok(Some(outcome_to_source(outcome, legacy_path)));
    }
    Ok(None)
}

/// Inputs to [`load_cascade_sources`].
pub struct LoadCascadeSourcesParams<'a> {
    pub fs: &'a dyn ConfigFs,
    pub paths: &'a LayoutPaths,
    pub home: &'a str,
    pub cwd: &'a str,
    pub is_time_zone: TimeZoneCheck<'a>,
    pub is_readable: &'a dyn Fn(&str) -> bool,
    pub base_config_profile: Option<String>,
    pub cli_override: Option<CliOverride>,
}

/// Loads all cascade sources (`config.json`, `directory-rules.json`, ancestor portable files).
///
/// # Errors
///
/// Propagates `NotJson`, `Validation`, or `Io` errors from any read config file.
pub fn load_cascade_sources(
    params: &LoadCascadeSourcesParams<'_>,
) -> Result<LoadedCascadeSources, ConfigStoreError> {
    let global_outcome = read_cascade_file(
        params.fs,
        Path::new(&params.paths.global_config_file),
        &|value| parse_global_config(value, params.is_time_zone),
    )?;
    let rules_outcome = read_cascade_file(
        params.fs,
        Path::new(&params.paths.directory_rules_file),
        &parse_directory_rules,
    )?;

    let global_config = global_outcome.as_ref().map(|o| o.value.clone());
    let global_config_source =
        global_outcome.map(|o| outcome_to_source(o, params.paths.global_config_file.clone()));

    let limit = global_config
        .as_ref()
        .and_then(|c| c.get("walkUpLimit"))
        .and_then(Value::as_str)
        .map(|raw| expand_tilde(raw, params.home));

    let dirs = walk_directory_ancestors(
        params.cwd,
        params.home,
        limit.as_deref(),
        params.is_readable,
    );

    let rule_list: &[Value] = rules_outcome
        .as_ref()
        .and_then(|o| o.value.get("rules"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let rule_orders: &[Vec<String>] = rules_outcome
        .as_ref()
        .map_or(&[], |o| o.rule_entry_orders.as_slice());

    let mut levels = Vec::new();
    for dir in dirs {
        let portable = read_portable_pair(
            params.fs,
            &dir,
            PORTABLE_CONFIG_FILENAME,
            LEGACY_PORTABLE_CONFIG_FILENAME,
        )?;
        let portable_local = read_portable_pair(
            params.fs,
            &dir,
            PORTABLE_LOCAL_CONFIG_FILENAME,
            LEGACY_PORTABLE_LOCAL_CONFIG_FILENAME,
        )?;
        let mut rules = Vec::new();
        for (index, rule) in rule_list.iter().enumerate() {
            let Some(raw_path) = rule.get("path").and_then(Value::as_str) else {
                continue;
            };
            if params.fs.absolute(&expand_tilde(raw_path, params.home)) == dir {
                rules.push(ConfigSource {
                    config: rule.clone(),
                    entry_order: rule_orders.get(index).cloned(),
                    filepath: params.paths.directory_rules_file.clone(),
                });
            }
        }
        if portable.is_none() && portable_local.is_none() && rules.is_empty() {
            continue;
        }
        levels.push(DirectoryLevel {
            dir,
            portable,
            rules,
            portable_local,
        });
    }

    Ok(LoadedCascadeSources {
        global_config_source,
        global_config,
        base_config_profile: params.base_config_profile.clone(),
        levels,
        cli_override: params.cli_override.clone(),
    })
}

/// Loads one named configuration profile into a [`ProfileSource`] via [`ConfigFs`].
///
/// # Errors
///
/// Propagates `UnsafeName`, `NotJson`, `Validation`, or `Io` errors.
pub fn load_profile_source(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<Option<ProfileSource>, ConfigStoreError> {
    let path = profile_json_path(paths, name)?;
    let Some(outcome) = read_cascade_file(fs, &path, &parse_config_profile)? else {
        return Ok(None);
    };
    Ok(Some(ProfileSource {
        profile: outcome.value,
        entry_order: Some(outcome.entry_order),
        filepath: Some(path.to_string_lossy().into_owned()),
    }))
}

/// Selects the last `launch.provider` in the assembled cascade, falling back to `identity_provider`.
#[must_use]
pub fn cascade_provider_name(
    cascade: &CascadeInput<'_>,
    identity_provider: Option<&str>,
) -> Option<String> {
    let mut name: Option<String> = None;
    for layer in assemble_cascade(cascade).layers {
        if let Some(p) = layer
            .launch
            .as_ref()
            .and_then(|l| l.get("provider"))
            .and_then(Value::as_str)
        {
            name = Some(p.to_owned());
        }
    }
    name.or_else(|| identity_provider.map(str::to_owned))
}

/// Outcome of resolving a pool member's provider without reading credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberProviderOutcome {
    Selected(Option<String>),
    Unreadable {
        named: Option<String>,
        reason: String,
    },
}

/// Inputs to [`resolve_member_provider`].
pub struct MemberProviderParams<'a> {
    pub fs: &'a dyn ConfigFs,
    pub paths: &'a LayoutPaths,
    pub env: &'a BTreeMap<String, String>,
    pub member: &'a str,
    pub cli_provider: Option<super::argv::ProviderArg>,
    pub cli_flag_config_profile: Option<&'a str>,
    pub directory_rule_config_profile: Option<&'a str>,
    pub global_default_config_profile: Option<&'a str>,
    pub home: &'a str,
    pub cwd: &'a str,
    pub is_time_zone: TimeZoneCheck<'a>,
    pub is_readable: &'a dyn Fn(&str) -> bool,
    pub parse_url: UrlParser<'a>,
}

fn unreadable_reason(error: &ConfigStoreError) -> Option<String> {
    match error {
        ConfigStoreError::Validation { file, .. } => Some(format!("{} is invalid", file.display())),
        ConfigStoreError::NotJson { file } => Some(format!("{} is not valid JSON", file.display())),
        ConfigStoreError::LegacyProvider { file, message } => {
            Some(format!("{}: {message}", file.display()))
        }
        _ => None,
    }
}

/// Resolves the provider a pool member's launch routes through without reading secrets.
///
/// # Errors
///
/// Propagates non-file-format store/IO errors.
pub fn resolve_member_provider(
    params: &MemberProviderParams<'_>,
) -> Result<MemberProviderOutcome, ConfigStoreError> {
    let flagged = match params.cli_provider {
        Some(super::argv::ProviderArg::Disabled) => {
            return Ok(MemberProviderOutcome::Selected(None));
        }
        Some(super::argv::ProviderArg::Named(ref s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    };

    let declared = match read_identity(params.fs, params.paths, params.member, params.is_time_zone)
    {
        Ok(val) => val,
        Err(ConfigStoreError::Validation { .. }) => None,
        Err(other) => {
            if let Some(reason) = unreadable_reason(&other) {
                return Ok(MemberProviderOutcome::Unreadable {
                    named: flagged.map(str::to_owned),
                    reason,
                });
            }
            return Err(other);
        }
    };

    let identity_provider = declared
        .as_ref()
        .and_then(|d| d.get("provider"))
        .and_then(Value::as_str);
    let identity_default_profile = declared
        .as_ref()
        .and_then(|d| d.get("defaultConfigProfile"))
        .and_then(Value::as_str);

    let profile = decide_config_profile(&DecideConfigProfileParams {
        env: params.env,
        cli_flag_config_profile: params.cli_flag_config_profile,
        directory_rule_config_profile: params.directory_rule_config_profile,
        identity_default_config_profile: identity_default_profile,
        global_default_config_profile: params.global_default_config_profile,
    });

    let mut named = flagged.or(identity_provider).map(str::to_owned);
    let loaded = match load_cascade_sources(&LoadCascadeSourcesParams {
        fs: params.fs,
        paths: params.paths,
        home: params.home,
        cwd: params.cwd,
        is_time_zone: params.is_time_zone,
        is_readable: params.is_readable,
        base_config_profile: profile.name,
        cli_override: None,
    }) {
        Ok(c) => c,
        Err(err) => {
            if let Some(reason) = unreadable_reason(&err) {
                return Ok(MemberProviderOutcome::Unreadable { named, reason });
            }
            return Err(err);
        }
    };

    let profile_error: std::cell::RefCell<Option<ConfigStoreError>> = std::cell::RefCell::new(None);
    let load_profile = |name: &str| match load_profile_source(params.fs, params.paths, name) {
        Ok(src) => src,
        Err(err) => {
            let mut slot = profile_error.borrow_mut();
            if slot.is_none() {
                *slot = Some(err);
            }
            None
        }
    };
    let cascade_input = loaded.as_cascade_input(&load_profile);
    let resolved_name = flagged
        .map(str::to_owned)
        .or_else(|| cascade_provider_name(&cascade_input, identity_provider));

    if let Some(err) = profile_error.into_inner() {
        if let Some(reason) = unreadable_reason(&err) {
            return Ok(MemberProviderOutcome::Unreadable {
                named: resolved_name.or(named),
                reason,
            });
        }
        return Err(err);
    }

    named.clone_from(&resolved_name);
    let Some(candidate) = resolved_name else {
        return Ok(MemberProviderOutcome::Selected(None));
    };

    match read_provider(params.fs, params.paths, &candidate, params.parse_url) {
        Ok(Some(_)) => Ok(MemberProviderOutcome::Selected(Some(candidate))),
        Ok(None) => {
            let aliases = read_provider_aliases(params.fs, params.paths).unwrap_or_default();
            Ok(MemberProviderOutcome::Selected(Some(
                aliases.get(&candidate).cloned().unwrap_or(candidate),
            )))
        }
        Err(err) => {
            if let Some(reason) = unreadable_reason(&err) {
                return Ok(MemberProviderOutcome::Unreadable {
                    named: Some(candidate),
                    reason,
                });
            }
            Err(err)
        }
    }
}
