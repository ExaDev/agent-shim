//! Pool launch resolution, member provider resolution, and Anthropic usage refresh.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_shim_claude_print::{PROBE_LAUNCH_FLAGS, probe_usage};
use agent_shim_core::claude_print_protocol::CLAUDE_AGENT_SDK_VERSION;
use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::argv::{ProviderArg, parse_launcher_argv};
use agent_shim_core::launcher_core::identity::{
    MemberProviderOutcome, MemberProviderParams, decide_identity, load_cascade_sources,
    load_profile_source, read_directory_selections, resolve_member_provider,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{
    identity_id_of, read_active_identity, require_identity_id,
};
use agent_shim_core::stores::pools::read_pools;
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::pick::{Candidate, MovedOff, PoolMember, StickyPick};
use agent_shim_core::usage::pool_pick::{
    PoolDefinition, PoolGraphError, ProviderResolution, RankPoolGraphInput, load_pool_members,
    rank_pool_graph, read_sticky_pick, record_sticky_pick,
};
use agent_shim_core::usage::store::{UsageStore, read_account_metadata_strict};
use agent_shim_core::usage::windows::format_usage_age_ms;
use agent_shim_door::keepers::{
    AnthropicUsageProbeFn, AnthropicUsageRefresher, AnthropicUsageRefresherDeps,
    QUOTA_REQUEST_TIMEOUT_MS, pool_identity_names,
};
use agent_shim_host::{is_time_zone, parse_url};
use serde_json::{Map, Value};

use super::claude::{WithIdentityClaudeParams, with_identity_claude};
use super::real_ports::{RealConfigFs, now_epoch_ms};
use super::{LaunchError, LogPort};

const RESUME_FLAGS: [&str; 4] = ["--continue", "-c", "--resume", "-r"];
const TERMINATOR: &str = "--";
const REASONS_LOGGED: usize = 3;

/// Whether `passthrough` resumes or continues an earlier Claude conversation.
#[must_use]
pub fn is_resuming(passthrough: &[String]) -> bool {
    let head = passthrough
        .iter()
        .position(|t| t == TERMINATOR)
        .map_or(passthrough, |end| &passthrough[..end]);
    head.iter().any(|tok| RESUME_FLAGS.contains(&tok.as_str()))
}

/// Builds the per-member provider resolver closure.
#[allow(clippy::too_many_arguments)]
pub fn member_provider_resolver<'a>(
    fs: &'a dyn ConfigFs,
    paths: &'a LayoutPaths,
    env: &'a BTreeMap<String, String>,
    home: &'a str,
    cwd: &'a str,
    cli_provider: Option<ProviderArg>,
    cli_flag_config_profile: Option<&'a str>,
    directory_rule_config_profile: Option<&'a str>,
    global_default_config_profile: Option<&'a str>,
) -> Box<dyn Fn(&str) -> ProviderResolution + 'a> {
    let is_readable = move |dir: &str| std::fs::read_dir(dir).is_ok();
    Box::new(move |member: &str| {
        let outcome = resolve_member_provider(&MemberProviderParams {
            fs,
            paths,
            env,
            member,
            cli_provider: cli_provider.clone(),
            cli_flag_config_profile,
            directory_rule_config_profile,
            global_default_config_profile,
            home,
            cwd,
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            parse_url: &parse_url,
        });
        match outcome {
            Ok(MemberProviderOutcome::Selected(None)) => ProviderResolution::ClaudeAccount,
            Ok(MemberProviderOutcome::Selected(Some(name))) => ProviderResolution::Provider(name),
            Ok(MemberProviderOutcome::Unreadable { named, reason }) => {
                ProviderResolution::Unreadable { named, reason }
            }
            Err(err) => ProviderResolution::Unreadable {
                named: None,
                reason: err.to_string(),
            },
        }
    })
}

/// Inputs to [`resolve_pool_launch`].
pub struct ResolvePoolParams<'a> {
    pub pool_name: &'a str,
    pub selected_via: &'a str,
    pub pools: &'a BTreeMap<String, PoolDefinition>,
    pub paths: &'a LayoutPaths,
    pub fs: &'a dyn ConfigFs,
    pub cwd: &'a str,
    pub now_ms: &'a dyn Fn() -> f64,
    pub sleep_ms: &'a dyn Fn(f64),
    pub passthrough: &'a [String],
    pub resume_context_tokens: Option<f64>,
    pub committed_context_tokens: Option<&'a BTreeMap<String, f64>>,
    pub provider_of: Option<&'a dyn Fn(&str) -> ProviderResolution>,
    pub wait: bool,
    pub record_pick: bool,
    pub log: &'a dyn LogPort,
}

/// Result of resolving a pool selection to a single member identity.
#[derive(Clone, Debug, PartialEq)]
pub struct PoolLaunchResolution {
    pub identity: String,
    pub explanation: String,
    pub reasons: Vec<String>,
    pub candidates: Vec<Candidate>,
    pub moved_off: Option<MovedOff>,
    pub provider: Option<String>,
    pub last_ran_as: Option<StickyPick>,
}

/// Converts a raw `pools` JSON object (`config.json` `pools`) into typed [`PoolDefinition`]s.
#[must_use]
pub fn parse_pool_definitions(pools_val: Option<&Value>) -> BTreeMap<String, PoolDefinition> {
    let mut out = BTreeMap::new();
    let Some(obj) = pools_val.and_then(Value::as_object) else {
        return out;
    };
    for (name, def_val) in obj {
        if let Some(def) = PoolDefinition::from_json(def_val) {
            out.insert(name.clone(), def);
        }
    }
    out
}

/// Picks the best member identity from `pool_name`, honouring `--wait` and prompt-cache stickiness.
///
/// # Errors
///
/// Returns [`LaunchError::Refused`] if the pool does not exist, closes a cycle, or has no
/// eligible members.
pub fn resolve_pool_launch(
    params: &ResolvePoolParams<'_>,
) -> Result<PoolLaunchResolution, LaunchError> {
    let pool_name = params.pool_name;
    if !params.pools.contains_key(pool_name) {
        return Err(LaunchError::refused(format!(
            "agent-shim: no pool named \"{pool_name}\" (selected via {}). Run `agent-shim pool add {pool_name} --identity <name>...` first.",
            params.selected_via
        )));
    }

    let resuming = is_resuming(params.passthrough);
    let (sticky, sticky_problem) = read_sticky_pick(
        params.fs,
        Path::new(&params.paths.usage_picks_file),
        params.cwd,
    );
    if let Some(problem) = sticky_problem {
        params.log.warn(&format!(
            "agent-shim: {problem}; ignoring the last-pick record"
        ));
    }

    let mut warned = BTreeSet::new();
    let id_of = |name: &str| identity_id_of(params.fs, params.paths, name);

    loop {
        let now_ms = (params.now_ms)();
        let graph = match rank_pool_graph(&RankPoolGraphInput {
            fs: params.fs,
            paths: params.paths,
            pools: params.pools,
            pool_name,
            now_ms,
            sticky: sticky.as_ref(),
            resuming,
            resume_context_tokens: params.resume_context_tokens,
            committed_context_tokens: params.committed_context_tokens,
            identity_id_of: &id_of,
            provider_of: params.provider_of,
        }) {
            Ok(g) => g,
            Err(
                PoolGraphError::UndefinedPool { message, .. }
                | PoolGraphError::Cycle { message, .. }
                | PoolGraphError::Io(message),
            ) => return Err(LaunchError::refused(format!("agent-shim: {message}"))),
        };

        for gone in &graph.missing {
            let key = format!("{}:{}", gone.pool, gone.identity);
            if warned.insert(key) {
                params.log.warn(&format!(
                    "agent-shim: pool \"{}\" names identity \"{}\", which does not exist; skipping it",
                    gone.pool, gone.identity
                ));
            }
        }

        if graph.ranking.candidates.is_empty() {
            return Err(LaunchError::refused(format!(
                "agent-shim: no member of pool \"{pool_name}\" is an existing identity."
            )));
        }

        let ranking = graph.ranking;
        if let Some(ref pick) = ranking.pick {
            if params.wait
                && let Some(ref plan_return) = ranking.plan_return
            {
                let iso = iso_of(plan_return.at_ms)
                    .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
                params.log.info(&format!(
                    "agent-shim: pool \"{pool_name}\" would continue {} on extra usage; waiting until {iso} for its plan window",
                    plan_return.identity
                ));
                (params.sleep_ms)((plan_return.at_ms - now_ms).max(0.0));
                continue;
            }
            if params.wait
                && let Some(ref hold) = ranking.hold_for_return
            {
                let iso =
                    iso_of(hold.at_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
                params.log.info(&format!(
                    "agent-shim: pool \"{pool_name}\" pick {} would run dry before its window resets; waiting until {iso} for {}",
                    pick.identity, hold.identity
                ));
                (params.sleep_ms)((hold.at_ms - now_ms).max(0.0));
                continue;
            }

            if params.record_pick {
                let _ = record_sticky_pick(
                    params.fs,
                    Path::new(&params.paths.usage_picks_file),
                    params.cwd,
                    &pick.identity,
                    now_ms,
                );
            }
            let move_text = ranking.moved_off.as_ref().map_or_else(String::new, |m| {
                format!("moved off {} ({}); ", m.identity, m.reason)
            });
            let head_reasons: Vec<&str> = pick
                .reasons
                .iter()
                .take(REASONS_LOGGED)
                .map(String::as_str)
                .collect();
            return Ok(PoolLaunchResolution {
                identity: pick.identity.clone(),
                explanation: format!("pool {pool_name}: {move_text}{}", head_reasons.join("; ")),
                reasons: pick.reasons.clone(),
                candidates: ranking.candidates,
                moved_off: ranking.moved_off,
                provider: pick.provider.clone(),
                last_ran_as: sticky,
            });
        }

        let Some(ref earliest) = ranking.earliest_return else {
            return Err(LaunchError::refused(format!(
                "agent-shim: no member of pool \"{pool_name}\" can be picked."
            )));
        };
        let until = iso_of(earliest.at_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
        if !params.wait {
            return Err(LaunchError::refused(format!(
                "agent-shim: every member of pool \"{pool_name}\" is refused right now; the earliest, {}, returns at {until} (in {}). Pass --wait to sleep until then.",
                earliest.identity,
                format_usage_age_ms(earliest.at_ms - now_ms)
            )));
        }
        params.log.info(&format!(
            "agent-shim: every member of pool \"{pool_name}\" is refused; waiting until {until} for {}",
            earliest.identity
        ));
        (params.sleep_ms)((earliest.at_ms - now_ms).max(0.0));
    }
}

/// Loads the recorded usage of the identities named.
pub type LoadMembersFn<'a> = dyn Fn(&[String]) -> Result<Vec<PoolMember>, ConfigStoreError> + 'a;

/// The members whose launches spend their Claude account, whose usage a probe can refresh.
fn refreshed_on_claude(members: Vec<PoolMember>) -> Vec<PoolMember> {
    members
        .into_iter()
        .filter(|member| member.provider.is_none() && member.provider_error.is_none())
        .collect()
}

/// Refreshes Anthropic rate-limit windows for stale subscription members across `pool_names`.
pub fn refresh_stale_pool_members<'a>(
    pool_names: &[String],
    pools: &Map<String, Value>,
    load_members: &LoadMembersFn<'_>,
    refresher: &'a AnthropicUsageRefresher,
) -> impl std::future::Future<Output = Result<(), ConfigStoreError>> + Send + 'a {
    let mut unique = Vec::new();
    let mut seen = BTreeSet::new();
    for pool_name in pool_names {
        for id in pool_identity_names(pools, pool_name) {
            if seen.insert(id.clone()) {
                unique.push(id);
            }
        }
    }
    let members = if unique.is_empty() {
        Ok(Vec::new())
    } else {
        load_members(&unique).map(refreshed_on_claude)
    };
    async move {
        let members = members?;
        if !members.is_empty() {
            refresher.refresh_stale(&members).await;
        }
        Ok(())
    }
}

/// Set once a usage probe has opened a session in this process.
static PROBE_SESSION_OPENED: AtomicBool = AtomicBool::new(false);

/// `env` as a launch that follows this process's usage probes passes it on. The Agent SDK agent-shim 18 probes through writes into the launcher's own environment, on being loaded and on opening a session, so every child launched afterwards carries what it wrote.
pub(super) fn environment_after_probes(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = env.clone();
    if PROBE_SESSION_OPENED.load(Ordering::Relaxed) {
        env.insert(
            "CLAUDE_AGENT_SDK_VERSION".to_owned(),
            CLAUDE_AGENT_SDK_VERSION.to_owned(),
        );
        env.insert(
            "NoDefaultCurrentDirectoryInExePath".to_owned(),
            "1".to_owned(),
        );
    }
    env
}

/// Production [`AnthropicUsageRefresher`] driving headless `claude --print` `usage` probes.
#[must_use]
pub fn real_anthropic_usage_refresher(
    paths: LayoutPaths,
    cwd: String,
    env: BTreeMap<String, String>,
    home: String,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> AnthropicUsageRefresher {
    let probe_paths = paths.clone();
    let probe_cwd = cwd.clone();
    let probe_env = env.clone();
    let probe_home = home.clone();

    let probe: AnthropicUsageProbeFn = Arc::new(move |identity: String| {
        let p = probe_paths.clone();
        let c = probe_cwd.clone();
        let e = probe_env.clone();
        let h = probe_home.clone();
        Box::pin(async move {
            let flags: Vec<String> = PROBE_LAUNCH_FLAGS.iter().map(|s| (*s).to_owned()).collect();
            with_identity_claude(
                &WithIdentityClaudeParams {
                    paths: &p,
                    cwd: &c,
                    env: &e,
                    home: &h,
                    timeout: Duration::from_millis(QUOTA_REQUEST_TIMEOUT_MS),
                },
                &identity,
                &flags,
                move |run| async move {
                    PROBE_SESSION_OPENED.store(true, Ordering::Relaxed);
                    probe_usage(
                        &run.launch,
                        Duration::from_millis(QUOTA_REQUEST_TIMEOUT_MS),
                        run.abort,
                    )
                    .await
                    .map_err(|err| err.to_string())
                },
            )
            .await
        })
    });

    let record_paths = paths;
    let record_log = Arc::clone(&log);
    let record: agent_shim_door::keepers::AnthropicRecordFn = Arc::new(move |identity, rl| {
        let fs = RealConfigFs;
        let id = require_identity_id(&fs, &record_paths, identity).map_err(|e| e.to_string())?;
        let store_log = Arc::clone(&record_log);
        let identities_dir = PathBuf::from(&record_paths.identities_dir);
        let read_account =
            move |ident_id: &str| read_account_metadata_strict(&fs, &identities_dir, ident_id);
        let log_fn = move |msg: &str| store_log(msg);
        let store = UsageStore::new(
            &fs,
            &record_paths,
            std::process::id(),
            &now_epoch_ms,
            &read_account,
            &log_fn,
        );
        store
            .record_rate_limit(&id, ANTHROPIC_PROVIDER, rl)
            .map(|_| ())
    });

    let concurrency = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);

    AnthropicUsageRefresher::new(AnthropicUsageRefresherDeps {
        probe,
        record,
        now_ms: Arc::new(now_epoch_ms),
        log,
        concurrency,
    })
}

/// Refreshes stale subscription members of `pool_names` against this machine's usage store.
pub fn refresh_pools(
    paths: &LayoutPaths,
    cwd: &str,
    env: &BTreeMap<String, String>,
    home: &str,
    pool_names: &[String],
    provider_of: Option<&dyn Fn(&str) -> ProviderResolution>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> impl std::future::Future<Output = Result<(), ConfigStoreError>> + Send + 'static {
    let work = || {
        if pool_names.is_empty() {
            return Ok(None);
        }
        let fs = RealConfigFs;
        let pools = read_pools(&fs, paths, &is_time_zone)?;
        let refresher = real_anthropic_usage_refresher(
            paths.clone(),
            cwd.to_owned(),
            env.clone(),
            home.to_owned(),
            log,
        );
        let id_of = |name: &str| identity_id_of(&fs, paths, name);
        let mut unique = Vec::new();
        let mut seen = BTreeSet::new();
        for pool_name in pool_names {
            for id in pool_identity_names(&pools, pool_name) {
                if seen.insert(id.clone()) {
                    unique.push(id);
                }
            }
        }
        if unique.is_empty() {
            return Ok(None);
        }
        let members = refreshed_on_claude(load_pool_members(
            &fs,
            paths,
            &unique,
            now_epoch_ms(),
            &id_of,
            provider_of,
        )?);
        Ok((!members.is_empty()).then_some((refresher, members)))
    };
    let work: Result<_, ConfigStoreError> = work();
    async move {
        if let Some((refresher, members)) = work? {
            refresher.refresh_stale(&members).await;
        }
        Ok(())
    }
}

/// Pool name selected by a launch configuration (read-only), or `None` if an individual identity or no identity is selected.
#[must_use]
pub fn pool_selected_by_launch(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    argv: &[String],
    env: &BTreeMap<String, String>,
    home: &str,
    cwd: &str,
) -> Option<String> {
    let parsed = parse_launcher_argv(argv).ok()?;
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    let loaded = load_cascade_sources(
        &agent_shim_core::launcher_core::identity::LoadCascadeSourcesParams {
            fs,
            paths,
            home,
            cwd,
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            base_config_profile: None,
            cli_override: None,
        },
    )
    .ok()?;
    let selections = read_directory_selections(&loaded.levels);
    decide_identity(
        &agent_shim_core::launcher_core::identity::DecideIdentityParams {
            env,
            argv0_identity: parsed.identity.as_deref(),
            directory_pinned_identity: selections.identity.as_deref(),
            read_active_identity_file: &|| read_active_identity(fs, paths).ok().flatten(),
        },
    )
    .ok()?
    .pool
}

/// Refreshes stale usage for whichever pool a launch with `(argv, env, cwd)` selects.
///
/// # Errors
///
/// Returns the store error of the pools or the usage log when they cannot be read.
pub async fn refresh_launch_pool_usage(
    paths: &LayoutPaths,
    argv: &[String],
    env: &BTreeMap<String, String>,
    home: &str,
    cwd: &str,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<(), ConfigStoreError> {
    let Some(pool) = pool_selected_by_launch(&RealConfigFs, paths, argv, env, home, cwd) else {
        return Ok(());
    };
    let fs = RealConfigFs;
    let parsed = parse_launcher_argv(argv).ok();
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    let loaded = load_cascade_sources(
        &agent_shim_core::launcher_core::identity::LoadCascadeSourcesParams {
            fs: &fs,
            paths,
            home,
            cwd,
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            base_config_profile: None,
            cli_override: None,
        },
    )
    .ok();
    let selections = loaded
        .as_ref()
        .map(|l| read_directory_selections(&l.levels));
    let global_default_profile = loaded
        .as_ref()
        .and_then(|l| l.global_config.as_ref())
        .and_then(|g| g.get("defaultConfigProfile"))
        .and_then(Value::as_str);

    let cli_provider = parsed.as_ref().and_then(|p| p.provider.clone());
    let cli_profile = parsed.as_ref().and_then(|p| p.config_profile.as_deref());
    let dir_profile = selections
        .as_ref()
        .and_then(|s| s.config_profile.as_deref());

    let resolver = member_provider_resolver(
        &fs,
        paths,
        env,
        home,
        cwd,
        cli_provider,
        cli_profile,
        dir_profile,
        global_default_profile,
    );
    refresh_pools(paths, cwd, env, home, &[pool], Some(resolver.as_ref()), log).await
}

/// Ensures `load_profile_source` helper remains accessible for cross-module callers.
#[allow(dead_code)]
pub(crate) fn _load_profile(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Option<agent_shim_core::resolve::extends::ProfileSource> {
    load_profile_source(fs, paths, name).ok().flatten()
}
