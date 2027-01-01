//! Interactive `agent-shim configure [path]` command and 3-tier write-target precedence.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;

use agent_shim_core::check_report::check_descend_policy;
use agent_shim_core::classify::classify_entries;
use agent_shim_core::config_parse::parse_portable_config;
use agent_shim_core::config_shapes::category_classification_overlay_result;
use agent_shim_core::config_store::{ConfigStoreError, patch_json_fields, read_json_file};
use agent_shim_core::launcher_core::farm::{BuildEntryFactsParams, FarmFs as _, build_entry_facts};
use agent_shim_core::launcher_core::identity::{
    DecideConfigProfileParams, DecideIdentityParams, LEGACY_PORTABLE_CONFIG_FILENAME,
    LEGACY_PORTABLE_LOCAL_CONFIG_FILENAME, LoadCascadeSourcesParams, PORTABLE_CONFIG_FILENAME,
    PORTABLE_LOCAL_CONFIG_FILENAME, decide_config_profile, decide_identity, load_cascade_sources,
    load_profile_source,
};
use agent_shim_core::path_join::join_path;
use agent_shim_core::path_norm::{expand_tilde, is_ancestor_or_self};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::decide::Decision;
use agent_shim_core::resolve::flatten::OVERRIDABLE_CATEGORIES;
use agent_shim_core::resolve::matching::CATEGORY_NAMES;
use agent_shim_core::resolve::pipeline::{ResolveDecisionsInput, resolve_decisions};
use agent_shim_core::resolve::walk::walk_directory_ancestors;
use agent_shim_core::stores::directory_rules::{read_directory_rules, write_directory_rules};
use agent_shim_core::stores::identities::{
    identity_not_found, read_active_identity, read_identity,
};
use agent_shim_core::stores::profiles::{
    list_profiles, read_profile, set_profile_categories, set_profile_entries,
};
use agent_shim_core::stores::read_portable_config;
use agent_shim_host::tty_prompts::{MultiselectParams, PromptOption, PromptsPort, SelectParams};
use serde_json::{Map, Value};

use crate::launcher::claude::load_classification;
use crate::launcher::real_ports::{
    RealConfigFs, RealFarmFs, RealRunPort, next_token, now_epoch_ms, resolve_claude_home,
    resolve_git_branch, resolve_home_dir,
};
use crate::launcher::wizards::{category_label, resolve_category_state};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{CliContext, CliIo};
use super::parsers::is_time_zone;

const GLOB_META_CHARS: [char; 10] = ['\\', '*', '?', '[', ']', '{', '}', '!', '(', ')'];

/// Escapes glob metacharacters so `name` is matched literally in `categories.local.json`.
#[must_use]
pub fn literal_classification_pattern(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if GLOB_META_CHARS.contains(&ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Resolved target where a `configure` toggle should be written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteTarget {
    PortableLocal { local_config_path: String },
    DirectoryRule { rule_path: String },
    ConfigProfile { profile_name: String },
}

/// Presence of committed/local portable config files at one directory level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryLevelPresence {
    pub dir: String,
    pub has_portable: bool,
    pub has_portable_local: bool,
    pub portable_local_filename: String,
}

/// Pure inputs to [`choose_write_target`].
pub struct ChooseWriteTargetParams<'a> {
    pub cwd: &'a str,
    pub home: &'a str,
    pub levels: &'a [DirectoryLevelPresence],
    pub directory_rule_paths: &'a [String],
    pub active_config_profile: &'a str,
    /// Resolves a path against the directory the process runs in.
    pub absolute: &'a dyn Fn(&str) -> String,
}

/// Selects the target config file for a toggle using the 3-tier precedence.
#[must_use]
pub fn choose_write_target(params: &ChooseWriteTargetParams<'_>) -> WriteTarget {
    for level in params.levels.iter().rev() {
        if level.has_portable || level.has_portable_local {
            return WriteTarget::PortableLocal {
                local_config_path: join_path(&level.dir, &level.portable_local_filename),
            };
        }
    }

    let absolute = |path: &str| (params.absolute)(&expand_tilde(path, params.home));
    let normalised_cwd = absolute(params.cwd);
    let mut best_rule_path: Option<&str> = None;
    let mut best_rule_normalised: Option<String> = None;
    for rule_path in params.directory_rule_paths {
        let normalised_rule = absolute(rule_path);
        if !is_ancestor_or_self(&normalised_rule, &normalised_cwd) {
            continue;
        }
        if best_rule_normalised
            .as_ref()
            .is_none_or(|best| normalised_rule.len() > best.len())
        {
            best_rule_path = Some(rule_path.as_str());
            best_rule_normalised = Some(normalised_rule);
        }
    }
    if let Some(rule_path) = best_rule_path {
        return WriteTarget::DirectoryRule {
            rule_path: rule_path.to_owned(),
        };
    }

    WriteTarget::ConfigProfile {
        profile_name: params.active_config_profile.to_owned(),
    }
}

/// Formats a [`WriteTarget`] for confirmation lines.
#[must_use]
pub fn describe_write_target(target: &WriteTarget) -> String {
    match target {
        WriteTarget::PortableLocal { local_config_path } => {
            format!("local override file \"{local_config_path}\"")
        }
        WriteTarget::DirectoryRule { rule_path } => {
            format!("directory rule for \"{rule_path}\"")
        }
        WriteTarget::ConfigProfile { profile_name } => {
            format!("configuration profile \"{profile_name}\"")
        }
    }
}

fn pid() -> u32 {
    std::process::id()
}

fn prompt_err(err: std::io::Error) -> CliError {
    CliError::Failure(err.to_string())
}

fn merge_json_object_field(
    existing_doc: Option<&Value>,
    field_key: &str,
    patch: &Map<String, Value>,
) -> Value {
    let mut merged = existing_doc
        .and_then(|v| v.get(field_key))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (k, v) in patch {
        merged.insert(k.clone(), v.clone());
    }
    Value::Object(merged)
}

fn write_portable_local_patch(
    local_config_path: &str,
    field_key: &str,
    patch: &Map<String, Value>,
) -> Result<(), CliError> {
    let path = Path::new(local_config_path);
    let existing = read_portable_config(&RealConfigFs, path)?.map(|o| o.value);
    let merged = merge_json_object_field(existing.as_ref(), field_key, patch);
    patch_json_fields(
        &RealConfigFs,
        path,
        &[(field_key, Some(&merged))],
        &parse_portable_config,
        pid(),
        &next_token(),
    )?;
    Ok(())
}

fn write_directory_rule_patch(
    paths: &LayoutPaths,
    rule_path: &str,
    field_key: &str,
    patch: &Map<String, Value>,
) -> Result<(), CliError> {
    let mut doc = read_directory_rules(&RealConfigFs, paths)?;
    let rules = doc
        .get_mut("rules")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| {
            CliError::Failure(format!(
                "Directory rule for \"{rule_path}\" no longer exists."
            ))
        })?;
    let Some(rule_val) = rules
        .iter_mut()
        .find(|r| r.get("path").and_then(Value::as_str) == Some(rule_path))
    else {
        return Err(CliError::Failure(format!(
            "Directory rule for \"{rule_path}\" no longer exists."
        )));
    };
    let merged = merge_json_object_field(Some(rule_val), field_key, patch);
    if let Some(obj) = rule_val.as_object_mut() {
        obj.insert(field_key.to_owned(), merged);
    }
    write_directory_rules(&RealConfigFs, paths, &doc, pid(), &next_token())?;
    Ok(())
}

fn write_category_patch(
    paths: &LayoutPaths,
    target: &WriteTarget,
    patch: &Map<String, Value>,
) -> Result<(), CliError> {
    match target {
        WriteTarget::PortableLocal { local_config_path } => {
            write_portable_local_patch(local_config_path, "categories", patch)
        }
        WriteTarget::DirectoryRule { rule_path } => {
            write_directory_rule_patch(paths, rule_path, "categories", patch)
        }
        WriteTarget::ConfigProfile { profile_name } => {
            set_profile_categories(
                &RealConfigFs,
                paths,
                profile_name,
                patch,
                pid(),
                &next_token(),
            )?;
            Ok(())
        }
    }
}

fn write_entries_patch(
    paths: &LayoutPaths,
    target: &WriteTarget,
    patch: &Map<String, Value>,
) -> Result<(), CliError> {
    match target {
        WriteTarget::PortableLocal { local_config_path } => {
            write_portable_local_patch(local_config_path, "entries", patch)
        }
        WriteTarget::DirectoryRule { rule_path } => {
            write_directory_rule_patch(paths, rule_path, "entries", patch)
        }
        WriteTarget::ConfigProfile { profile_name } => {
            set_profile_entries(
                &RealConfigFs,
                paths,
                profile_name,
                patch,
                pid(),
                &next_token(),
            )?;
            Ok(())
        }
    }
}

/// Prompts to classify unknown top-level entries inside `claude_home` into `categories.local.json`.
///
/// Returns `Ok(false)` when the user cancels; otherwise writes any classifications and returns `Ok(true)`.
///
/// # Errors
///
/// Returns [`CliError`] on terminal or config store failure.
pub fn configure_classifications(
    prompts: &dyn PromptsPort,
    paths: &LayoutPaths,
    claude_home: &str,
    io: &mut CliIo,
) -> Result<bool, CliError> {
    let farm_fs = RealFarmFs::new();
    let mut names = farm_fs
        .readdir(claude_home)
        .map_err(|fault| CliError::Failure(fault.to_string()))?;
    names.sort();
    let (defaults, overlay) = load_classification(&RealConfigFs, paths)?;
    let unclassified = classify_entries(&names, &defaults, overlay.as_ref()).unclassified;

    let mut additions: BTreeMap<&'static str, Vec<String>> = CATEGORY_NAMES
        .iter()
        .map(|cat| (*cat, Vec::new()))
        .collect();

    let mut options = Vec::with_capacity(1 + CATEGORY_NAMES.len());
    let mut skip_opt = PromptOption::new("skip", "Leave unclassified");
    skip_opt.hint = Some("excluded until classified".to_owned());
    options.push(skip_opt);
    for cat in CATEGORY_NAMES {
        let mut opt = PromptOption::new(cat, cat);
        if cat == "secret" {
            opt.hint = Some("never shared".to_owned());
        }
        options.push(opt);
    }

    for name in unclassified {
        let outcome = prompts
            .select(&SelectParams {
                message: format!("Classify \"{name}\""),
                options: options.clone(),
                initial_value: Some("skip".to_owned()),
            })
            .map_err(prompt_err)?;
        let Some(chosen) = outcome.into_option() else {
            prompts.cancel("Cancelled.");
            return Ok(false);
        };
        if chosen != "skip"
            && let Some(bucket) = additions.get_mut(chosen.as_str())
        {
            bucket.push(literal_classification_pattern(&name));
        }
    }

    let has_additions = additions.values().any(|list| !list.is_empty());
    if has_additions {
        let overlay_path = Path::new(&paths.categories_local_file);
        let existing = read_json_file(
            &RealConfigFs,
            overlay_path,
            &category_classification_overlay_result,
        )?
        .map(|o| o.value);

        let mut merged_by_cat: Vec<(&'static str, Value)> = Vec::new();
        for cat in CATEGORY_NAMES {
            let Some(new_patterns) = additions.get(cat) else {
                continue;
            };
            if new_patterns.is_empty() {
                continue;
            }
            let mut list: Vec<Value> = existing
                .as_ref()
                .and_then(|v| v.get(cat))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for pat in new_patterns {
                list.push(Value::String(pat.clone()));
            }
            merged_by_cat.push((cat, Value::Array(list)));
        }

        let field_refs: Vec<(&str, Option<&Value>)> = merged_by_cat
            .iter()
            .map(|(cat, val)| (*cat, Some(val)))
            .collect();
        patch_json_fields(
            &RealConfigFs,
            overlay_path,
            &field_refs,
            &category_classification_overlay_result,
            pid(),
            &next_token(),
        )?;
        io.out_line("Updated the local category map.");
    }

    Ok(true)
}

fn build_write_target_levels(
    cwd: &str,
    home: &str,
    walk_up_limit: Option<&str>,
) -> Vec<DirectoryLevelPresence> {
    let limit = walk_up_limit.map(|raw| expand_tilde(raw, home));
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    let dirs = walk_directory_ancestors(cwd, home, limit.as_deref(), &is_readable);
    dirs.into_iter()
        .map(|dir| {
            let has_local = Path::new(&join_path(&dir, PORTABLE_LOCAL_CONFIG_FILENAME)).exists();
            let has_legacy_local =
                Path::new(&join_path(&dir, LEGACY_PORTABLE_LOCAL_CONFIG_FILENAME)).exists();
            let has_portable = Path::new(&join_path(&dir, PORTABLE_CONFIG_FILENAME)).exists()
                || Path::new(&join_path(&dir, LEGACY_PORTABLE_CONFIG_FILENAME)).exists();
            let portable_local_filename = if !has_local && has_legacy_local {
                LEGACY_PORTABLE_LOCAL_CONFIG_FILENAME
            } else {
                PORTABLE_LOCAL_CONFIG_FILENAME
            }
            .to_owned();
            DirectoryLevelPresence {
                dir,
                has_portable,
                has_portable_local: has_local || has_legacy_local,
                portable_local_filename,
            }
        })
        .collect()
}

struct ConfigureContext {
    identity_name: String,
    active_config_profile: String,
    category_overrides: Map<String, Value>,
    decisions: Vec<(String, Decision)>,
    levels: Vec<DirectoryLevelPresence>,
    directory_rule_paths: Vec<String>,
    cwd: String,
    home: String,
}

impl ConfigureContext {
    fn resolve_write_target(&self) -> WriteTarget {
        choose_write_target(&ChooseWriteTargetParams {
            cwd: &self.cwd,
            home: &self.home,
            levels: &self.levels,
            directory_rule_paths: &self.directory_rule_paths,
            active_config_profile: &self.active_config_profile,
            absolute: &agent_shim_host::absolute,
        })
    }
}

fn build_configure_context(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    cwd: &str,
    home: &str,
    claude_home: &str,
    identity_name: &str,
    path_arg: Option<&str>,
) -> Result<ConfigureContext, CliError> {
    let Some(identity) = read_identity(&RealConfigFs, paths, identity_name, &is_time_zone)? else {
        return Err(identity_not_found(&RealConfigFs, paths, identity_name)?.into());
    };

    let (defaults, overlay) = load_classification(&RealConfigFs, paths)?;
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    let loaded_prelim = load_cascade_sources(&LoadCascadeSourcesParams {
        fs: &RealConfigFs,
        paths,
        home,
        cwd,
        is_time_zone: &is_time_zone,
        is_readable: &is_readable,
        base_config_profile: None,
        cli_override: None,
    })?;
    let selections = loaded_prelim.directory_selections();
    let global_default_profile = loaded_prelim
        .global_config
        .as_ref()
        .and_then(|g| g.get("defaultConfigProfile"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let walk_up_limit = loaded_prelim
        .global_config
        .as_ref()
        .and_then(|g| g.get("walkUpLimit"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let profile_decision = decide_config_profile(&DecideConfigProfileParams {
        env,
        cli_flag_config_profile: None,
        directory_rule_config_profile: selections.config_profile.as_deref(),
        identity_default_config_profile: identity
            .get("defaultConfigProfile")
            .and_then(Value::as_str),
        global_default_config_profile: global_default_profile.as_deref(),
    });
    let Some(active_config_profile) = profile_decision.name else {
        return Err(CliError::Failure(format!(
            "No configuration profile resolves for identity \"{identity_name}\" at \"{cwd}\". Create one with `agent-shim profile add <name>` and make it this identity's default with `agent-shim identity set {identity_name} --default-profile <name>` before running `configure`."
        )));
    };

    let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
        fs: &RealConfigFs,
        paths,
        home,
        cwd,
        is_time_zone: &is_time_zone,
        is_readable: &is_readable,
        base_config_profile: Some(active_config_profile.clone()),
        cli_override: None,
    })?;

    let profile_error: RefCell<Option<ConfigStoreError>> = RefCell::new(None);
    let load_profile = |name: &str| match load_profile_source(&RealConfigFs, paths, name) {
        Ok(src) => src,
        Err(err) => {
            let mut slot = profile_error.borrow_mut();
            if slot.is_none() {
                *slot = Some(err);
            }
            None
        }
    };
    let cascade = loaded.as_cascade_input(&load_profile);
    let descend = check_descend_policy(&cascade, home)
        .map_err(|e| CliError::Failure(e.0))?
        .with_target(path_arg);
    if let Some(err) = profile_error.borrow_mut().take() {
        return Err(err.into());
    }

    let git = resolve_git_branch(&RealRunPort, cwd);
    let farm_fs = RealFarmFs::new();
    let facts = build_entry_facts(&BuildEntryFactsParams {
        fs: &farm_fs,
        claude_home,
        home,
        now_ms: now_epoch_ms(),
        env,
        branch: git.branch,
        branch_detached: git.detached,
        descend: &descend,
    })
    .map_err(|fault| CliError::Failure(fault.to_string()))?;

    let resolved = resolve_decisions(&ResolveDecisionsInput {
        facts: &facts,
        claude_home,
        cascade: &cascade,
        defaults: &defaults,
        overlay: overlay.as_ref(),
    })
    .map_err(|e| CliError::Failure(e.message()))?;
    if let Some(err) = profile_error.borrow_mut().take() {
        return Err(err.into());
    }

    let mut category_overrides = Map::new();
    for (cat, shared) in &resolved.flattened.categories {
        category_overrides.insert(cat.clone(), Value::Bool(*shared));
    }

    let levels = build_write_target_levels(cwd, home, walk_up_limit.as_deref());
    let directory_rule_paths = read_directory_rules(&RealConfigFs, paths)?
        .get("rules")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| r.get("path").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    Ok(ConfigureContext {
        identity_name: identity_name.to_owned(),
        active_config_profile,
        category_overrides,
        decisions: resolved.decisions,
        levels,
        directory_rule_paths,
        cwd: cwd.to_owned(),
        home: home.to_owned(),
    })
}

fn run_profile_direct_mode(
    paths: &LayoutPaths,
    prompts: &dyn PromptsPort,
    io: &mut CliIo,
) -> Result<(), CliError> {
    let profiles = list_profiles(&RealConfigFs, paths, &mut |_, _| {})?;
    if profiles.is_empty() {
        io.out_line(
            "No configuration profiles exist yet. Run `agent-shim profile add <name>` first.",
        );
        return Ok(());
    }

    let profile_opts: Vec<PromptOption> = profiles
        .iter()
        .map(|entry| PromptOption::new(&entry.name, &entry.name))
        .collect();
    let chosen_outcome = prompts
        .select(&SelectParams {
            message: "Which configuration profile do you want to edit directly?".to_owned(),
            options: profile_opts,
            initial_value: None,
        })
        .map_err(prompt_err)?;
    let Some(chosen) = chosen_outcome.into_option() else {
        prompts.cancel("Cancelled.");
        return Ok(());
    };

    let profile = read_profile(&RealConfigFs, paths, &chosen)?;
    let cat_map = profile
        .as_ref()
        .and_then(|v| v.get("categories"))
        .and_then(Value::as_object);
    let current = resolve_category_state(cat_map);

    let options: Vec<PromptOption> = OVERRIDABLE_CATEGORIES
        .iter()
        .map(|cat| PromptOption {
            value: (*cat).to_owned(),
            label: category_label(cat).to_owned(),
            hint: Some(if current[*cat] {
                "currently shared".to_owned()
            } else {
                "currently hidden".to_owned()
            }),
            disabled: false,
        })
        .collect();
    let initial_values: Vec<String> = OVERRIDABLE_CATEGORIES
        .iter()
        .filter(|cat| current[**cat])
        .map(|cat| (*cat).to_owned())
        .collect();

    let selected_outcome = prompts
        .multiselect(&MultiselectParams {
            message: format!("Which categories should configuration profile \"{chosen}\" share?"),
            options,
            initial_values,
        })
        .map_err(prompt_err)?;
    let Some(selected) = selected_outcome.into_option() else {
        prompts.cancel("Cancelled.");
        return Ok(());
    };

    let mut patch = Map::new();
    for cat in OVERRIDABLE_CATEGORIES {
        let now_shared = selected.iter().any(|s| s == cat);
        if now_shared != current[cat] {
            patch.insert((*cat).to_owned(), Value::Bool(now_shared));
        }
    }
    if patch.is_empty() {
        io.out_line("No changes.");
        return Ok(());
    }
    set_profile_categories(&RealConfigFs, paths, &chosen, &patch, pid(), &next_token())?;
    io.out_line(&format!("Updated configuration profile \"{chosen}\"."));
    Ok(())
}

fn run_categories_mode(
    paths: &LayoutPaths,
    prompts: &dyn PromptsPort,
    io: &mut CliIo,
    context: &ConfigureContext,
) -> Result<(), CliError> {
    let action_outcome = prompts
        .select(&SelectParams {
            message: format!("Configure identity \"{}\"", context.identity_name),
            options: vec![
                PromptOption::new(
                    "toggle",
                    "Toggle top-level categories for the resolved state",
                ),
                PromptOption::new("profile", "Edit a specific configuration profile directly"),
            ],
            initial_value: None,
        })
        .map_err(prompt_err)?;
    let Some(action) = action_outcome.into_option() else {
        prompts.cancel("Cancelled.");
        return Ok(());
    };
    if action == "profile" {
        return run_profile_direct_mode(paths, prompts, io);
    }

    let current = resolve_category_state(Some(&context.category_overrides));
    let mut secret_opt = PromptOption::new("secret", category_label("secret"));
    secret_opt.hint = Some("never shared, cannot be toggled".to_owned());
    secret_opt.disabled = true;

    let mut options = vec![secret_opt];
    for cat in OVERRIDABLE_CATEGORIES {
        options.push(PromptOption {
            value: (*cat).to_owned(),
            label: category_label(cat).to_owned(),
            hint: Some(if current[cat] {
                "currently shared".to_owned()
            } else {
                "currently hidden".to_owned()
            }),
            disabled: false,
        });
    }
    let initial_values: Vec<String> = OVERRIDABLE_CATEGORIES
        .iter()
        .filter(|cat| current[**cat])
        .map(|cat| (*cat).to_owned())
        .collect();

    let selected_outcome = prompts
        .multiselect(&MultiselectParams {
            message: "Which categories should be shared?".to_owned(),
            options,
            initial_values,
        })
        .map_err(prompt_err)?;
    let Some(selected) = selected_outcome.into_option() else {
        prompts.cancel("Cancelled.");
        return Ok(());
    };

    let mut patch = Map::new();
    for cat in OVERRIDABLE_CATEGORIES {
        let now_shared = selected.iter().any(|s| s == cat);
        if now_shared != current[cat] {
            patch.insert((*cat).to_owned(), Value::Bool(now_shared));
        }
    }
    if patch.is_empty() {
        io.out_line("No changes.");
        return Ok(());
    }

    let target = context.resolve_write_target();
    write_category_patch(paths, &target, &patch)?;
    io.out_line(&format!(
        "Updated categories via {}.",
        describe_write_target(&target)
    ));
    Ok(())
}

struct ChildEntry {
    rel_path: String,
    name: String,
    category: &'static str,
    shared: bool,
}

fn parent_of(rel_path: &str) -> &str {
    match rel_path.rfind('/') {
        None => "",
        Some(idx) => &rel_path[..idx],
    }
}

fn child_entries_of(decisions: &[(String, Decision)], parent_path: &str) -> Vec<ChildEntry> {
    let mut children = Vec::new();
    for (rel_path, decision) in decisions {
        let Some(cat) = decision.category else {
            continue;
        };
        if parent_of(rel_path) != parent_path {
            continue;
        }
        let name = if parent_path.is_empty() {
            (*rel_path).clone()
        } else {
            rel_path
                .strip_prefix(&format!("{parent_path}/"))
                .unwrap_or(rel_path)
                .to_owned()
        };
        children.push(ChildEntry {
            rel_path: (*rel_path).clone(),
            name,
            category: cat,
            shared: decision.shared,
        });
    }
    children.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    children
}

fn run_entries_mode(
    paths: &LayoutPaths,
    prompts: &dyn PromptsPort,
    io: &mut CliIo,
    context: &ConfigureContext,
    entries_path: &str,
) -> Result<(), CliError> {
    let children = child_entries_of(&context.decisions, entries_path);
    if children.is_empty() {
        io.out_line(&format!("No entries found under \"{entries_path}\"."));
        return Ok(());
    }

    let options: Vec<PromptOption> = children
        .iter()
        .map(|child| PromptOption {
            value: child.rel_path.clone(),
            label: child.name.clone(),
            hint: Some(if child.shared {
                "currently shared".to_owned()
            } else {
                "currently hidden".to_owned()
            }),
            disabled: false,
        })
        .collect();
    let initial_values: Vec<String> = children
        .iter()
        .filter(|child| child.shared)
        .map(|child| child.rel_path.clone())
        .collect();

    let selected_outcome = prompts
        .multiselect(&MultiselectParams {
            message: format!("Which entries under \"{entries_path}\" should be shared?"),
            options,
            initial_values,
        })
        .map_err(prompt_err)?;
    let Some(selected) = selected_outcome.into_option() else {
        prompts.cancel("Cancelled.");
        return Ok(());
    };

    let mut patch = Map::new();
    for child in &children {
        let now_shared = selected.iter().any(|s| s == &child.rel_path);
        if now_shared != child.shared {
            patch.insert(
                format!("{}/{}", child.category, child.rel_path),
                Value::Bool(now_shared),
            );
        }
    }
    if patch.is_empty() {
        io.out_line("No changes.");
        return Ok(());
    }

    let target = context.resolve_write_target();
    write_entries_patch(paths, &target, &patch)?;
    io.out_line(&format!(
        "Updated entries via {}.",
        describe_write_target(&target)
    ));
    Ok(())
}

fn resolve_launch_identity(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home: &str,
    cwd: &str,
) -> Result<Option<String>, CliError> {
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
        fs: &RealConfigFs,
        paths,
        home,
        cwd,
        is_time_zone: &is_time_zone,
        is_readable: &is_readable,
        base_config_profile: None,
        cli_override: None,
    })?;
    let selections = loaded.directory_selections();
    let decision = decide_identity(&DecideIdentityParams {
        env,
        argv0_identity: None,
        directory_pinned_identity: selections.identity.as_deref(),
        read_active_identity_file: &|| read_active_identity(&RealConfigFs, paths).ok().flatten(),
    })?;
    if let Some(ref pool) = decision.pool {
        return Err(CliError::Usage(format!(
            "Launches here pick a member of pool \"{pool}\" at launch time, so there is no single identity to configure. Pass --identity <name>."
        )));
    }
    Ok(decision.name)
}

/// Executes `agent-shim configure [path]` using the `PromptsPort` and TTY flag wired on `ctx`.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when run without an interactive terminal or with an unresolvable
/// or pool-based identity, and [`CliError::Failure`] when no profile resolves or writing fails.
pub fn handle_configure(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let paths = ctx.paths.clone();
    let env = ctx.env.clone();
    let cwd_str = ctx.cwd.to_string_lossy().into_owned();
    let is_interactive = ctx.is_interactive;
    handle_configure_with_prompts(
        parsed,
        &paths,
        &env,
        &cwd_str,
        ctx.prompts,
        is_interactive,
        &mut ctx.io,
    )
}

/// Executes `agent-shim configure [path]` with explicit injected prompt and interactivity ports.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when non-interactive or lacking a single resolved identity, and
/// [`CliError::Failure`] on config store or resolved-profile errors.
pub fn handle_configure_with_prompts(
    parsed: &Parsed,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    cwd: &str,
    prompts: &dyn PromptsPort,
    is_interactive: bool,
    io: &mut CliIo,
) -> Result<(), CliError> {
    if !is_interactive {
        return Err(CliError::Usage(
            "`agent-shim configure` is interactive and needs a terminal. From a script, use `agent-shim profile set` or edit the files it writes.".to_owned(),
        ));
    }

    let home = resolve_home_dir(env);
    let claude_home = resolve_claude_home(env, &home);
    if !configure_classifications(prompts, paths, &claude_home, io)? {
        return Ok(());
    }

    let identity_name = match parsed.str_opt("identity") {
        Some(name) => {
            if let Some(pool) = agent_shim_core::pools::pool_name_of(name) {
                return Err(CliError::Usage(format!(
                    "Launches here pick a member of pool \"{pool}\" at launch time, so there is no single identity to configure. Pass --identity <name>."
                )));
            }
            name.to_owned()
        }
        None => resolve_launch_identity(paths, env, &home, cwd)?.ok_or_else(|| {
            CliError::Usage(format!(
                "No identity resolves in \"{cwd}\": pass --identity <name>, or select one with `agent-shim identity use <name>`."
            ))
        })?,
    };

    let path_arg = parsed.args.first().map(String::as_str);
    let context = build_configure_context(
        paths,
        env,
        cwd,
        &home,
        &claude_home,
        &identity_name,
        path_arg,
    )?;

    match path_arg {
        None => run_categories_mode(paths, prompts, io, &context),
        Some(rel) => run_entries_mode(paths, prompts, io, &context, rel),
    }
}
