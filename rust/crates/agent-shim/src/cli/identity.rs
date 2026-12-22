//! CLI handlers for `agent-shim identity <add|list|show|set|grant|revoke|remove|rename|use|resync|resolve-conflicts>`
//! and the `@<name>` shortcut matching `src/identityManager.ts`, `src/identityResync.ts`, and `src/realIdentityRename.ts`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use agent_shim_core::config_parse::is_valid_identity_label;
use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::credentials::cache::{
    CacheMergeOutcome, CredentialCacheConfig, CredentialCacheStore as CoreCacheStore,
};
use agent_shim_core::credentials::{describe_source, summarise_credential};
use agent_shim_core::identity_rename::locks::{LockOptions, LockPorts};
use agent_shim_core::identity_rename::{
    CachedCredentialEntry, CredentialCacheRenamePort, CredentialCacheStore as RenameCacheStore,
    IdentityRenameError, IdentityRenamePorts, KeychainLoginPlan, KeychainRenamePort,
    NoopInterruptPort, RenameOptions, SessionProbePort, SessionProcess, UsageLogPort,
    describe_identity_move, describe_identity_rename, discard_rename_journal,
    guard_identity_add_name, guard_identity_remove_name, move_identity, rename_identity,
};
#[cfg(target_os = "macos")]
use agent_shim_core::identity_sessions::sessions_in_listing;
#[cfg(target_os = "linux")]
use agent_shim_core::identity_sessions::{ProcRead, ProcessTable, sessions_in_proc};
use agent_shim_core::launcher_core::farm::{
    ClassificationPair, FarmConflict, FarmConflictChoice, FarmLockOptions,
    ResolveFarmConflictsParams, ResyncFarmParams, resolve_farm_conflicts, resync_farm,
};
use agent_shim_core::launcher_core::identity::{
    LoadCascadeSourcesParams, load_cascade_sources, load_profile_source,
};
use agent_shim_core::launcher_core::launch_records::live_launches_on;
use agent_shim_core::names::is_file_name;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::extends::ProfileSource;
use agent_shim_core::stores::identities::{
    GrantSessions, IdentityCredentialChange, IdentityGrant, IdentityListing, add_identity,
    cache_file_name_for, grant_identity_login, grants_from_value, identity_directory,
    identity_exists, identity_id_of, identity_not_found, identity_records, list_identities,
    read_identity, read_identity_by_id, remove_identity, require_stored_identity_id,
    revoke_identity_login, set_allow_ambient_credential, set_default_config_profile,
    set_identity_anchors, set_identity_credential, set_identity_label, set_identity_provider,
    set_tool_login, use_identity,
};
use agent_shim_core::stores::profiles::require_profile_exists;
use agent_shim_core::stores::providers::provider_exists;
use agent_shim_core::usage::store::{read_account_metadata_strict, read_usage_log};
use agent_shim_core::usage::windows::{describe_identity_account, summarise_identity_account};
use agent_shim_door::provider_route::parse_credential_block;
use agent_shim_door::real_port::real_is_process_running;
use agent_shim_host::anchor::{Anchor, format_anchor};
use agent_shim_host::tty_prompts::{PromptOption, TextParams};
use serde_json::{Map, Value, json};

use crate::launcher::claude::load_classification;
use crate::launcher::real_ports::{
    RealConfigFs, RealCredentialCachePort, RealFarmFs, RealRunPort, next_token, now_epoch_ms,
    real_identity_names_lock_ports, resolve_claude_home, resolve_git_branch, resolve_home_dir,
    sleep_sync_u64, with_identity_names_lock,
};
use crate::launcher::wizards::{KeychainLoginCheck, RealKeychainLoginCheck, run_identity_wizard};
use crate::parse::Parsed;

use super::error::CliError;
use super::format::{
    CliContext, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::{
    CREDENTIAL_SOURCE_SYNTAX, CredentialCacheOpts, IDENTITY_LABEL_RULE, anchor_to_json,
    cache_change, collect_anchors, collect_credential_sources, collect_grant_features,
    collect_session_ids, collect_tool_login_assignments, collect_tool_login_surfaces, is_time_zone,
};

/// Executes `agent-shim identity <verb>` commands.
///
/// # Errors
///
/// Returns [`CliError`] on invalid options, missing identities, lock/keychain conflicts, or IO faults.
pub fn handle_identity(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "add" => cmd_add(parsed, ctx),
        "list" => cmd_list(parsed, ctx),
        "show" => cmd_show(parsed, ctx),
        "set" => cmd_set(parsed, ctx),
        "grant" => cmd_grant(parsed, ctx),
        "revoke" => cmd_revoke(parsed, ctx),
        "remove" => cmd_remove(parsed, ctx),
        "rename" => cmd_rename(parsed, ctx),
        "use" => cmd_use(parsed, ctx),
        "resync" => cmd_resync(parsed, ctx),
        "resolve-conflicts" => cmd_resolve_conflicts(parsed, ctx),
        _ => Err(CliError::Usage(format!(
            "Unknown identity subcommand \"{verb}\"."
        ))),
    }
}

/// Selects the active identity or `pool:<name>` for top-level `@<name>` invocation.
///
/// # Errors
///
/// Returns [`CliError`] if the identity/pool does not exist (and cannot be interactively created) or IO fails.
pub fn select_identity_shortcut(name: &str, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    select_identity_named(name, false, ctx)
}

fn pid() -> u32 {
    std::process::id()
}

fn identity_write_view(identity: &Value) -> Value {
    let mut out = Map::new();
    for field in [
        "agent",
        "name",
        "label",
        "defaultConfigProfile",
        "provider",
        "allowAmbientCredential",
    ] {
        if let Some(v) = identity.get(field) {
            out.insert(field.to_owned(), v.clone());
        }
    }
    if let Some(cred_val) = identity.get("credential")
        && let Some(block) = parse_credential_block(cred_val)
    {
        out.insert(
            "credential".to_owned(),
            summarise_credential(&block).to_json(),
        );
    }
    for field in ["anchors", "grants", "toolLogins"] {
        if let Some(v) = identity.get(field) {
            out.insert(field.to_owned(), v.clone());
        }
    }
    Value::Object(out)
}

fn collect_logged_ids(paths: &LayoutPaths) -> BTreeSet<String> {
    read_usage_log(&RealConfigFs, Path::new(&paths.usage_log_dir), None)
        .records
        .into_iter()
        .filter_map(|r| r.identity)
        .collect()
}

type KeychainCacheProbe = Box<dyn Fn(&str) -> bool>;

#[cfg(target_os = "macos")]
fn keychain_has_cache_fn() -> Option<KeychainCacheProbe> {
    use agent_shim_core::credentials::cache::KEYCHAIN_CACHE_SERVICE;
    use agent_shim_host::keychain::{RealSecurityRunner, read_generic_password};
    Some(Box::new(|owner: &str| {
        read_generic_password(&RealSecurityRunner, KEYCHAIN_CACHE_SERVICE, Some(owner))
            .ok()
            .flatten()
            .is_some()
    }))
}

#[cfg(not(target_os = "macos"))]
fn keychain_has_cache_fn() -> Option<KeychainCacheProbe> {
    None
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let agent = parsed.str_opt("agent").map(str::to_owned);
    let keep_keychain_login = parsed.flag("keepKeychainLogin");
    let name_arg = parsed.args.first().map(String::as_str);

    let name = match name_arg {
        None => {
            if !ctx.is_interactive || json_out || agent.is_some() || keep_keychain_login {
                return Err(CliError::MissingInput {
                    option: "<name>".to_owned(),
                    what: "Identity name".to_owned(),
                });
            }
            let outcome = ctx
                .prompts
                .text(&TextParams {
                    message: "Name for the new identity:".to_owned(),
                    placeholder: None,
                    initial_value: None,
                    validate: Some(&|value| {
                        if !is_file_name(value) {
                            Some(
                                "Identity names must start with a letter or number and contain only letters, numbers, '.', '-', '_', or '@'."
                                    .to_owned(),
                            )
                        } else if identity_exists(&RealConfigFs, &ctx.paths, value).unwrap_or(false)
                        {
                            Some(format!("Identity \"{value}\" already exists."))
                        } else {
                            None
                        }
                    }),
                })
                .map_err(|e| CliError::Failure(e.to_string()))?;
            let Some(entered) = outcome.into_option() else {
                return Err(CliError::PromptCancelled);
            };
            let confirmed = run_identity_wizard(
                ctx.prompts,
                &RealConfigFs,
                &ctx.paths,
                &entered,
                &RealKeychainLoginCheck,
                false,
            )?;
            if !confirmed {
                return Err(CliError::PromptCancelled);
            }
            let created = read_identity(&RealConfigFs, &ctx.paths, &entered, &is_time_zone)?
                .ok_or_else(|| CliError::Failure(format!("Identity \"{entered}\" not found.")))?;
            report_mutation(
                &mut ctx.io,
                false,
                &MutationReport {
                    action: MutationAction::Created,
                    kind: "identity",
                    name: entered.clone(),
                    value: Some(identity_write_view(&created)),
                    removed: None,
                },
                |io| io.out_line(&format!("Created identity \"{entered}\".")),
            );
            return Ok(());
        }
        Some(n) => n.to_owned(),
    };

    if !is_file_name(&name) {
        return Err(CliError::Usage(format!(
            "Invalid identity name \"{name}\": a name may contain letters, numbers, '.', '_', '-' or '@', and must not start with '.'."
        )));
    }

    let lock_tok = next_token();
    let farm_fs = RealFarmFs::new();
    let lock_ports = real_identity_names_lock_ports(&farm_fs, &lock_tok);
    let logged_ids = collect_logged_ids(&ctx.paths);
    let kc_probe = keychain_has_cache_fn();
    let kc_ref = kc_probe.as_deref();

    let (chosen_id, created) = with_identity_names_lock(&ctx.paths, &lock_ports, || {
        guard_identity_add_name(&RealConfigFs, &ctx.paths, &name)?;
        if !keep_keychain_login {
            let prospective_dir = identity_directory(&ctx.paths, &name);
            RealKeychainLoginCheck
                .require_no_leftover_login(&prospective_dir.to_string_lossy(), &name)?;
        }
        let added = add_identity(
            &RealConfigFs,
            &ctx.paths,
            &name,
            agent.as_deref(),
            None,
            &logged_ids,
            kc_ref,
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        Ok::<_, CliError>(added)
    })
    .map_err(|lock_err| CliError::Failure(lock_err.to_string()))??;

    let _ = chosen_id;
    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Created,
            kind: "identity",
            name: name.clone(),
            value: Some(identity_write_view(&created)),
            removed: None,
        },
        |io| io.out_line(&format!("Created identity \"{name}\".")),
    );
    Ok(())
}

fn account_line(paths: &LayoutPaths, id: &str) -> Result<Option<String>, String> {
    match read_account_metadata_strict(&RealConfigFs, Path::new(&paths.identities_dir), id) {
        Ok(None) => Ok(None),
        Ok(Some(meta)) => {
            Ok(summarise_identity_account(&meta).map(|s| describe_identity_account(&s)))
        }
        Err(err) => Err(err.detail),
    }
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let entries = list_identities(&RealConfigFs, &ctx.paths, &is_time_zone)?;

    if json_out {
        let items: Vec<Value> = entries
            .iter()
            .map(|entry| {
                let mut obj = Map::new();
                obj.insert("name".to_owned(), Value::String(entry.name.clone()));
                obj.insert("id".to_owned(), Value::String(entry.id.clone()));
                obj.insert("isActive".to_owned(), Value::Bool(entry.is_active));
                obj.insert("displaced".to_owned(), Value::Bool(entry.displaced));
                if let Some(ref p) = entry.problem {
                    obj.insert("problem".to_owned(), Value::String(p.clone()));
                }
                if let Some(ref id_val) = entry.identity {
                    obj.insert("identity".to_owned(), identity_write_view(id_val));
                }
                if entry.identity.is_some()
                    && let Ok(Some(acct)) = account_line(&ctx.paths, &entry.id)
                {
                    obj.insert("account".to_owned(), Value::String(acct));
                }
                Value::Object(obj)
            })
            .collect();
        print_json(&mut ctx.io, &Value::Array(items));
        return Ok(());
    }

    if entries.is_empty() {
        ctx.io
            .out_line("No identities yet. Run `agent-shim identity add <name>` to create one.");
        return Ok(());
    }

    for entry in &entries {
        let marker = if entry.is_active { "* " } else { "  " };
        let mut line = format!("{marker}{}", entry.name);
        if let Some(ref id_val) = entry.identity {
            if let Some(label) = id_val.get("label").and_then(Value::as_str) {
                line.push_str(&format!(" [{label}]"));
            }
            if let Some(agent) = id_val.get("agent").and_then(Value::as_str)
                && agent != "claude"
            {
                line.push_str(&format!(" <{agent}>"));
            }
            if let Some(prov) = id_val.get("provider").and_then(Value::as_str) {
                line.push_str(&format!(" (provider {prov})"));
            }
            if let Ok(Some(acct)) = account_line(&ctx.paths, &entry.id)
                && !acct.is_empty()
            {
                line.push_str(&format!(" — {acct}"));
            }
        }
        if let Some(ref problem) = entry.problem {
            line.push_str(&format!(" — {problem}"));
        }
        ctx.io.out_line(&line);
    }
    Ok(())
}

fn format_identity_show(
    ctx: &mut CliContext<'_>,
    entry: &IdentityListing,
    id_to_name: &BTreeMap<String, String>,
) {
    let active_tag = if entry.is_active { " (active)" } else { "" };
    ctx.io
        .out_line(&format!("Identity: {}{active_tag}", entry.name));
    ctx.io.out_line(&format!(
        "  Directory: {}",
        identity_directory(&ctx.paths, &entry.id).display()
    ));
    if let Some(ref problem) = entry.problem {
        ctx.io.out_line(&format!("  Problem: {problem}"));
    }
    let Some(ref id_val) = entry.identity else {
        return;
    };
    if let Some(label) = id_val.get("label").and_then(Value::as_str) {
        ctx.io.out_line(&format!("  Label: {label}"));
    }
    if let Some(agent) = id_val.get("agent").and_then(Value::as_str) {
        ctx.io.out_line(&format!("  Agent: {agent}"));
    }
    if let Some(prof) = id_val.get("defaultConfigProfile").and_then(Value::as_str) {
        ctx.io.out_line(&format!("  Default profile: {prof}"));
    }
    if let Some(prov) = id_val.get("provider").and_then(Value::as_str) {
        ctx.io.out_line(&format!("  Provider: {prov}"));
    }
    if id_val
        .get("allowAmbientCredential")
        .and_then(Value::as_bool)
        == Some(true)
    {
        ctx.io.out_line("  Ambient credential: allowed");
    }
    if let Some(cred) = id_val.get("credential")
        && let Some(block) = parse_credential_block(cred)
    {
        let sources: Vec<String> = block.sources.iter().map(describe_source).collect();
        ctx.io.out_line(&format!(
            "  Credential ({}): {}",
            block.target.map_or(
                "bearer",
                agent_shim_core::credentials::CredentialTarget::as_str
            ),
            sources.join(" -> ")
        ));
    }
    if let Some(anchors) = id_val.get("anchors").and_then(Value::as_array) {
        let formatted: Vec<String> = anchors
            .iter()
            .filter_map(|a| {
                let days = a
                    .get("days")?
                    .as_array()?
                    .iter()
                    .filter_map(|d| d.as_str().map(str::to_owned))
                    .collect();
                let time = a.get("time")?.as_str()?.to_owned();
                let tz = a.get("timeZone").and_then(Value::as_str).map(str::to_owned);
                Some(format_anchor(&Anchor {
                    days,
                    time,
                    time_zone: tz,
                }))
            })
            .collect();
        if !formatted.is_empty() {
            ctx.io
                .out_line(&format!("  Anchors: {}", formatted.join(", ")));
        }
    }
    if let Ok(Some(acct)) = account_line(&ctx.paths, &entry.id)
        && !acct.is_empty()
    {
        ctx.io.out_line(&format!("  Account: {acct}"));
    }
    let grants: Vec<IdentityGrant> = grants_from_value(id_val);
    for grant in grants {
        let to_name = id_to_name
            .get(&grant.to)
            .cloned()
            .unwrap_or_else(|| grant.to.clone());
        let sess = match grant.sessions {
            None => String::new(),
            Some(GrantSessions::All) => " [all sessions]".to_owned(),
            Some(GrantSessions::Sessions(ids)) => format!(" [sessions: {}]", ids.join(", ")),
        };
        ctx.io.out_line(&format!(
            "  Grants to {to_name}: {}{sess}",
            grant.features.join(", ")
        ));
    }
    if let Some(tl) = id_val.get("toolLogins").and_then(Value::as_object) {
        for (surface, lender_id_val) in tl {
            if let Some(lid) = lender_id_val.as_str() {
                let lender_name = id_to_name
                    .get(lid)
                    .cloned()
                    .unwrap_or_else(|| lid.to_owned());
                ctx.io
                    .out_line(&format!("  Tool login {surface}: {lender_name}"));
            }
        }
    }
}

fn cmd_show(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    let id = require_stored_identity_id(&RealConfigFs, &ctx.paths, name)?;
    let listings = list_identities(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let entry = listings
        .iter()
        .find(|e| e.id == id)
        .cloned()
        .ok_or_else(|| CliError::Failure(format!("Identity \"{name}\" not found.")))?;

    if json_out {
        let mut obj = Map::new();
        obj.insert("name".to_owned(), Value::String(entry.name));
        obj.insert("id".to_owned(), Value::String(entry.id.clone()));
        obj.insert(
            "directory".to_owned(),
            Value::String(
                identity_directory(&ctx.paths, &entry.id)
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
        obj.insert("isActive".to_owned(), Value::Bool(entry.is_active));
        if let Some(ref id_val) = entry.identity {
            obj.insert("identity".to_owned(), identity_write_view(id_val));
        }
        if let Ok(Some(acct)) = account_line(&ctx.paths, &entry.id) {
            obj.insert("account".to_owned(), Value::String(acct));
        }
        if let Some(ref problem) = entry.problem {
            obj.insert("problem".to_owned(), Value::String(problem.clone()));
        }
        print_json(&mut ctx.io, &Value::Object(obj));
        return Ok(());
    }

    let id_to_name: BTreeMap<String, String> = identity_records(&RealConfigFs, &ctx.paths)
        .into_iter()
        .filter_map(|r| r.name.map(|n| (r.id, n)))
        .collect();
    format_identity_show(ctx, &entry, &id_to_name);
    Ok(())
}

fn existing_cache_config(identity: &Value) -> Option<CredentialCacheConfig> {
    let cache_obj = identity.get("credential")?.get("cache")?.as_object()?;
    let ttl = cache_obj
        .get("ttl")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let store = match cache_obj.get("store").and_then(Value::as_str) {
        Some("file") => Some(CoreCacheStore::File),
        Some("keychain") => Some(CoreCacheStore::Keychain),
        _ => None,
    };
    Some(CredentialCacheConfig { ttl, store })
}

fn apply_identity_credential_flags(
    parsed: &Parsed,
    ctx: &CliContext<'_>,
    name: &str,
    existing_identity: &Value,
    token: &str,
) -> Result<(), CliError> {
    let cred_cleared = parsed.is_negated("credential");
    let raw_sources = parsed.str_list("credential").unwrap_or(&[]);
    let cred_target = parsed.str_opt("credentialTarget").map(str::to_owned);
    let cache_ttl = parsed.str_opt("credentialCacheTtl").map(str::to_owned);
    let cache_store = parsed.str_opt("credentialCacheStore").map(str::to_owned);
    let cache_tri = parsed.tri_bool("credentialCache");

    let has_cache_opts = cache_ttl.is_some() || cache_store.is_some() || cache_tri.is_some();

    if cred_cleared && (!raw_sources.is_empty() || cred_target.is_some() || has_cache_opts) {
        return Err(CliError::Usage(
            "--no-credential cannot be combined with --credential, --credential-target, or --credential-cache*."
                .to_owned(),
        ));
    }

    if cred_cleared {
        set_identity_credential(
            &RealConfigFs,
            &ctx.paths,
            name,
            &IdentityCredentialChange::Clear,
            &is_time_zone,
            pid(),
            token,
        )?;
        return Ok(());
    }

    let sources = if raw_sources.is_empty() {
        None
    } else {
        Some(collect_credential_sources(raw_sources)?)
    };

    let cache_patch = if has_cache_opts {
        let existing_cfg = existing_cache_config(existing_identity);
        let outcome = cache_change(
            &CredentialCacheOpts {
                ttl: cache_ttl,
                store: cache_store,
                enabled: cache_tri,
            },
            existing_cfg.as_ref(),
        )?;
        match outcome {
            CacheMergeOutcome::Unchanged => None,
            CacheMergeOutcome::Remove => Some(None),
            CacheMergeOutcome::Set(cfg) => Some(Some(cfg.to_json())),
        }
    } else {
        None
    };

    if sources.is_some() || cred_target.is_some() || cache_patch.is_some() {
        set_identity_credential(
            &RealConfigFs,
            &ctx.paths,
            name,
            &IdentityCredentialChange::Update {
                sources,
                target: cred_target,
                cache: cache_patch,
            },
            &is_time_zone,
            pid(),
            token,
        )?;
    }
    Ok(())
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    if !parsed.has_any_explicit_except(&["json"]) {
        return Err(CliError::Usage(format!(
            "No changes specified. Pass --label, --default-profile, --provider, --allow-ambient-credential, --credential ({CREDENTIAL_SOURCE_SYNTAX}), --anchor, --tool-login, or --clear-tool-login."
        )));
    }

    let id = require_stored_identity_id(&RealConfigFs, &ctx.paths, name)?;
    let existing = read_identity_by_id(&RealConfigFs, &ctx.paths, &id, &is_time_zone)?
        .ok_or_else(|| CliError::Failure(format!("Identity \"{name}\" not found.")))?;

    let label = parsed
        .opt_str_or_negated("label")
        .map(|o| o.map(str::to_owned));
    if let Some(Some(ref lbl)) = label
        && !is_valid_identity_label(lbl)
    {
        return Err(CliError::Usage(format!(
            "Invalid identity label: {IDENTITY_LABEL_RULE}."
        )));
    }

    let default_profile = parsed
        .opt_str_or_negated("defaultProfile")
        .map(|o| o.map(str::to_owned));
    if let Some(Some(ref prof)) = default_profile {
        require_profile_exists(&RealConfigFs, &ctx.paths, prof)?;
    }

    let provider = parsed
        .opt_str_or_negated("provider")
        .map(|o| o.map(str::to_owned));
    if let Some(Some(ref prov)) = provider
        && !provider_exists(&RealConfigFs, &ctx.paths, prov)?
    {
        return Err(CliError::Failure(format!("No provider named \"{prov}\".")));
    }

    let allow_ambient = parsed.tri_bool("allowAmbientCredential");
    let anchors_change = match parsed.opt_list_or_negated("anchor") {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw_anchors)) => {
            let parsed_anchors = collect_anchors(raw_anchors)?;
            let values: Vec<Value> = parsed_anchors.iter().map(anchor_to_json).collect();
            Some(Some(values))
        }
    };

    let tool_logins = collect_tool_login_assignments(parsed.str_list("toolLogin").unwrap_or(&[]))?;
    let clear_surfaces =
        collect_tool_login_surfaces(parsed.str_list("clearToolLogin").unwrap_or(&[]))?;
    for (_, lender) in &tool_logins {
        require_stored_identity_id(&RealConfigFs, &ctx.paths, lender)?;
    }

    // Apply credential updates first so malformed credential flags abort before partial edits.
    apply_identity_credential_flags(parsed, ctx, name, &existing, &next_token())?;

    if let Some(lbl) = label {
        set_identity_label(
            &RealConfigFs,
            &ctx.paths,
            name,
            lbl.as_deref(),
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
    }
    if let Some(prof) = default_profile {
        set_default_config_profile(
            &RealConfigFs,
            &ctx.paths,
            name,
            prof.as_deref(),
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
    }
    if let Some(prov) = provider {
        set_identity_provider(
            &RealConfigFs,
            &ctx.paths,
            name,
            prov.as_deref(),
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
    }
    if let Some(allow) = allow_ambient {
        set_allow_ambient_credential(
            &RealConfigFs,
            &ctx.paths,
            name,
            allow,
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
    }
    if let Some(anchors) = anchors_change {
        set_identity_anchors(
            &RealConfigFs,
            &ctx.paths,
            name,
            anchors.as_deref(),
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
    }
    for surface in &clear_surfaces {
        set_tool_login(
            &RealConfigFs,
            &ctx.paths,
            name,
            surface,
            None,
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
    }
    for (surface, lender) in &tool_logins {
        set_tool_login(
            &RealConfigFs,
            &ctx.paths,
            name,
            surface,
            Some(lender.as_str()),
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
    }

    let updated = read_identity(&RealConfigFs, &ctx.paths, name, &is_time_zone)?
        .ok_or_else(|| CliError::Failure(format!("Identity \"{name}\" not found.")))?;
    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "identity",
            name: name.to_owned(),
            value: Some(identity_write_view(&updated)),
            removed: None,
        },
        |io| io.out_line(&format!("Updated identity \"{name}\".")),
    );
    Ok(())
}

fn cmd_grant(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let lender = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <lender>.".to_owned()))?;
    let borrower = parsed
        .str_opt("to")
        .ok_or_else(|| CliError::Usage("Missing required option --to <borrower>.".to_owned()))?;
    let features = collect_grant_features(parsed.str_list("feature").unwrap_or(&[]))?;
    if features.is_empty() {
        return Err(CliError::Usage(
            "Pass at least one --feature <feature>.".to_owned(),
        ));
    }
    let session_ids = collect_session_ids(parsed.str_list("session").unwrap_or(&[]))?;
    let all_sessions = parsed.flag("allSessions");
    if all_sessions && !session_ids.is_empty() {
        return Err(CliError::Usage(
            "Pass either --session <id> or --all-sessions, not both.".to_owned(),
        ));
    }
    let sessions = if all_sessions {
        Some(GrantSessions::All)
    } else if !session_ids.is_empty() {
        Some(GrantSessions::Sessions(session_ids))
    } else {
        None
    };

    let updated = grant_identity_login(
        &RealConfigFs,
        &ctx.paths,
        lender,
        borrower,
        &features,
        sessions.as_ref(),
        &is_time_zone,
        pid(),
        &next_token(),
    )?;

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "identity",
            name: lender.to_owned(),
            value: Some(identity_write_view(&updated)),
            removed: None,
        },
        |io| {
            io.out_line(&format!(
                "Granted {borrower} use of {lender}'s login for {}.",
                features.join(", ")
            ));
        },
    );
    Ok(())
}

fn cmd_revoke(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let lender = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <lender>.".to_owned()))?;
    let borrower = parsed
        .str_opt("to")
        .ok_or_else(|| CliError::Usage("Missing required option --to <borrower>.".to_owned()))?;

    let raw_features = parsed.str_list("feature").unwrap_or(&[]);
    let features = if raw_features.is_empty() {
        None
    } else {
        Some(collect_grant_features(raw_features)?)
    };
    let raw_sessions = parsed.str_list("session").unwrap_or(&[]);
    let sessions = if raw_sessions.is_empty() {
        None
    } else {
        Some(collect_session_ids(raw_sessions)?)
    };

    let updated = revoke_identity_login(
        &RealConfigFs,
        &ctx.paths,
        lender,
        borrower,
        features.as_deref(),
        sessions.as_deref(),
        &is_time_zone,
        pid(),
        &next_token(),
    )?;

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "identity",
            name: lender.to_owned(),
            value: Some(identity_write_view(&updated)),
            removed: None,
        },
        |io| io.out_line(&format!("Revoked {borrower}'s grant from {lender}.")),
    );
    Ok(())
}

fn cmd_remove(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let yes = parsed.flag("yes");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;

    if !identity_exists(&RealConfigFs, &ctx.paths, name)? {
        return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
    }
    confirm_removal(
        ctx,
        yes,
        &format!("identity \"{name}\", its directory, and its stored login state"),
    )?;

    let lock_tok = next_token();
    let farm_fs = RealFarmFs::new();
    let lock_ports = real_identity_names_lock_ports(&farm_fs, &lock_tok);
    let removed_id = with_identity_names_lock(&ctx.paths, &lock_ports, || {
        guard_identity_remove_name(&RealConfigFs, &ctx.paths, name)?;
        let id = require_stored_identity_id(&RealConfigFs, &ctx.paths, name)?;
        let live_pids = live_launches_on(
            &RealFarmFs::new(),
            &ctx.paths.launches_dir,
            &id,
            &real_is_process_running,
        );
        let removed = remove_identity(
            &RealConfigFs,
            &ctx.paths,
            name,
            &live_pids,
            None,
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        Ok::<_, CliError>(removed)
    })
    .map_err(|lock_err| CliError::Failure(lock_err.to_string()))??;

    #[cfg(target_os = "macos")]
    {
        use agent_shim_core::credentials::cache::KEYCHAIN_CACHE_SERVICE;
        use agent_shim_core::stores::identities::identity_cache_key;
        use agent_shim_host::keychain::{RealSecurityRunner, delete_generic_password};
        let owner = identity_cache_key(&removed_id);
        let _ = delete_generic_password(&RealSecurityRunner, KEYCHAIN_CACHE_SERVICE, Some(&owner));
    }
    let _ = removed_id;

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "identity",
            name: name.to_owned(),
            value: None,
            removed: None,
        },
        |io| io.out_line(&format!("Removed identity \"{name}\".")),
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Real IdentityRenamePorts adapters (`src/realIdentityRename.ts`)
// ---------------------------------------------------------------------------

struct RealRenameLockPorts;

impl LockPorts for RealRenameLockPorts {
    fn now_ms(&self) -> u64 {
        let t = now_epoch_ms();
        if t.is_finite() && t >= 0.0 {
            t as u64
        } else {
            0
        }
    }

    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn is_running(&self, pid: u32) -> bool {
        real_is_process_running(pid)
    }

    fn sleep_ms(&self, ms: u64) {
        sleep_sync_u64(ms);
    }
}

struct RealKeychainRenamePort;

impl KeychainRenamePort for RealKeychainRenamePort {
    fn plan_login(
        &self,
        from_dir: &str,
        to_dir: &str,
        resuming: bool,
    ) -> Result<Option<KeychainLoginPlan>, IdentityRenameError> {
        #[cfg(target_os = "macos")]
        {
            use agent_shim_host::keychain::{RealSecurityRunner, plan_keychain_login};
            match plan_keychain_login(&RealSecurityRunner, from_dir, to_dir, resuming) {
                Ok(None) => Ok(None),
                Ok(Some(plan)) => Ok(Some(KeychainLoginPlan {
                    from_service: plan.from_service,
                    to_service: plan.to_service,
                    account: plan.account,
                    already_copied: plan.already_copied,
                })),
                Err(err) => Err(IdentityRenameError::Keychain(err.message)),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (from_dir, to_dir, resuming);
            Ok(None)
        }
    }

    fn read_login(&self, plan: &KeychainLoginPlan) -> Result<Vec<u8>, IdentityRenameError> {
        #[cfg(target_os = "macos")]
        {
            use agent_shim_host::keychain::{RealSecurityRunner, read_generic_password};
            read_generic_password(&RealSecurityRunner, &plan.from_service, Some(&plan.account))
                .map(|opt| opt.unwrap_or_default())
                .map_err(|err| IdentityRenameError::Keychain(err.message))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = plan;
            Ok(Vec::new())
        }
    }

    fn write_login(
        &self,
        plan: &KeychainLoginPlan,
        bytes: &[u8],
    ) -> Result<(), IdentityRenameError> {
        #[cfg(target_os = "macos")]
        {
            use agent_shim_host::keychain::{RealSecurityRunner, write_generic_password};
            write_generic_password(&RealSecurityRunner, &plan.to_service, &plan.account, bytes)
                .map_err(|err| IdentityRenameError::Keychain(err.message))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (plan, bytes);
            Ok(())
        }
    }

    fn has_item(&self, config_dir: &str) -> bool {
        #[cfg(target_os = "macos")]
        {
            use agent_shim_host::keychain::{RealSecurityRunner, has_claude_code_login};
            has_claude_code_login(&RealSecurityRunner, config_dir)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = config_dir;
            false
        }
    }

    fn delete_login(&self, service: &str, account: &str) -> Result<(), IdentityRenameError> {
        #[cfg(target_os = "macos")]
        {
            use agent_shim_host::keychain::{RealSecurityRunner, delete_generic_password};
            delete_generic_password(&RealSecurityRunner, service, Some(account))
                .map_err(|err| IdentityRenameError::Keychain(err.message))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (service, account);
            Ok(())
        }
    }

    fn has_cache_entry(&self, owner: &str) -> bool {
        #[cfg(target_os = "macos")]
        {
            use agent_shim_core::credentials::cache::KEYCHAIN_CACHE_SERVICE;
            use agent_shim_host::keychain::{RealSecurityRunner, read_generic_password};
            read_generic_password(&RealSecurityRunner, KEYCHAIN_CACHE_SERVICE, Some(owner))
                .ok()
                .flatten()
                .is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = owner;
            false
        }
    }
}

struct RealCredentialCacheRenamePort<'a> {
    paths: &'a LayoutPaths,
}

impl RealCredentialCacheRenamePort<'_> {
    fn file_path(&self, owner: &str) -> std::path::PathBuf {
        Path::new(&self.paths.root)
            .join("credential-cache")
            .join(cache_file_name_for(owner))
    }
}

impl CredentialCacheRenamePort for RealCredentialCacheRenamePort<'_> {
    fn read(
        &self,
        store: RenameCacheStore,
        owner: &str,
    ) -> Result<Option<CachedCredentialEntry>, String> {
        match store {
            RenameCacheStore::File => {
                let Some(raw) = RealConfigFs
                    .read_utf8(&self.file_path(owner))
                    .map_err(|e| e.to_string())?
                else {
                    return Ok(None);
                };
                let parsed: Option<Value> = serde_json::from_str(&raw).ok();
                let recorded_owner = parsed
                    .as_ref()
                    .and_then(|v| v.get("owner"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(ref rec) = recorded_owner
                    && rec != owner
                {
                    return Ok(None);
                }
                Ok(Some(CachedCredentialEntry {
                    raw_json: raw,
                    owner: recorded_owner,
                }))
            }
            RenameCacheStore::Keychain => {
                #[cfg(target_os = "macos")]
                {
                    use agent_shim_core::credentials::cache::KEYCHAIN_CACHE_SERVICE;
                    use agent_shim_host::keychain::{RealSecurityRunner, read_generic_password};
                    let bytes = read_generic_password(
                        &RealSecurityRunner,
                        KEYCHAIN_CACHE_SERVICE,
                        Some(owner),
                    )
                    .map_err(|e| e.message)?;
                    let Some(raw_bytes) = bytes else {
                        return Ok(None);
                    };
                    let raw = String::from_utf8(raw_bytes).map_err(|e| e.to_string())?;
                    Ok(Some(CachedCredentialEntry {
                        raw_json: raw,
                        owner: None,
                    }))
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = owner;
                    Ok(None)
                }
            }
        }
    }

    fn write(
        &self,
        store: RenameCacheStore,
        owner: &str,
        entry: &CachedCredentialEntry,
    ) -> Result<(), String> {
        match store {
            RenameCacheStore::File => {
                let path = self.file_path(owner);
                if let Some(parent) = path.parent() {
                    RealConfigFs
                        .create_dir_private(parent)
                        .map_err(|e| e.to_string())?;
                }
                RealConfigFs
                    .write_private(&path, &entry.raw_json, false)
                    .map_err(|e| e.to_string())
            }
            RenameCacheStore::Keychain => {
                #[cfg(target_os = "macos")]
                {
                    use agent_shim_core::credentials::cache::KEYCHAIN_CACHE_SERVICE;
                    use agent_shim_host::keychain::{RealSecurityRunner, write_generic_password};
                    write_generic_password(
                        &RealSecurityRunner,
                        KEYCHAIN_CACHE_SERVICE,
                        owner,
                        entry.raw_json.as_bytes(),
                    )
                    .map_err(|e| e.message)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = (owner, entry);
                    Ok(())
                }
            }
        }
    }

    fn delete(&self, store: RenameCacheStore, owner: &str) -> Result<(), String> {
        let port = RealCredentialCachePort::new(self.paths.clone());
        use agent_shim_core::credentials::cache::CredentialCachePort as _;
        match store {
            RenameCacheStore::File => port.remove(CoreCacheStore::File, owner),
            RenameCacheStore::Keychain => port.remove(CoreCacheStore::Keychain, owner),
        }
    }
}

/// The process table of this machine.
#[cfg(target_os = "linux")]
struct RealProcessTable;

#[cfg(target_os = "linux")]
impl ProcessTable for RealProcessTable {
    fn list(&self, directory: &str) -> Result<Vec<String>, String> {
        std::fs::read_dir(directory)
            .and_then(|entries| {
                entries
                    .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                    .collect()
            })
            .map_err(|error| format!("Could not read the process table: {error}."))
    }

    fn read(&self, file: &str) -> ProcRead {
        match std::fs::read(file) {
            Ok(bytes) => ProcRead::Text(String::from_utf8_lossy(&bytes).into_owned()),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                ProcRead::Unreadable
            }
            Err(_) => ProcRead::Absent,
        }
    }
}

struct RealSessionProbe<'a> {
    paths: &'a LayoutPaths,
}

impl SessionProbePort for RealSessionProbe<'_> {
    #[cfg(target_os = "linux")]
    fn sessions_on(&self, directory: &str) -> Result<Vec<SessionProcess>, String> {
        sessions_in_proc(
            &RealProcessTable,
            directory,
            pid(),
            agent_shim_os::current_uid(),
            &realpath_lossy,
        )
    }

    #[cfg(target_os = "macos")]
    fn sessions_on(&self, directory: &str) -> Result<Vec<SessionProcess>, String> {
        let unreadable = |why: &str| {
            format!(
                "Could not read the process table to see whether a session is running (ps exited {why})."
            )
        };
        let output = std::process::Command::new("ps")
            .args(["-E", "-ww", "-U"])
            .arg(agent_shim_os::current_uid().to_string())
            .args(["-o", "pid=,ppid=,command="])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|_| unreadable("without a status"))?;
        if !output.status.success() {
            return Err(unreadable(&output.status.code().map_or_else(
                || "without a status".to_owned(),
                |code| code.to_string(),
            )));
        }
        Ok(sessions_in_listing(
            &String::from_utf8_lossy(&output.stdout),
            directory,
            pid(),
            &realpath_lossy,
        ))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn sessions_on(&self, _: &str) -> Result<Vec<SessionProcess>, String> {
        Err(format!(
            "Cannot tell whether a session is running on {}, where a process's environment cannot be read, so an identity cannot be renamed here.",
            if cfg!(windows) {
                "win32"
            } else {
                std::env::consts::OS
            }
        ))
    }

    fn live_launches_on(&self, identity: &str) -> Vec<SessionProcess> {
        live_launches_on(
            &RealFarmFs::new(),
            &self.paths.launches_dir,
            identity,
            &real_is_process_running,
        )
        .into_iter()
        .map(|pid| SessionProcess {
            pid,
            program: "agent-shim".to_owned(),
        })
        .collect()
    }
}

struct RealUsageLogPort<'a> {
    paths: &'a LayoutPaths,
}

impl UsageLogPort for RealUsageLogPort<'_> {
    fn logged_identity_ids(&self) -> BTreeSet<String> {
        collect_logged_ids(self.paths)
    }

    fn has_recent_anthropic_usage(&self, identity_id: &str, since_ms: u64) -> bool {
        let log = read_usage_log(
            &RealConfigFs,
            Path::new(&self.paths.usage_log_dir),
            Some(since_ms as f64),
        );
        log.records
            .iter()
            .any(|r| r.identity.as_deref() == Some(identity_id) && r.provider == "anthropic")
    }
}

fn realpath_lossy(raw: &str) -> String {
    std::fs::canonicalize(raw).map_or_else(|_| raw.to_owned(), |p| p.to_string_lossy().into_owned())
}

fn cmd_rename(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let paths = ctx.paths.clone();
    rename_with_sessions(parsed, ctx, &RealSessionProbe { paths: &paths })
}

/// Executes `agent-shim identity rename`, asking `sessions` what is running on the identity before its directory moves.
///
/// # Errors
///
/// As [`handle_identity`].
pub fn rename_with_sessions(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    sessions: &dyn SessionProbePort,
) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let move_dir = parsed.flag("move");
    let by_id = parsed.flag("id");
    let dry_run = parsed.flag("dryRun");
    let discard_journal = parsed.flag("discardJournal");
    let from = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <old>.".to_owned()))?;
    let to = parsed
        .args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <new>.".to_owned()))?;

    if move_dir && by_id {
        return Err(CliError::Usage(
            "--id only applies when renaming in place (without --move).".to_owned(),
        ));
    }
    if discard_journal && (dry_run || by_id) {
        return Err(CliError::Usage(
            "--discard-journal cannot be combined with --dry-run or --id.".to_owned(),
        ));
    }

    let home = resolve_home_dir(&ctx.env);
    let cache_port = RealCredentialCacheRenamePort { paths: &ctx.paths };
    let usage_log = RealUsageLogPort { paths: &ctx.paths };
    let token_seed = next_token();
    let is_macos = cfg!(target_os = "macos");

    let ports = IdentityRenamePorts {
        fs: &RealConfigFs,
        lock: &RealRenameLockPorts,
        lock_options: LockOptions::default(),
        keychain: &RealKeychainRenamePort,
        credential_cache: &cache_port,
        cache_platform_default: if is_macos {
            RenameCacheStore::Keychain
        } else {
            RenameCacheStore::File
        },
        is_macos,
        home: &home,
        realpath: &realpath_lossy,
        sessions,
        usage_log: &usage_log,
        interrupt: &NoopInterruptPort,
        is_time_zone: &is_time_zone,
        parse_url: &agent_shim_host::parse_url,
        token_seed: &token_seed,
    };

    if discard_journal {
        let discarded = discard_rename_journal(&ctx.paths, from, to, &ports)?;
        report_mutation(
            &mut ctx.io,
            json_out,
            &MutationReport {
                action: MutationAction::Removed,
                kind: "identity-rename-journal",
                name: format!("{} -> {}", discarded.from, discarded.to),
                value: Some(json!({
                    "from": discarded.from,
                    "to": discarded.to,
                })),
                removed: None,
            },
            |io| {
                io.out_line(&format!(
                    "Discarded unfinished rename journal for \"{}\" -> \"{}\".",
                    discarded.from, discarded.to
                ));
            },
        );
        return Ok(());
    }

    let report = match (move_dir, dry_run) {
        (true, true) => describe_identity_move(&ctx.paths, from, to, &ports)?,
        (true, false) => move_identity(&ctx.paths, from, to, &ports)?,
        (false, true) => {
            describe_identity_rename(&ctx.paths, from, to, &ports, RenameOptions { by_id })?
        }
        (false, false) => rename_identity(&ctx.paths, from, to, &ports, RenameOptions { by_id })?,
    };

    let action = if report.dry_run {
        MutationAction::Planned
    } else {
        MutationAction::Renamed
    };
    let report_json = json!({
        "from": report.from,
        "to": report.to,
        "dryRun": report.dry_run,
        "shared": report.shared,
        "steps": report.steps,
        "warnings": report.warnings,
    });

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action,
            kind: "identity",
            name: report.to.clone(),
            value: Some(report_json),
            removed: None,
        },
        |io| {
            let verb = if report.dry_run {
                "Would rename"
            } else {
                "Renamed"
            };
            io.out_line(&format!("{verb} \"{}\" -> \"{}\".", report.from, report.to));
            for step in &report.steps {
                io.out_line(&format!("  - {step}"));
            }
            for warn in &report.warnings {
                io.err_line(&format!("Warning: {warn}"));
            }
        },
    );
    Ok(())
}

fn select_identity_named(
    name: &str,
    json_out: bool,
    ctx: &mut CliContext<'_>,
) -> Result<(), CliError> {
    if !name.starts_with("pool:") && !identity_exists(&RealConfigFs, &ctx.paths, name)? {
        if ctx.is_interactive && !json_out {
            let confirmed = run_identity_wizard(
                ctx.prompts,
                &RealConfigFs,
                &ctx.paths,
                name,
                &RealKeychainLoginCheck,
                true,
            )?;
            if !confirmed {
                return Err(CliError::PromptCancelled);
            }
            return Ok(());
        }
        return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
    }

    use_identity(
        &RealConfigFs,
        &ctx.paths,
        name,
        &is_time_zone,
        pid(),
        &next_token(),
    )?;
    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Selected,
            kind: "identity",
            name: name.to_owned(),
            value: None,
            removed: None,
        },
        |io| io.out_line(&format!("Active identity is now \"{name}\".")),
    );
    Ok(())
}

fn cmd_use(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    select_identity_named(name, json_out, ctx)
}

fn cmd_resync(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let config_profile = parsed.str_opt("configProfile").map(str::to_owned);
    if let Some(ref prof) = config_profile {
        require_profile_exists(&RealConfigFs, &ctx.paths, prof)?;
    }

    let id = require_stored_identity_id(&RealConfigFs, &ctx.paths, name)?;
    let home = resolve_home_dir(&ctx.env);
    let cwd_str = ctx.cwd.to_string_lossy().into_owned();
    let claude_home = resolve_claude_home(&ctx.env, &home);
    let git = resolve_git_branch(&RealRunPort, &cwd_str);
    let (classification_defaults, classification_overlay) =
        load_classification(&RealConfigFs, &ctx.paths);
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
        fs: &RealConfigFs,
        paths: &ctx.paths,
        home: &home,
        cwd: &cwd_str,
        is_time_zone: &is_time_zone,
        is_readable: &is_readable,
        base_config_profile: config_profile.clone(),
        cli_override: None,
    })?;
    let load_profile = |cand: &str| -> Option<ProfileSource> {
        load_profile_source(&RealConfigFs, &ctx.paths, cand)
            .ok()
            .flatten()
    };
    let cascade_input = loaded.as_cascade_input(&load_profile);

    let tok = next_token();
    let exists_check = || {
        identity_id_of(&RealConfigFs, &ctx.paths, name)
            .ok()
            .flatten()
            .is_some()
    };
    let res = resync_farm(&ResyncFarmParams {
        fs: &RealFarmFs::new(),
        identities_dir: &ctx.paths.identities_dir,
        identity: &id,
        config_profile: config_profile.as_deref(),
        claude_home: &claude_home,
        home: &home,
        cwd: &cwd_str,
        env: &ctx.env,
        branch: git.branch,
        branch_detached: git.detached,
        cascade: &cascade_input,
        classification: ClassificationPair {
            defaults: &classification_defaults,
            overlay: classification_overlay.as_ref(),
        },
        now: &now_epoch_ms,
        unique_suffix: &tok,
        identity_exists: Some(&exists_check),
        lock: FarmLockOptions {
            pid: pid(),
            token: &tok,
            is_running: &real_is_process_running,
            sleep: &sleep_sync_u64,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        },
    })
    .map_err(|err| CliError::Failure(err.to_string()))?;

    let links = res.manifest.links.clone();
    let value = json!({
        "identity": name,
        "id": id,
        "noOp": res.no_op,
        "farmRoot": res.farm_root,
        "links": links.iter().map(|l| json!({
            "rel": l.rel,
            "target": l.target,
        })).collect::<Vec<_>>(),
        "adopted": res.adopted,
        "retainedPrevious": res.retained_previous,
    });

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Resynced,
            kind: "identity",
            name: name.to_owned(),
            value: Some(value),
            removed: None,
        },
        |io| {
            let status = if res.no_op {
                "already up to date"
            } else {
                "resynced"
            };
            io.out_line(&format!("Farm for identity \"{name}\" {status}."));
            if !res.adopted.is_empty() {
                io.out_line(&format!("  Adopted: {}", res.adopted.join(", ")));
            }
            if let Some(ref retained) = res.retained_previous {
                io.out_line(&format!(
                    "  Conflicts retained in {retained}; run `agent-shim identity resolve-conflicts {name}`."
                ));
            }
            for diag in &res.diagnostics {
                io.err_line(&format!("Warning: {}", diag.message));
            }
        },
    );
    Ok(())
}

fn cmd_resolve_conflicts(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let id = require_stored_identity_id(&RealConfigFs, &ctx.paths, name)?;
    let (defaults, overlay) = load_classification(&RealConfigFs, &ctx.paths);

    let prompt_err: RefCell<Option<CliError>> = RefCell::new(None);
    let is_interactive = ctx.is_interactive;
    let prompts = &mut *ctx.prompts;

    let result = {
        let mut decide = |conflict: &FarmConflict| -> FarmConflictChoice {
            if prompt_err.borrow().is_some() {
                return FarmConflictChoice::Skip;
            }
            if !is_interactive {
                *prompt_err.borrow_mut() = Some(CliError::MissingInput {
                    option: "(interactive terminal)".to_owned(),
                    what: format!("Conflict resolution for \"{}\"", conflict.name),
                });
                return FarmConflictChoice::Skip;
            }
            let outcome = prompts.select(&agent_shim_host::tty_prompts::SelectParams {
                message: format!(
                    "Conflict on \"{}\" between {} and current farm {}:",
                    conflict.name, conflict.previous_root, conflict.farm_root
                ),
                options: vec![
                    PromptOption::new("keep-new", "Keep current farm's version"),
                    PromptOption::new("keep-old", "Keep superseded farm's version"),
                    PromptOption::new("skip", "Skip (leave superseded directory)"),
                ],
                initial_value: Some("keep-new".to_owned()),
            });
            match outcome {
                Ok(agent_shim_host::tty_prompts::PromptOutcome::Value(v)) => match v.as_str() {
                    "keep-new" => FarmConflictChoice::KeepNew,
                    "keep-old" => FarmConflictChoice::KeepOld,
                    _ => FarmConflictChoice::Skip,
                },
                Ok(agent_shim_host::tty_prompts::PromptOutcome::Cancelled) => {
                    *prompt_err.borrow_mut() = Some(CliError::PromptCancelled);
                    FarmConflictChoice::Skip
                }
                Err(e) => {
                    *prompt_err.borrow_mut() = Some(CliError::Failure(e.to_string()));
                    FarmConflictChoice::Skip
                }
            }
        };

        resolve_farm_conflicts(
            &ResolveFarmConflictsParams {
                fs: &RealFarmFs::new(),
                identities_dir: &ctx.paths.identities_dir,
                identity: &id,
                classification: Some(ClassificationPair {
                    defaults: &defaults,
                    overlay: overlay.as_ref(),
                }),
            },
            &mut decide,
        )
    };

    if let Some(err) = prompt_err.into_inner() {
        return Err(err);
    }

    if result.resolved.is_empty()
        && result.auto_resolved.is_empty()
        && result.removed.is_empty()
        && result.retained.is_empty()
    {
        ctx.io
            .out_line(&format!("No superseded farm conflicts for \"{name}\"."));
        return Ok(());
    }

    for entry in &result.resolved {
        let label = match entry.choice {
            FarmConflictChoice::KeepNew => "kept new",
            FarmConflictChoice::KeepOld => "kept old",
            FarmConflictChoice::Skip => "skipped",
        };
        ctx.io.out_line(&format!("  {}: {label}", entry.name));
    }
    if !result.removed.is_empty() {
        ctx.io.out_line(&format!(
            "Cleaned superseded directories: {}",
            result.removed.join(", ")
        ));
    }
    if !result.retained.is_empty() {
        ctx.io.out_line(&format!(
            "Retained superseded directories: {}",
            result.retained.join(", ")
        ));
    }
    Ok(())
}

/// Ensures `ConfigStoreError` import remains explicitly handled via [`CliError::from`].
#[allow(dead_code)]
fn _map_store_err(err: ConfigStoreError) -> CliError {
    CliError::from(err)
}
