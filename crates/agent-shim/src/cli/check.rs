//! CLI handler for `agent-shim check`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use agent_shim_core::check_report::{
    CheckBorrowedLogin, CheckCredentialCacheEnv, CheckProviderInput, CheckReport, CommandRunPort,
    ListenerVerdict, PoolPickReport, RunCheckParams, check_descend_policy,
    check_report_has_warnings, check_report_to_json, format_check_report, run_check,
};
use agent_shim_core::codex_core::identity::{canonical_codex_home, codex_categories};
use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::credentials::lending::{IdentityGrantView, logins_lent_to};
use agent_shim_core::launcher_core::farm::{BuildEntryFactsParams, build_entry_facts};
use agent_shim_core::launcher_core::identity::{
    DecideConfigProfileParams, DecideIdentityParams, LoadCascadeSourcesParams,
    cascade_provider_name, decide_config_profile, decide_identity, load_cascade_sources,
    load_profile_source,
};
use agent_shim_core::path_join::{join_path, resolve_absolute};
use agent_shim_core::stores::identities::{
    GrantSessions, IdentityGrant, grants_from_value, identity_id_of, list_identities,
    read_active_identity, read_identity,
};
use agent_shim_core::stores::providers::{read_provider, read_provider_aliases};
use agent_shim_core::stores::route_overrides::{
    read_canonical_route_overrides, route_overrides_fault,
};
use agent_shim_core::usage::pool_pick::{
    PoolGraphError, RankPoolGraphInput, rank_pool_graph, read_sticky_pick,
};
use agent_shim_core::version_discovery::{VersionsDirEntry, installed_versions};
use agent_shim_host::parse_url;
use serde_json::{Value, json};

use crate::launcher::claude::load_classification;
use crate::launcher::pool::{member_provider_resolver, parse_pool_definitions};
use crate::launcher::real_ports::{
    RealConfigFs, RealCredentialCachePort, RealFarmFs, RealRunPort, default_versions_dir,
    now_epoch_ms, now_epoch_ms_u64, probe_base_url_sync, resolve_claude_home, resolve_git_branch,
    resolve_home_dir,
};
use crate::parse::Parsed;

use super::error::{CliError, EXIT_FAILURE};
use super::format::{CliContext, print_json};
use super::parsers::is_time_zone;

/// External OS/network ports injected into `check` for isolated testing.
pub struct CheckCommandPorts<'a> {
    pub command_run: &'a dyn CommandRunPort,
    pub probe_base_url: &'a dyn Fn(&str, u64) -> ListenerVerdict,
    pub is_darwin: bool,
}

fn resolve_against_cwd(cwd: &Path, raw: Option<&str>) -> String {
    let candidate = match raw {
        Some(path) if !path.is_empty() => {
            let path_ref = Path::new(path);
            if path_ref.is_absolute() {
                path.to_owned()
            } else {
                cwd.join(path_ref).to_string_lossy().into_owned()
            }
        }
        _ => cwd.to_string_lossy().into_owned(),
    };
    resolve_absolute(&candidate)
}

fn read_versions_dir_entries(dir: &Path) -> Vec<VersionsDirEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let full = entry.path();
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        #[cfg(unix)]
        let is_executable = {
            use std::os::unix::fs::PermissionsExt;
            (meta.permissions().mode() & 0o111) != 0
        };
        #[cfg(not(unix))]
        let is_executable = true;
        out.push(VersionsDirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_file: meta.is_file(),
            is_executable,
            size_bytes: meta.len(),
        });
    }
    out
}

fn read_settings_files(target_home: &str) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for filename in ["settings.json", "settings.local.json"] {
        let path = join_path(target_home, filename);
        if let Ok(Some(text)) = RealConfigFs.read_utf8(Path::new(&path)) {
            files.insert(filename.to_owned(), text);
        }
    }
    files
}

fn grant_sessions_to_value(sessions: Option<&GrantSessions>) -> Option<Value> {
    match sessions? {
        GrantSessions::All => Some(Value::String("all".to_owned())),
        GrantSessions::Sessions(list) => Some(json!(list)),
    }
}

struct LoadedIdentityGrants {
    id: String,
    name: String,
    grants: Vec<IdentityGrant>,
    tool_logins: BTreeMap<String, String>,
}

fn collect_borrowed_logins(
    ctx: &CliContext<'_>,
    borrower_id: Option<&str>,
) -> Vec<CheckBorrowedLogin> {
    let Some(borrower) = borrower_id else {
        return Vec::new();
    };
    let Ok(listings) = list_identities(&RealConfigFs, &ctx.paths, &is_time_zone) else {
        return Vec::new();
    };
    let mut loaded = Vec::with_capacity(listings.len());
    for entry in listings {
        let Some(ref id_val) = entry.identity else {
            continue;
        };
        let tool_logins = id_val
            .get("toolLogins")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect::<BTreeMap<String, String>>()
            })
            .unwrap_or_default();
        loaded.push(LoadedIdentityGrants {
            id: entry.id,
            name: entry.name,
            grants: grants_from_value(id_val),
            tool_logins,
        });
    }
    let views: Vec<IdentityGrantView<'_>> = loaded
        .iter()
        .map(|item| IdentityGrantView {
            id: &item.id,
            name: &item.name,
            grants: &item.grants,
            tool_logins: &item.tool_logins,
        })
        .collect();
    logins_lent_to(&views, borrower)
        .into_iter()
        .map(|loan| CheckBorrowedLogin {
            from: loan.from,
            features: loan.features,
            sessions: grant_sessions_to_value(loan.sessions.as_ref()),
        })
        .collect()
}

fn probe_live_base_url(url: &str, timeout_ms: u64) -> ListenerVerdict {
    match probe_base_url_sync(url, Duration::from_millis(timeout_ms)) {
        agent_shim_net::probe::ListenerVerdict::Ok => ListenerVerdict::Ok,
        agent_shim_net::probe::ListenerVerdict::Failed { reason } => ListenerVerdict::Err(reason),
    }
}

/// The ports `check` reads the machine through.
#[must_use]
pub fn live_check_ports() -> CheckCommandPorts<'static> {
    CheckCommandPorts {
        command_run: &RealRunPort,
        probe_base_url: &probe_live_base_url,
        is_darwin: cfg!(target_os = "macos"),
    }
}

/// What one check is asked about.
#[derive(Clone, Copy, Debug, Default)]
pub struct CheckRequest<'a> {
    /// The agent whose rules apply, when one was named.
    pub agent: Option<&'a str>,
    /// The identity to check as, in place of the one the directory selects.
    pub identity: Option<&'a str>,
    /// The directory to check; the working directory when absent.
    pub path: Option<&'a str>,
}

/// Executes `agent-shim check [path]` using live OS/network ports.
///
/// # Errors
///
/// Returns [`CliError`] on invalid options, broken configuration files, unreachable pool/profile/identity,
/// or exits silently with status `1` when `--strict` is set and warnings are present.
pub fn handle_check(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    handle_check_with_ports(parsed, ctx, &live_check_ports())
}

/// Executes `agent-shim check [path]` against explicit injected OS/network ports.
///
/// # Errors
///
/// Returns [`CliError`] on invalid options, broken configuration files, unreachable pool/profile/identity,
/// or exits silently with status `1` when `--strict` is set and warnings are present.
pub fn handle_check_with_ports(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &CheckCommandPorts<'_>,
) -> Result<(), CliError> {
    let request = CheckRequest {
        agent: parsed.str_opt("agent"),
        identity: parsed.str_opt("identity"),
        path: parsed.args.first().map(String::as_str),
    };
    let report = collect_check_report(ctx, &request, ports)?;
    if parsed.flag("json") {
        print_json(&mut ctx.io, &check_report_to_json(&report));
    } else {
        for line in format_check_report(&report) {
            ctx.io.out_line(&line);
        }
    }

    if parsed.flag("strict") && check_report_has_warnings(&report) {
        return Err(CliError::SilentExit(EXIT_FAILURE));
    }
    Ok(())
}

/// The report `check` prints, which the front door answers `check.run` with too.
///
/// # Errors
///
/// Returns [`CliError`] on an unknown agent, broken configuration files and an unreachable pool, profile or identity.
#[allow(clippy::too_many_lines)]
pub fn collect_check_report(
    ctx: &CliContext<'_>,
    request: &CheckRequest<'_>,
    ports: &CheckCommandPorts<'_>,
) -> Result<CheckReport, CliError> {
    let agent_opt = request.agent;
    if let Some(agent) = agent_opt
        && agent != "claude"
        && agent != "codex"
    {
        return Err(CliError::Usage(format!(
            "Invalid --agent \"{agent}\": expected claude or codex."
        )));
    }
    let identity_flag = request.identity;
    let target_dir = resolve_against_cwd(&ctx.cwd, request.path);

    let home = resolve_home_dir(&ctx.env);
    // The walk reads every ancestor of the directory asked about, whether or not it exists, so a configuration file above a missing directory is still validated.
    let is_readable = |_dir: &str| true;
    let loaded_initial = load_cascade_sources(&LoadCascadeSourcesParams {
        fs: &RealConfigFs,
        paths: &ctx.paths,
        home: &home,
        cwd: &target_dir,
        is_time_zone: &is_time_zone,
        is_readable: &is_readable,
        base_config_profile: None,
        cli_override: None,
    })?;

    let selections = loaded_initial.directory_selections();
    let global_default_profile = loaded_initial
        .global_config
        .as_ref()
        .and_then(|g| g.get("defaultConfigProfile"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let selection_env = if agent_opt == Some("codex") {
        let mut stripped = ctx.env.clone();
        stripped.remove("CLAUDE_CONFIG_DIR");
        std::borrow::Cow::Owned(stripped)
    } else {
        std::borrow::Cow::Borrowed(&ctx.env)
    };

    let decided_identity = decide_identity(&DecideIdentityParams {
        env: selection_env.as_ref(),
        argv0_identity: identity_flag,
        directory_pinned_identity: selections.identity.as_deref(),
        read_active_identity_file: &|| {
            read_active_identity(&RealConfigFs, &ctx.paths)
                .ok()
                .flatten()
        },
    })?;
    let identity_source = decided_identity.source.map_or("none", |s| s.as_str());

    let mut identity_name = decided_identity.name.clone();
    let mut pool_pick: Option<PoolPickReport> = None;

    if let Some(ref pool_name) = decided_identity.pool {
        let pools = parse_pool_definitions(
            loaded_initial
                .global_config
                .as_ref()
                .and_then(|g| g.get("pools")),
        );
        let resolver = member_provider_resolver(
            &RealConfigFs,
            &ctx.paths,
            selection_env.as_ref(),
            &home,
            &target_dir,
            None,
            None,
            selections.config_profile.as_deref(),
            global_default_profile.as_deref(),
        );
        let (sticky, sticky_problem) = read_sticky_pick(
            &RealConfigFs,
            Path::new(&ctx.paths.usage_picks_file),
            &target_dir,
        );
        let id_of = |member: &str| {
            identity_id_of(&RealConfigFs, &ctx.paths, member)
                .ok()
                .flatten()
        };
        let graph = rank_pool_graph(&RankPoolGraphInput {
            fs: &RealConfigFs,
            paths: &ctx.paths,
            pools: &pools,
            pool_name,
            now_ms: now_epoch_ms(),
            sticky: sticky.as_ref(),
            resuming: false,
            resume_context_tokens: None,
            committed_context_tokens: None,
            identity_id_of: &id_of,
            provider_of: Some(resolver.as_ref()),
        })
        .map_err(|err| match err {
            PoolGraphError::UndefinedPool { message, .. }
            | PoolGraphError::Cycle { message, .. }
            | PoolGraphError::Io(message) => CliError::Failure(message),
        })?;
        let missing: Vec<String> = graph.missing.iter().map(|m| m.identity.clone()).collect();
        identity_name = graph.ranking.pick.as_ref().map(|c| c.identity.clone());
        pool_pick = Some(PoolPickReport::from_ranking(
            pool_name,
            &target_dir,
            &graph.ranking,
            missing,
            sticky_problem,
        ));
    }

    let identity_config = match identity_name.as_deref() {
        Some(name) => read_identity(&RealConfigFs, &ctx.paths, name, &is_time_zone)?,
        None => None,
    };

    if let (Some(req_agent), Some(cfg)) = (agent_opt, identity_config.as_ref()) {
        let actual = cfg.get("agent").and_then(Value::as_str).unwrap_or("claude");
        if actual != req_agent {
            return Err(CliError::Usage(
                "The selected identity belongs to a different agent.".to_owned(),
            ));
        }
    }

    let identity_id = match identity_name.as_deref() {
        Some(name) => identity_id_of(&RealConfigFs, &ctx.paths, name)?,
        None => None,
    };

    let borrowed_logins = collect_borrowed_logins(ctx, identity_id.as_deref());

    let is_codex = identity_config
        .as_ref()
        .and_then(|v| v.get("agent"))
        .and_then(Value::as_str)
        == Some("codex")
        || agent_opt == Some("codex");

    let identity_default_profile = identity_config
        .as_ref()
        .and_then(|v| v.get("defaultConfigProfile"))
        .and_then(Value::as_str);
    let config_profile_decision = decide_config_profile(&DecideConfigProfileParams {
        env: selection_env.as_ref(),
        cli_flag_config_profile: None,
        directory_rule_config_profile: selections.config_profile.as_deref(),
        identity_default_config_profile: identity_default_profile,
        global_default_config_profile: global_default_profile.as_deref(),
    });
    let config_profile_source = config_profile_decision.source.as_str();

    let loaded = if config_profile_decision.name.is_some() {
        load_cascade_sources(&LoadCascadeSourcesParams {
            fs: &RealConfigFs,
            paths: &ctx.paths,
            home: &home,
            cwd: &target_dir,
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            base_config_profile: config_profile_decision.name.clone(),
            cli_override: None,
        })?
    } else {
        loaded_initial
    };

    let profile_error: RefCell<Option<ConfigStoreError>> = RefCell::new(None);
    let load_profile = |name: &str| match load_profile_source(&RealConfigFs, &ctx.paths, name) {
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
    let descend = check_descend_policy(&cascade, &home).map_err(|e| CliError::Failure(e.0))?;
    if let Some(err) = profile_error.borrow_mut().take() {
        return Err(err.into());
    }

    let target_home = if is_codex {
        canonical_codex_home(&ctx.env, &home)
    } else {
        resolve_claude_home(&ctx.env, &home)
    };
    let farm_fs = RealFarmFs::new();
    let git = resolve_git_branch(&RealRunPort, &target_dir);
    let facts = build_entry_facts(&BuildEntryFactsParams {
        fs: &farm_fs,
        claude_home: &target_home,
        home: &home,
        now_ms: now_epoch_ms(),
        env: &ctx.env,
        branch: git.branch,
        branch_detached: git.detached,
        descend: &descend,
    })
    .map_err(|fault| CliError::Failure(fault.to_string()))?;

    let identity_provider = identity_config
        .as_ref()
        .and_then(|v| v.get("provider"))
        .and_then(Value::as_str);
    let provider_input = if let Some(named) = cascade_provider_name(&cascade, identity_provider) {
        if let Some(err) = profile_error.borrow_mut().take() {
            return Err(err.into());
        }
        match read_provider(&RealConfigFs, &ctx.paths, &named, &parse_url) {
            Ok(Some(definition)) => Some(CheckProviderInput::Valid {
                name: named,
                definition,
            }),
            Ok(None) => {
                let aliases = read_provider_aliases(&RealConfigFs, &ctx.paths).unwrap_or_default();
                let canonical = aliases.get(&named).cloned().unwrap_or(named);
                match read_provider(&RealConfigFs, &ctx.paths, &canonical, &parse_url) {
                    Ok(Some(definition)) => Some(CheckProviderInput::Valid {
                        name: canonical,
                        definition,
                    }),
                    Ok(None) => Some(CheckProviderInput::Problem {
                        name: canonical.clone(),
                        problem: format!("no provider named \"{canonical}\""),
                    }),
                    Err(err) => Some(CheckProviderInput::Problem {
                        name: canonical,
                        problem: err.to_string(),
                    }),
                }
            }
            Err(err) => Some(CheckProviderInput::Problem {
                name: named,
                problem: err.to_string(),
            }),
        }
    } else {
        if let Some(err) = profile_error.borrow_mut().take() {
            return Err(err.into());
        }
        None
    };

    let (classification_defaults, classification_overlay) = if is_codex {
        (codex_categories(), None)
    } else {
        load_classification(&RealConfigFs, &ctx.paths)?
    };

    let installed = if is_codex {
        None
    } else {
        let entries = read_versions_dir_entries(&default_versions_dir(&home));
        Some(installed_versions(&entries))
    };

    let settings_files = if is_codex {
        BTreeMap::new()
    } else {
        read_settings_files(&target_home)
    };

    let cache_port = RealCredentialCachePort::new(ctx.paths.clone());
    let check_cache = CheckCredentialCacheEnv {
        port: &cache_port,
        is_macos: cfg!(target_os = "macos"),
        now_ms: now_epoch_ms_u64(),
    };
    let farm_root = identity_id
        .as_deref()
        .map(|id| join_path(&ctx.paths.identities_dir, id));
    let route_overrides_res = read_canonical_route_overrides(&RealConfigFs, &ctx.paths)
        .map_err(|e| route_overrides_fault(&e));

    run_check(&RunCheckParams {
        is_codex,
        home: &home,
        claude_home: &target_home,
        env: &ctx.env,
        config_dir_escape_hatch: decided_identity.config_dir_escape_hatch,
        facts: &facts,
        cascade: &cascade,
        classification_defaults: &classification_defaults,
        classification_overlay: classification_overlay.as_ref(),
        identity_name: identity_name.as_deref(),
        identity_id: identity_id.as_deref(),
        identity_source,
        borrowed_logins,
        pool_pick,
        config_profile_name: config_profile_decision.name.as_deref(),
        config_profile_source,
        identity_config: identity_config.as_ref(),
        settings_files: &settings_files,
        command_run: Some(ports.command_run),
        farm_root: farm_root.as_deref(),
        is_darwin: ports.is_darwin,
        provider: provider_input.as_ref(),
        installed_claude_versions: installed.as_deref(),
        credential_cache: Some(&check_cache),
        probe_base_url: Some(&|url, timeout_ms| (ports.probe_base_url)(url, timeout_ms)),
        parse_url: &parse_url,
        route_overrides: Some(route_overrides_res.as_ref().map_err(String::as_str)),
    })
    .map_err(CliError::Failure)
}
