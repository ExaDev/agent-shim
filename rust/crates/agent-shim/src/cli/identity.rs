//! CLI handlers for `agent-shim identity <add|list|show|set|grant|revoke|remove|rename|use|resync|resolve-conflicts>`
//! and the `@<name>` shortcut matching `src/identityManager.ts`, `src/identityResync.ts`, and `src/realIdentityRename.ts`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use agent_shim_core::check_report::without_injected;
use agent_shim_core::codex_core::identity::codex_categories;
use agent_shim_core::config_parse::is_valid_identity_label;
use agent_shim_core::config_store::ConfigFs;
use agent_shim_core::credentials::cache::{
    CacheMergeOutcome, CredentialCacheConfig, CredentialCacheStore as CoreCacheStore,
};
use agent_shim_core::credentials::{describe_credential, summarise_credential};
use agent_shim_core::identity_rename::locks::{LockOptions, LockPorts};
use agent_shim_core::identity_rename::{
    CachedCredentialEntry, CredentialCacheRenamePort, CredentialCacheStore as RenameCacheStore,
    IdentityRenameError, IdentityRenamePorts, KeychainLoginPlan, KeychainRenamePort,
    NoopInterruptPort, RenameOptions, SessionProbePort, SessionProcess, UsageLogPort,
    describe_identity_move, describe_identity_rename, discard_rename_journal,
    guard_identity_add_name, guard_identity_remove_name, guard_identity_remove_unfinished,
    move_identity, rename_identity,
};
#[cfg(target_os = "macos")]
use agent_shim_core::identity_sessions::sessions_in_listing;
#[cfg(target_os = "linux")]
use agent_shim_core::identity_sessions::{ProcRead, ProcessTable, sessions_in_proc};
use agent_shim_core::launcher_core::cli_override::{BuildCliOverrideParams, build_cli_override};
use agent_shim_core::launcher_core::farm::{
    ClassificationPair, FarmConflict, FarmConflictChoice, FarmLockOptions, RecoverFarmParams,
    ResolveFarmConflictsParams, ResyncFarmParams, recover_farm_warning, resolve_farm_conflicts,
    resync_farm,
};
use agent_shim_core::launcher_core::identity::{
    DecideConfigProfileParams, LoadCascadeSourcesParams, decide_config_profile,
    load_cascade_sources, load_profile_source,
};
use agent_shim_core::launcher_core::launch_records::live_launches_on;
use agent_shim_core::launcher_core::report::diagnostic_lines;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::extends::ProfileSource;
use agent_shim_core::stores::identities::{
    GrantSessions, IdentityCredentialChange, IdentityGrant, IdentityListing, REMOVED_STATE,
    add_identity, cache_file_name_for, describe_grant_features, gone_identity_label,
    grant_identity_login, grants_from_value, identity_directory, identity_exists,
    identity_id_exists, identity_id_of, identity_not_found, identity_records, list_identities,
    read_identity, remove_identity, require_identity_id, require_new_identity_name,
    revoke_identity_login, set_allow_ambient_credential, set_default_config_profile,
    set_identity_anchors, set_identity_credential, set_identity_label, set_identity_provider,
    set_tool_login, unreadable_identity_label, use_identity,
};
use agent_shim_core::stores::providers::{
    canonical_provider_name, provider_exists, read_provider_aliases,
};
use agent_shim_core::usage::store::{AccountFault, read_account_metadata_strict, read_usage_log};
use agent_shim_core::usage::windows::{
    AccountMetadata, IdentityAccountSummary, describe_account_holder, describe_account_plan,
    describe_identity_account, group_by_login, login_key_of, summarise_identity_account,
};
use agent_shim_door::provider_route::parse_credential_block;
use agent_shim_door::real_port::real_is_process_running;
use agent_shim_host::anchor::{Anchor, format_anchor};
use agent_shim_host::tty_prompts::PromptOption;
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
    CredentialCacheOpts, IDENTITY_LABEL_RULE, anchor_to_json, cache_change, is_time_zone,
    parse_credential_source, parse_each, parse_grant_feature, parse_one_anchor, parse_session_id,
    parse_tool_login_assignment, parse_tool_login_surface,
};
use super::profile::ensure_profile_exists;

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

fn argument<'a>(parsed: &'a Parsed, at: usize, what: &str) -> Result<&'a str, CliError> {
    parsed
        .args
        .get(at)
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage(format!("Missing required argument <{what}>.")))
}

/// One identity as a write reports it (`src/identityWriteView.ts`): the fields of its `identity.json` that matter to a reader, with the credential block reduced to its target and the kind of each source.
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

/// Throws unless `name` can be given to a new identity as a person asks for one: no unfinished rename holds it, no identity has it, it has the shape a new identity is given, and the Keychain holds no login left for its directory that `keep_keychain_login` has not asked for.
fn require_addable(
    paths: &LayoutPaths,
    name: &str,
    keep_keychain_login: bool,
) -> Result<(), CliError> {
    guard_identity_add_name(&RealConfigFs, paths, name)?;
    if identity_exists(&RealConfigFs, paths, name)? {
        return Err(CliError::Failure(format!(
            "An identity named \"{name}\" already exists."
        )));
    }
    require_new_identity_name(name)?;
    if !keep_keychain_login {
        let prospective_dir = identity_directory(paths, name);
        RealKeychainLoginCheck
            .require_no_leftover_login(&prospective_dir.to_string_lossy(), name)?;
    }
    Ok(())
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let codex = parsed.str_opt("agent") == Some("codex");
    let keep_keychain_login = parsed.flag("keepKeychainLogin");
    let name = argument(parsed, 0, "name")?.to_owned();
    // Only a Codex identity is made without the checks first; every other is checked before any lock is taken, so a refusal leaves nothing behind.
    if !codex {
        require_addable(&ctx.paths, &name, keep_keychain_login)?;
    }

    let lock_tok = next_token();
    let farm_fs = RealFarmFs::new();
    let lock_ports = real_identity_names_lock_ports(&farm_fs, &lock_tok);
    let logged_ids = collect_logged_ids(&ctx.paths);
    let kc_probe = keychain_has_cache_fn();
    let kc_ref = kc_probe.as_deref();

    let (_, created) = with_identity_names_lock(&ctx.paths, &lock_ports, || {
        guard_identity_add_name(&RealConfigFs, &ctx.paths, &name)?;
        let added = add_identity(
            &RealConfigFs,
            &ctx.paths,
            &name,
            codex.then_some("codex"),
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

/// What reading an identity's stored login yielded: nothing stored, its account, or why it cannot be read.
enum AccountRead {
    Absent,
    Account(Box<AccountMetadata>),
    Problem(String),
}

/// Reads one identity's account metadata for a listing. An unreadable `.claude.json` is that identity's own problem, never an error: one bad profile must not hide every other identity.
fn read_account(paths: &LayoutPaths, id: &str) -> Result<AccountRead, CliError> {
    match read_account_metadata_strict(&RealConfigFs, Path::new(&paths.identities_dir), id) {
        Ok(None) => Ok(AccountRead::Absent),
        Ok(Some(account)) => Ok(AccountRead::Account(Box::new(account))),
        Err(err) => match err.fault {
            AccountFault::Content => Ok(AccountRead::Problem(err.to_string())),
            AccountFault::Unreadable => Ok(AccountRead::Problem(format!(
                "its .claude.json cannot be read ({})",
                err.detail
            ))),
            AccountFault::Transient => Err(CliError::Failure(err.detail)),
        },
    }
}

/// What names the identity stored under an id in a report of state filed by id: its name, `identities/<id> (unreadable)` for one whose name cannot be read, and `identities/<id> (gone)` for state left under an id no identity is stored under.
fn labeller(paths: &LayoutPaths) -> Box<dyn Fn(&str) -> String> {
    let records: BTreeMap<String, Option<String>> = identity_records(&RealConfigFs, paths)
        .into_iter()
        .map(|record| (record.id, record.name))
        .collect();
    Box::new(move |id| match records.get(id) {
        None => gone_identity_label(id),
        Some(name) => name
            .clone()
            .unwrap_or_else(|| unreadable_identity_label(id)),
    })
}

/// One listed identity with everything `identity list` and `identity show` print about it.
struct Row {
    entry: IdentityListing,
    /// The view `--json` prints, in the order its keys are written.
    view: Map<String, Value>,
    account: Option<IdentityAccountSummary>,
    account_problem: Option<String>,
    shares_login_with: Vec<String>,
    /// The grants with their borrowers named.
    grants: Vec<IdentityGrant>,
    /// Which lender serves each surface, by surface and the lender's current name.
    tool_logins: Vec<(String, String)>,
}

fn grant_json(grant: &IdentityGrant) -> Value {
    let mut out = Map::new();
    out.insert("to".to_owned(), Value::String(grant.to.clone()));
    out.insert("features".to_owned(), json!(grant.features));
    match &grant.sessions {
        None => {}
        Some(GrantSessions::All) => {
            out.insert("sessions".to_owned(), Value::String("all".to_owned()));
        }
        Some(GrantSessions::Sessions(ids)) => {
            out.insert("sessions".to_owned(), json!(ids));
        }
    }
    Value::Object(out)
}

/// Gathers every identity's row, reading each one's stored login and ordering the list so identities sharing a login sit together.
fn collect_rows(paths: &LayoutPaths, entries: &[IdentityListing]) -> Result<Vec<Row>, CliError> {
    let reads: Vec<AccountRead> = entries
        .iter()
        .map(|entry| read_account(paths, &entry.id))
        .collect::<Result<_, _>>()?;
    let keys: Vec<Option<String>> = reads
        .iter()
        .map(|read| match read {
            AccountRead::Account(account) => login_key_of(account),
            AccountRead::Absent | AccountRead::Problem(_) => None,
        })
        .collect();
    let name_of = labeller(paths);
    let mut reads: Vec<Option<AccountRead>> = reads.into_iter().map(Some).collect();
    group_by_login(&keys, |key| key.clone())
        .into_iter()
        .map(|index| {
            let entry = entries[index].clone();
            let sharing: Vec<String> = keys
                .iter()
                .enumerate()
                .filter(|(other, key)| {
                    *other != index && keys[index].is_some() && **key == keys[index]
                })
                .map(|(other, _)| entries[other].name.clone())
                .collect();
            let read = reads[index].take().unwrap_or(AccountRead::Absent);
            Ok(build_row(paths, entry, read, sharing, &name_of))
        })
        .collect()
}

fn build_row(
    paths: &LayoutPaths,
    entry: IdentityListing,
    read: AccountRead,
    shares_login_with: Vec<String>,
    name_of: &dyn Fn(&str) -> String,
) -> Row {
    let mut view = Map::new();
    view.insert("name".to_owned(), Value::String(entry.name.clone()));
    view.insert("active".to_owned(), Value::Bool(entry.is_active));
    view.insert("id".to_owned(), Value::String(entry.id.clone()));
    view.insert(
        "directory".to_owned(),
        Value::String(
            identity_directory(paths, &entry.id)
                .to_string_lossy()
                .into_owned(),
        ),
    );
    let mut grants = Vec::new();
    let mut tool_logins = Vec::new();
    match (&entry.identity, &entry.problem) {
        (Some(identity), _) => {
            for field in ["agent", "label", "defaultConfigProfile", "provider"] {
                if let Some(value) = identity.get(field) {
                    view.insert(field.to_owned(), value.clone());
                }
            }
            view.insert(
                "allowAmbientCredential".to_owned(),
                Value::Bool(
                    identity
                        .get("allowAmbientCredential")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
            );
            if let Some(block) = identity.get("credential").and_then(parse_credential_block) {
                view.insert(
                    "credential".to_owned(),
                    summarise_credential(&block).to_json(),
                );
            }
            if let Some(anchors) = identity.get("anchors") {
                view.insert("anchors".to_owned(), anchors.clone());
            }
            grants = grants_from_value(identity)
                .into_iter()
                .map(|grant| IdentityGrant {
                    to: name_of(&grant.to),
                    ..grant
                })
                .collect();
            if identity.get("grants").is_some() {
                view.insert(
                    "grants".to_owned(),
                    Value::Array(grants.iter().map(grant_json).collect()),
                );
            }
            if let Some(logins) = identity.get("toolLogins").and_then(Value::as_object) {
                tool_logins = logins
                    .iter()
                    .filter_map(|(surface, lender)| {
                        Some((surface.clone(), name_of(lender.as_str()?)))
                    })
                    .collect();
                view.insert(
                    "toolLogins".to_owned(),
                    Value::Object(
                        tool_logins
                            .iter()
                            .map(|(surface, lender)| (surface.clone(), json!(lender)))
                            .collect(),
                    ),
                );
            }
        }
        (None, problem) => {
            view.insert(
                "problem".to_owned(),
                Value::String(problem.clone().unwrap_or_default()),
            );
            if entry.displaced {
                view.insert("displaced".to_owned(), Value::Bool(true));
            }
        }
    }
    let (account, account_problem) = match read {
        AccountRead::Absent => (None, None),
        AccountRead::Account(account) => (summarise_identity_account(&account), None),
        AccountRead::Problem(problem) => (None, Some(problem)),
    };
    if let Some(account) = &account {
        view.insert("account".to_owned(), account.to_json());
    }
    if let Some(problem) = &account_problem {
        view.insert("accountProblem".to_owned(), json!(problem));
    }
    if !shares_login_with.is_empty() {
        view.insert("sharesLoginWith".to_owned(), json!(shares_login_with));
    }
    Row {
        entry,
        view,
        account,
        account_problem,
        shares_login_with,
        grants,
        tool_logins,
    }
}

/// Renders one identity as the single line `identity list` prints for it, its account details last. `shared` says another listed identity claims the same name.
fn format_identity_line(row: &Row, shared: bool) -> String {
    let entry = &row.entry;
    let marker = if entry.is_active { "* " } else { "  " };
    let named = if entry.id == entry.name && !shared {
        entry.name.clone()
    } else {
        format!("{} (id: {})", entry.name, entry.id)
    };
    let account = row.account.as_ref().map_or_else(String::new, |account| {
        format!("  {}", describe_identity_account(account))
    });
    let account_problem = row
        .account_problem
        .as_ref()
        .map_or_else(String::new, |problem| {
            format!("  [account unreadable: {problem}]")
        });
    let Some(identity) = &entry.identity else {
        let kind = if entry.displaced {
            "displaced"
        } else {
            "unreadable"
        };
        return format!(
            "{marker}{named} [{kind}: {}]{account}{account_problem}",
            entry.problem.as_deref().unwrap_or_default()
        );
    };
    let text = |field: &str| identity.get(field).and_then(Value::as_str);
    let label = text("label").map_or_else(String::new, |label| format!(" (label: {label})"));
    let default_profile = text("defaultConfigProfile").map_or_else(String::new, |profile| {
        format!(" (default profile: {profile})")
    });
    let provider =
        text("provider").map_or_else(String::new, |provider| format!(" (provider: {provider})"));
    let ambient = if identity
        .get("allowAmbientCredential")
        .and_then(Value::as_bool)
        == Some(true)
    {
        " [allows ambient credential]"
    } else {
        ""
    };
    let credential = identity
        .get("credential")
        .and_then(parse_credential_block)
        .map_or_else(String::new, |block| {
            format!(" [credential {}]", describe_credential(&block))
        });
    let grants: String = row
        .grants
        .iter()
        .map(|grant| {
            format!(
                " [lends to {}: {}]",
                grant.to,
                describe_grant_features(grant)
            )
        })
        .collect();
    let tool_logins: String = row
        .tool_logins
        .iter()
        .map(|(surface, lender)| format!(" [{surface} from {lender}]"))
        .collect();
    let codex = if text("agent") == Some("codex") {
        " [codex]"
    } else {
        ""
    };
    format!(
        "{marker}{named}{codex}{label}{default_profile}{provider}{ambient}{credential}{grants}{tool_logins}{account}{account_problem}"
    )
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let entries = list_identities(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let rows = collect_rows(&ctx.paths, &entries)?;

    if json_out {
        let items: Vec<Value> = rows
            .iter()
            .map(|row| Value::Object(row.view.clone()))
            .collect();
        print_json(&mut ctx.io, &Value::Array(items));
        return Ok(());
    }

    if rows.is_empty() {
        ctx.io
            .out_line("No identities yet. Run `agent-shim identity add <name>` to create one.");
        return Ok(());
    }

    for row in &rows {
        let shared = entries
            .iter()
            .any(|other| other.id != row.entry.id && other.name == row.entry.name);
        ctx.io.out_line(&format_identity_line(row, shared));
    }
    let kinds: Vec<&str> = [
        entries
            .iter()
            .any(|entry| entry.problem.is_some() && !entry.displaced)
            .then_some("unreadable"),
        entries
            .iter()
            .any(|entry| entry.displaced)
            .then_some("displaced"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !kinds.is_empty() {
        ctx.io.out_line(&format!(
            "\nRun `agent-shim doctor` for the full detail on every {} entry.",
            kinds.join(" or ")
        ));
    }
    Ok(())
}

fn anchors_of(value: &Value) -> Vec<Anchor> {
    value
        .as_array()
        .map(|anchors| {
            anchors
                .iter()
                .filter_map(|anchor| {
                    Some(Anchor {
                        days: anchor
                            .get("days")?
                            .as_array()?
                            .iter()
                            .filter_map(|day| day.as_str().map(str::to_owned))
                            .collect(),
                        time: anchor.get("time")?.as_str()?.to_owned(),
                        time_zone: anchor
                            .get("timeZone")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn cmd_show(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = argument(parsed, 0, "name")?;

    let id = require_identity_id(&RealConfigFs, &ctx.paths, name)?;
    let entries = list_identities(&RealConfigFs, &ctx.paths, &is_time_zone)?;
    let rows = collect_rows(&ctx.paths, &entries)?;
    let Some(row) = rows.iter().find(|candidate| candidate.entry.id == id) else {
        return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
    };

    if json_out {
        print_json(&mut ctx.io, &Value::Object(row.view.clone()));
        return Ok(());
    }

    let entry = &row.entry;
    let io = &mut ctx.io;
    io.out_line(&format!(
        "Identity: {}{}",
        entry.name,
        if entry.is_active { " (active)" } else { "" }
    ));
    io.out_line(&format!(
        "Directory: {}",
        identity_directory(&ctx.paths, &entry.id).display()
    ));
    if let Some(account) = &row.account {
        if let Some(holder) = describe_account_holder(account) {
            io.out_line(&format!("Account: {holder}"));
        }
        if let Some(role) = &account.organization_role {
            io.out_line(&format!("Role: {role}"));
        }
        if let Some(plan) = describe_account_plan(
            account.billing_type.as_deref(),
            account.seat_tier.as_deref(),
        ) {
            io.out_line(&format!("Plan: {plan}"));
        }
    }
    if let Some(problem) = &row.account_problem {
        io.out_line(&format!("Account unreadable: {problem}"));
    }
    if !row.shares_login_with.is_empty() {
        io.out_line(&format!(
            "Shares login with: {}",
            row.shares_login_with.join(", ")
        ));
    }
    let Some(identity) = &entry.identity else {
        io.out_line(&format!(
            "{}: {}",
            if entry.displaced {
                "Displaced"
            } else {
                "Unreadable"
            },
            entry.problem.as_deref().unwrap_or_default()
        ));
        return Ok(());
    };
    let text = |field: &str| identity.get(field).and_then(Value::as_str);
    io.out_line(&format!("Label: {}", text("label").unwrap_or("(none)")));
    io.out_line(&format!(
        "Default configuration profile: {}",
        text("defaultConfigProfile").unwrap_or("(none)")
    ));
    io.out_line(&format!(
        "Provider: {}",
        text("provider").unwrap_or("(none)")
    ));
    io.out_line(&format!("Agent: {}", text("agent").unwrap_or("claude")));
    io.out_line(&format!(
        "Allows ambient credential: {}",
        if identity
            .get("allowAmbientCredential")
            .and_then(Value::as_bool)
            == Some(true)
        {
            "yes"
        } else {
            "no"
        }
    ));
    io.out_line(&format!(
        "Credential: {}",
        identity
            .get("credential")
            .and_then(parse_credential_block)
            .map_or_else(
                || "(none; uses its stored login)".to_owned(),
                |block| describe_credential(&block)
            )
    ));
    io.out_line(&format!(
        "Anchors: {}",
        identity.get("anchors").map_or_else(
            || "(none)".to_owned(),
            |anchors| anchors_of(anchors)
                .iter()
                .map(format_anchor)
                .collect::<Vec<_>>()
                .join(" ")
        )
    ));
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

/// Throws unless `name` is a provider or the recorded former name of one, the two names a launch resolves.
fn require_provider_exists(paths: &LayoutPaths, name: &str) -> Result<(), CliError> {
    let canonical = canonical_provider_name(
        name,
        &|candidate| provider_exists(&RealConfigFs, paths, candidate).unwrap_or(false),
        &|| read_provider_aliases(&RealConfigFs, paths).unwrap_or_default(),
    );
    if provider_exists(&RealConfigFs, paths, &canonical)? {
        Ok(())
    } else {
        Err(CliError::Failure(format!(
            "No provider named \"{name}\". Run `agent-shim provider add {name}` first."
        )))
    }
}

fn credential_cache_options(parsed: &Parsed) -> CredentialCacheOpts {
    CredentialCacheOpts {
        ttl: parsed.str_opt("credentialCacheTtl").map(str::to_owned),
        store: parsed.str_opt("credentialCacheStore").map(str::to_owned),
        enabled: parsed.tri_bool("credentialCache"),
    }
}

/// The text a change to an identity's credential is reported with.
fn credential_message(name: &str, updated: &Value) -> Option<String> {
    let block = updated.get("credential").and_then(parse_credential_block)?;
    Some(format!(
        "Identity \"{name}\" now authenticates with credential {}.",
        describe_credential(&block)
    ))
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = argument(parsed, 0, "name")?;

    // Commander runs each option's collector while it reads the command line, before the command's action. One that follows its own negation is handed the negation's `false` as the values so far, and cannot spread it.
    for attribute in ["credential", "anchor"] {
        if parsed.collected_over_negation(attribute) {
            return Err(CliError::Failure("previous is not iterable".to_owned()));
        }
    }
    let credential_cleared = parsed.is_negated("credential");
    let credential_sources = parse_each(
        "--credential <source>",
        parsed.str_list("credential").unwrap_or(&[]),
        parse_credential_source,
    )?;
    let anchors_change = match parsed.opt_list_or_negated("anchor") {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => {
            let anchors = parse_each("--anchor <spec>", raw, parse_one_anchor)?;
            Some(Some(anchors.iter().map(anchor_to_json).collect::<Vec<_>>()))
        }
    };
    let tool_logins = parse_each(
        "--tool-login <surface>=<lender>",
        parsed.str_list("toolLogin").unwrap_or(&[]),
        parse_tool_login_assignment,
    )?;
    let clear_surfaces = parse_each(
        "--clear-tool-login <surface>",
        parsed.str_list("clearToolLogin").unwrap_or(&[]),
        parse_tool_login_surface,
    )?;

    if !parsed.has_any_explicit_except(&["json"]) {
        return Err(CliError::Usage(
            "Nothing to change: pass --label, --no-label, --default-profile, --no-default-profile, --provider, --no-provider, --allow-ambient-credential, --no-allow-ambient-credential, --credential, --no-credential, --credential-target, --anchor, --no-anchor, --tool-login, --clear-tool-login or a --credential-cache option."
                .to_owned(),
        ));
    }

    if !identity_exists(&RealConfigFs, &ctx.paths, name)? {
        return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
    }

    let label = parsed
        .opt_str_or_negated("label")
        .map(|o| o.map(str::to_owned));
    if let Some(Some(ref lbl)) = label
        && !is_valid_identity_label(lbl)
    {
        return Err(CliError::Usage(format!(
            "Identity label {} {IDENTITY_LABEL_RULE}.",
            Value::String(lbl.clone())
        )));
    }
    let provider = parsed
        .opt_str_or_negated("provider")
        .map(|o| o.map(str::to_owned));
    if let Some(Some(ref prov)) = provider {
        require_provider_exists(&ctx.paths, prov)?;
    }
    let default_profile = parsed
        .opt_str_or_negated("defaultProfile")
        .map(|o| o.map(str::to_owned));
    let allow_ambient = parsed.tri_bool("allowAmbientCredential");
    let credential_target = parsed.str_opt("credentialTarget").map(str::to_owned);
    let cache_options = credential_cache_options(parsed);

    let mut messages: Vec<String> = Vec::new();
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
        messages.push(lbl.map_or_else(
            || format!("Identity \"{name}\" no longer has a label."),
            |text| {
                format!(
                    "Identity \"{name}\" is now labelled {}.",
                    Value::String(text)
                )
            },
        ));
    }
    if let Some(prof) = default_profile {
        if let Some(profile_name) = &prof {
            ensure_profile_exists(ctx, profile_name)?;
        }
        set_default_config_profile(
            &RealConfigFs,
            &ctx.paths,
            name,
            prof.as_deref(),
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        messages.push(prof.map_or_else(
            || format!("Identity \"{name}\" no longer has a default configuration profile."),
            |profile_name| {
                format!(
                    "Identity \"{name}\" now defaults to configuration profile \"{profile_name}\"."
                )
            },
        ));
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
        messages.push(prov.map_or_else(
            || format!("Identity \"{name}\" no longer has a provider."),
            |provider_name| {
                format!(
                    "Identity \"{name}\" now runs on provider \"{provider_name}\" unless something more specific selects one."
                )
            },
        ));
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
        messages.push(format!(
            "Identity \"{name}\" {} an ambient credential.",
            if allow {
                "now allows"
            } else {
                "no longer allows"
            }
        ));
    }
    if credential_cleared {
        set_identity_credential(
            &RealConfigFs,
            &ctx.paths,
            name,
            &IdentityCredentialChange::Clear,
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        messages.push(format!(
            "Identity \"{name}\" no longer has a credential and uses its stored login."
        ));
    } else if !credential_sources.is_empty()
        || credential_target.is_some()
        || !matches!(
            cache_change(&cache_options, None)?,
            CacheMergeOutcome::Unchanged
        )
    {
        let existing = read_identity(&RealConfigFs, &ctx.paths, name, &is_time_zone)?
            .as_ref()
            .and_then(existing_cache_config);
        let cache = match cache_change(&cache_options, existing.as_ref())? {
            CacheMergeOutcome::Unchanged => None,
            CacheMergeOutcome::Remove => Some(None),
            CacheMergeOutcome::Set(cfg) => Some(Some(cfg.to_json())),
        };
        let updated = set_identity_credential(
            &RealConfigFs,
            &ctx.paths,
            name,
            &IdentityCredentialChange::Update {
                sources: (!credential_sources.is_empty()).then_some(credential_sources),
                target: credential_target,
                cache,
            },
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        messages.extend(credential_message(name, &updated));
    }
    if let Some(anchors) = anchors_change {
        let updated = set_identity_anchors(
            &RealConfigFs,
            &ctx.paths,
            name,
            anchors.as_deref(),
            &is_time_zone,
            pid(),
            &next_token(),
        )?;
        messages.push(match updated.get("anchors") {
            None => format!("Identity \"{name}\" no longer has anchors."),
            Some(stored) => format!(
                "Identity \"{name}\" now has anchors {}.",
                anchors_of(stored)
                    .iter()
                    .map(format_anchor)
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        });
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
        messages.push(format!(
            "Identity \"{name}\" serves \"{surface}\" from its own login again."
        ));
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
        messages.push(format!(
            "Identity \"{name}\" now serves \"{surface}\" from \"{lender}\"'s login."
        ));
    }

    let Some(updated) = read_identity(&RealConfigFs, &ctx.paths, name, &is_time_zone)? else {
        return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
    };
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
        |io| {
            for message in &messages {
                io.out_line(message);
            }
        },
    );
    Ok(())
}

fn cmd_grant(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let lender = argument(parsed, 0, "lender")?;
    let borrower = parsed
        .str_opt("to")
        .ok_or_else(|| CliError::Usage("Missing required option --to <borrower>.".to_owned()))?;
    let features = parse_each(
        "--feature <feature>",
        parsed.str_list("feature").unwrap_or(&[]),
        parse_grant_feature,
    )?;
    let session_ids = parse_each(
        "--session <id>",
        parsed.str_list("session").unwrap_or(&[]),
        parse_session_id,
    )?;
    let sessions_given = parsed.str_list("session").is_some();
    let all_sessions = parsed.flag("allSessions");
    if all_sessions && sessions_given {
        return Err(CliError::Usage(
            "Pass either --session or --all-sessions, not both.".to_owned(),
        ));
    }
    let sessions = if all_sessions {
        Some(GrantSessions::All)
    } else if sessions_given {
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
            let scope = match &sessions {
                None => String::new(),
                Some(GrantSessions::All) => " (every session)".to_owned(),
                Some(GrantSessions::Sessions(ids)) => format!(" ({})", ids.join(", ")),
            };
            io.out_line(&format!(
                "Identity \"{borrower}\" may now use the login of \"{lender}\" for {}{scope}.",
                features.join(", ")
            ));
        },
    );
    Ok(())
}

fn cmd_revoke(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let lender = argument(parsed, 0, "lender")?;
    let borrower = parsed
        .str_opt("to")
        .ok_or_else(|| CliError::Usage("Missing required option --to <borrower>.".to_owned()))?;

    let features = parsed
        .str_list("feature")
        .map(|raw| parse_each("--feature <feature>", raw, parse_grant_feature))
        .transpose()?;
    let sessions = parsed
        .str_list("session")
        .map(|raw| parse_each("--session <id>", raw, parse_session_id))
        .transpose()?;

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
        |io| {
            let stopped = match (&sessions, &features) {
                (Some(ids), _) => format!("remote-control for {}", ids.join(", ")),
                (None, None) => "anything".to_owned(),
                (None, Some(names)) => names.join(", "),
            };
            io.out_line(&format!(
                "Identity \"{borrower}\" may no longer use the login of \"{lender}\" for {stopped}."
            ));
        },
    );
    Ok(())
}

fn cmd_remove(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let yes = parsed.flag("yes");
    let name = argument(parsed, 0, "name")?;

    guard_identity_remove_unfinished(&RealConfigFs, &ctx.paths, name)?;
    let id = require_identity_id(&RealConfigFs, &ctx.paths, name)?;
    confirm_removal(
        ctx,
        yes,
        &format!(
            "identity \"{name}\", its directory {}, and {REMOVED_STATE}",
            identity_directory(&ctx.paths, &id).display()
        ),
    )?;

    let lock_tok = next_token();
    let farm_fs = RealFarmFs::new();
    let lock_ports = real_identity_names_lock_ports(&farm_fs, &lock_tok);
    let removed_id = with_identity_names_lock(&ctx.paths, &lock_ports, || {
        guard_identity_remove_name(&RealConfigFs, &ctx.paths, name)?;
        let id = require_identity_id(&RealConfigFs, &ctx.paths, name)?;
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
        // Listed in name order, as the TypeScript's directory reads give it, so both refuse on the same process first.
        std::fs::read_dir(directory)
            .and_then(|entries| {
                let mut names = entries
                    .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                    .collect::<std::io::Result<Vec<String>>>()?;
                names.sort();
                Ok(names)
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
    let from = argument(parsed, 0, "old")?;
    let to = argument(parsed, 1, "new")?;

    if !by_id && from.starts_with('-') {
        return Err(CliError::Usage(format!("unknown option '{from}'")));
    }
    if by_id && move_dir {
        return Err(CliError::Usage(
            "--id renames the name alone, and --move moves an identity whose directory has its name; give one or the other."
                .to_owned(),
        ));
    }
    if discard_journal {
        if !move_dir {
            return Err(CliError::Usage(
                "--discard-journal removes the record of an unfinished rename with --move, and is given with --move."
                    .to_owned(),
            ));
        }
        if dry_run {
            return Err(CliError::Usage(
                "--discard-journal removes a record and has no dry run; it changes no identity."
                    .to_owned(),
            ));
        }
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
                kind: "rename-journal",
                name: to.to_owned(),
                value: Some(json!({
                    "from": discarded.from,
                    "to": discarded.to,
                })),
                removed: None,
            },
            |io| {
                io.out_line(&format!(
                    "Discarded the record of the unfinished rename of \"{from}\" to \"{to}\"."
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

    let action = if dry_run {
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
            name: to.to_owned(),
            value: Some(report_json),
            removed: None,
        },
        |io| {
            io.out_line(&if dry_run {
                format!("Would rename identity \"{}\" to \"{to}\":", report.from)
            } else {
                format!("Renamed identity \"{}\" to \"{to}\".", report.from)
            });
            for step in &report.steps {
                io.out_line(&format!("  {step}"));
            }
            for warning in &report.warnings {
                io.err_line(&format!("warning: {warning}"));
            }
            io.out_line(&if dry_run {
                "Nothing was changed.".to_owned()
            } else if move_dir {
                format!(
                    "A committed .agent-shim.json that names \"{0}\" is yours to update, and the usage log keeps its past records under the identity's former id, \"{0}\".",
                    report.from
                )
            } else if report.shared {
                format!(
                    "Another identity also has the name \"{}\", so the references to it, here and in any committed .agent-shim.json, stay with that identity.",
                    report.from
                )
            } else {
                format!(
                    "A committed .agent-shim.json that names \"{}\" is yours to update.",
                    report.from
                )
            });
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
        if !ctx.is_interactive {
            return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
        }
        // The wizard selects the identity it creates, as `identity use` does for one that exists.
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
    } else {
        let token = next_token();
        let farm_fs = RealFarmFs::new();
        let lock_ports = real_identity_names_lock_ports(&farm_fs, &token);
        with_identity_names_lock(&ctx.paths, &lock_ports, || {
            use_identity(
                &RealConfigFs,
                &ctx.paths,
                name,
                &is_time_zone,
                pid(),
                &next_token(),
            )
        })
        .map_err(|lock_err| CliError::Failure(lock_err.to_string()))??;
    }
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
    let name = argument(parsed, 0, "name")?;
    select_identity_named(name, json_out, ctx)
}

/// What one resync of an identity's farm did, as `identity resync` reports it.
struct ResyncReport {
    identity: String,
    id: String,
    farm_root: String,
    cwd: String,
    config_profile: Option<String>,
    changed: bool,
    linked: Vec<String>,
    unlinked: Vec<String>,
    left_out: Vec<String>,
    materialised: Vec<String>,
    adopted: Vec<String>,
    retained_previous: Option<String>,
}

impl ResyncReport {
    fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("identity".to_owned(), json!(self.identity));
        out.insert("id".to_owned(), json!(self.id));
        out.insert("farmRoot".to_owned(), json!(self.farm_root));
        out.insert("cwd".to_owned(), json!(self.cwd));
        if let Some(profile) = &self.config_profile {
            out.insert("configProfile".to_owned(), json!(profile));
        }
        out.insert("changed".to_owned(), json!(self.changed));
        out.insert("linked".to_owned(), json!(self.linked));
        out.insert("unlinked".to_owned(), json!(self.unlinked));
        out.insert("leftOut".to_owned(), json!(self.left_out));
        out.insert("materialised".to_owned(), json!(self.materialised));
        out.insert("adopted".to_owned(), json!(self.adopted));
        if let Some(retained) = &self.retained_previous {
            out.insert("retainedPrevious".to_owned(), json!(retained));
        }
        Value::Object(out)
    }

    /// The lines `identity resync` prints for the report.
    fn lines(&self) -> Vec<String> {
        let counted = |count: usize, singular: &str, plural: &str| {
            format!("{count} {}", if count == 1 { singular } else { plural })
        };
        let shape = format!(
            "{}, {}",
            counted(self.linked.len(), "link", "links"),
            counted(
                self.materialised.len(),
                "built directory",
                "built directories"
            )
        );
        let mut lines = vec![if self.changed {
            format!(
                "Resynced the farm of identity \"{}\" for {}: {shape}.",
                self.identity, self.cwd
            )
        } else {
            format!(
                "The farm of identity \"{}\" already matches what a launch in {} builds ({shape}); nothing was written.",
                self.identity, self.cwd
            )
        }];
        if !self.unlinked.is_empty() {
            lines.push(format!("  No longer linked: {}.", self.unlinked.join(", ")));
        }
        if !self.left_out.is_empty() {
            lines.push(format!(
                "  Left out, since its ~/.claude entry is a symlink that leads nowhere: {}.",
                self.left_out.join(", ")
            ));
        }
        if !self.adopted.is_empty() {
            lines.push(format!(
                "  Copied into ~/.claude: {}.",
                self.adopted.join(", ")
            ));
        }
        if let Some(retained) = &self.retained_previous {
            lines.push(format!(
                "  The superseded farm was kept at {retained}; run `agent-shim identity resolve-conflicts {}`.",
                self.identity
            ));
        }
        lines
    }
}

fn cmd_resync(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = argument(parsed, 0, "name")?;
    let config_profile_flag = parsed.str_opt("configProfile");

    let home = resolve_home_dir(&ctx.env);
    let cwd = ctx.cwd.to_string_lossy().into_owned();
    let claude_home = resolve_claude_home(&ctx.env, &home);
    let git = resolve_git_branch(&RealRunPort, &cwd);
    let (classification_defaults, classification_overlay) =
        load_classification(&RealConfigFs, &ctx.paths);
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    let cascade_sources = |base_config_profile: Option<String>, cli_override| {
        load_cascade_sources(&LoadCascadeSourcesParams {
            fs: &RealConfigFs,
            paths: &ctx.paths,
            home: &home,
            cwd: &cwd,
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            base_config_profile,
            cli_override,
        })
    };
    // The selections a launch in this directory reads before it names an identity's profile.
    let preliminary = cascade_sources(None, None)?;
    let directory_config_profile = preliminary.directory_selections().config_profile;
    let global_default_config_profile = preliminary
        .global_config
        .as_ref()
        .and_then(|config| config.get("defaultConfigProfile"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let env = without_injected(&ctx.env);
    let farm_fs = RealFarmFs::new();
    let token = next_token();
    let lock_ports = real_identity_names_lock_ports(&farm_fs, &token);
    let warnings: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let resynced = with_identity_names_lock(&ctx.paths, &lock_ports, || {
        let Some(id) = identity_id_of(&RealConfigFs, &ctx.paths, name)? else {
            return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
        };
        // Refused before recovery, which would otherwise carry a Codex farm's state across with Claude Code's classification.
        let stored = read_identity(&RealConfigFs, &ctx.paths, name, &is_time_zone)?;
        if stored
            .as_ref()
            .and_then(|identity| identity.get("agent"))
            .and_then(Value::as_str)
            == Some("codex")
        {
            return Err(CliError::Usage(format!(
                "Identity \"{name}\" belongs to Codex; a Codex launch resyncs its farm: agent-shim run --agent codex @{name}"
            )));
        }
        let recovery_token = next_token();
        recover_farm_warning(
            &RecoverFarmParams {
                fs: &farm_fs,
                identities_dir: &ctx.paths.identities_dir,
                identity: &id,
                now: &now_epoch_ms,
                lock: FarmLockOptions {
                    pid: pid(),
                    token: &recovery_token,
                    is_running: &real_is_process_running,
                    sleep: &sleep_sync_u64,
                    stale_after_ms: None,
                    retry_delay_ms: None,
                    max_attempts: None,
                },
                classification: Some(ClassificationPair {
                    defaults: &classification_defaults,
                    overlay: classification_overlay.as_ref(),
                }),
            },
            &mut |line: &str| warnings.borrow_mut().push(line.to_owned()),
        )
        .map_err(|err| CliError::Failure(err.to_string()))?;
        let Some(loaded) = read_identity(&RealConfigFs, &ctx.paths, name, &is_time_zone)? else {
            return Err(identity_not_found(&RealConfigFs, &ctx.paths, name)?.into());
        };
        let decision = decide_config_profile(&DecideConfigProfileParams {
            env: &env,
            cli_flag_config_profile: config_profile_flag,
            directory_rule_config_profile: directory_config_profile.as_deref(),
            identity_default_config_profile: loaded
                .get("defaultConfigProfile")
                .and_then(Value::as_str),
            global_default_config_profile: global_default_config_profile.as_deref(),
        });
        if let Some(profile) = &decision.name
            && load_profile_source(&RealConfigFs, &ctx.paths, profile)?.is_none()
        {
            return Err(CliError::Usage(format!(
                "No configuration profile named \"{profile}\" (selected via {}). Run `agent-shim profile add {profile}` first.",
                decision.source.as_str()
            )));
        }
        let cli_override = build_cli_override(&BuildCliOverrideParams {
            env: &env,
            provider_flag: None,
            category_flags: &[],
            share_flags: &[],
            hide_flags: &[],
        })
        .map_err(|err| CliError::Usage(err.to_string()))?;
        let cascade = cascade_sources(decision.name.clone(), cli_override)?;
        let load_profile = |candidate: &str| -> Option<ProfileSource> {
            load_profile_source(&RealConfigFs, &ctx.paths, candidate)
                .ok()
                .flatten()
        };
        let cascade_input = cascade.as_cascade_input(&load_profile);
        let unique_suffix = next_token();
        let exists = || identity_id_exists(&RealConfigFs, &ctx.paths, &id).unwrap_or(false);
        let result = resync_farm(&ResyncFarmParams {
            fs: &farm_fs,
            identities_dir: &ctx.paths.identities_dir,
            identity: &id,
            config_profile: decision.name.as_deref(),
            claude_home: &claude_home,
            home: &home,
            cwd: &cwd,
            env: &env,
            branch: git.branch.clone(),
            branch_detached: git.detached,
            cascade: &cascade_input,
            classification: ClassificationPair {
                defaults: &classification_defaults,
                overlay: classification_overlay.as_ref(),
            },
            now: &now_epoch_ms,
            unique_suffix: &unique_suffix,
            identity_exists: Some(&exists),
            lock: FarmLockOptions {
                pid: pid(),
                token: &unique_suffix,
                is_running: &real_is_process_running,
                sleep: &sleep_sync_u64,
                stale_after_ms: None,
                retry_delay_ms: None,
                max_attempts: None,
            },
        })
        .map_err(|err| CliError::Failure(err.to_string()))?;
        warnings
            .borrow_mut()
            .extend(diagnostic_lines(&result.diagnostics).into_iter().map(|line| line.text));
        let linked: Vec<String> = result
            .manifest
            .links
            .iter()
            .map(|link| link.rel.clone())
            .collect();
        let unlinked = result.previous_manifest.as_ref().map_or_else(Vec::new, |previous| {
            previous
                .links
                .iter()
                .map(|link| link.rel.clone())
                .filter(|rel| !linked.contains(rel))
                .collect()
        });
        Ok::<_, CliError>(ResyncReport {
            identity: name.to_owned(),
            id: id.clone(),
            farm_root: result.farm_root.clone(),
            cwd: cwd.clone(),
            config_profile: decision.name.clone(),
            changed: !result.no_op,
            linked,
            unlinked,
            left_out: result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "SHARED_ENTRY_DANGLING")
                .filter_map(|diagnostic| diagnostic.subject.clone())
                .collect(),
            materialised: result.manifest.materialised.clone(),
            adopted: result.adopted.clone(),
            retained_previous: result.retained_previous.clone(),
        })
    })
    .map_err(|lock_err| CliError::Failure(lock_err.to_string()))?;
    for line in warnings.into_inner() {
        ctx.io.err_line(&line);
    }
    let report = resynced?;

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Resynced,
            kind: "identity",
            name: name.to_owned(),
            value: Some(report.to_json()),
            removed: None,
        },
        |io| {
            for line in report.lines() {
                io.out_line(&line);
            }
        },
    );
    Ok(())
}

fn cmd_resolve_conflicts(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let name = argument(parsed, 0, "name")?;
    // The farm and its superseded copies are filed under the identity's id.
    let id = require_identity_id(&RealConfigFs, &ctx.paths, name)?;
    let (defaults, overlay) = load_classification(&RealConfigFs, &ctx.paths);
    let codex = codex_categories();
    let is_codex = read_identity(&RealConfigFs, &ctx.paths, name, &is_time_zone)?
        .as_ref()
        .and_then(|identity| identity.get("agent"))
        .and_then(Value::as_str)
        == Some("codex");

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
            let hinted = |value: &str, label: &str, hint: &str| PromptOption {
                hint: Some(hint.to_owned()),
                ..PromptOption::new(value, label)
            };
            let outcome = prompts.select(&agent_shim_host::tty_prompts::SelectParams {
                message: format!(
                    "\"{}\" exists both in the superseded farm ({}) and the current one ({}). Which should be kept?",
                    conflict.name, conflict.previous_root, conflict.farm_root
                ),
                options: vec![
                    hinted(
                        "keep-new",
                        "Keep the current farm's copy",
                        "discards the superseded one",
                    ),
                    hinted(
                        "keep-old",
                        "Keep the superseded farm's copy",
                        "replaces the current one",
                    ),
                    hinted(
                        "skip",
                        "Skip for now",
                        "leaves both copies, asks again next time",
                    ),
                ],
                initial_value: None,
            });
            match outcome {
                Ok(agent_shim_host::tty_prompts::PromptOutcome::Value(v)) => match v.as_str() {
                    "keep-new" => FarmConflictChoice::KeepNew,
                    "keep-old" => FarmConflictChoice::KeepOld,
                    _ => FarmConflictChoice::Skip,
                },
                Ok(agent_shim_host::tty_prompts::PromptOutcome::Cancelled) => {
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
                classification: Some(if is_codex {
                    ClassificationPair {
                        defaults: &codex,
                        overlay: None,
                    }
                } else {
                    ClassificationPair {
                        defaults: &defaults,
                        overlay: overlay.as_ref(),
                    }
                }),
            },
            &mut decide,
        )
    };

    if let Some(err) = prompt_err.into_inner() {
        return Err(err);
    }

    if !result.auto_resolved.is_empty() {
        let count = result.auto_resolved.len();
        ctx.io.out_line(&format!(
            "Auto-resolved {count} disposable runtime entr{} with no prompt ({}): per-process/per-machine state, never worth asking about.",
            if count == 1 { "y" } else { "ies" },
            result.auto_resolved.join(", ")
        ));
    }
    if result.resolved.is_empty() {
        if result.auto_resolved.is_empty() {
            ctx.io.out_line(&format!(
                "No superseded farm data to resolve for identity \"{name}\"."
            ));
        }
        return Ok(());
    }
    for entry in &result.resolved {
        ctx.io.out_line(&format!(
            "  {}: {}",
            entry.name,
            match entry.choice {
                FarmConflictChoice::KeepNew => "keep-new",
                FarmConflictChoice::KeepOld => "keep-old",
                FarmConflictChoice::Skip => "skip",
            }
        ));
    }
    ctx.io.out_line(&format!(
        "Resolved {} conflict(s): {} superseded director(ies) fully cleared, {} still retained pending a skipped conflict.",
        result.resolved.len(),
        result.removed.len(),
        result.retained.len()
    ));
    Ok(())
}
