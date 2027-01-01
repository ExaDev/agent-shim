//! Interactive supervised launch orchestration and private `--settings` staging.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent_shim_core::launcher_core::claude_session::{
    InitialConversationOutcome, SupervisedLaunch, combine_caller_settings, has_settings_argument,
    initial_conversation_of, latest_conversation_id,
};
use agent_shim_core::launcher_core::claude_subcommand::is_claude_subcommand;
use agent_shim_core::launcher_core::farm::FarmFs;
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::sha256::{hex, sha256};
use agent_shim_core::stores::identities::identity_records;
use agent_shim_core::system_fault::SystemFault;
use agent_shim_core::usage::pool_pick::PoolDefinition;
use agent_shim_net::http_server::random_uuid_v4;
use serde_json::Value;

use crate::launcher::claude::LaunchPlan;
use crate::launcher::pool::{refresh_pools, resolve_pool_launch};
use crate::launcher::real_ports::{
    RealConfigFs, RealFarmFs, next_token, now_epoch_ms, sleep_sync, sleep_sync_u64,
};
use crate::launcher::{LaunchError, LogPort};

use super::COMPACT_TIMEOUT_MS;
use super::compaction::{
    CompactionController, CompactionWiring, create_compaction_deps, create_real_compactor,
};
use super::control::{
    SessionControlRequestOptions, compact_in_session, session_control_ready,
    stage_session_control_plugin, with_session_control_plugin,
};
use super::hook_guard::{current_conversation, hooks_pending, stop_hooks_finished};
use super::marks::{current_binary_invocation, mark_hooks_settings};
use super::mover::{MoverDeps, create_identity_mover, create_mover, quota_hit_of};
use super::ports::{
    DirectoryWatchPort, RealDirectoryWatchPort, RealSignalPort, RealSupervisedSpawnPort,
    RealTimerPort, WatchSessionFilesParams, real_is_pid_running, reset_terminal,
    watch_session_files,
};
use super::registry::{
    SessionControl, read_model_move, read_supervised_context_tokens, register_supervised,
    remove_model_move, supervise_dir_of, unregister_supervised, write_session_control,
};
use super::supervisor::{
    ClaimedModelMove, LifecycleRecorderParams, LiveCompactionPort, SupervisorCompaction,
    SupervisorDeps, create_lifecycle_recorder, supervise,
};

/// Supervision policy flags extracted from `config.json`'s `pools.<name>` entry.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SupervisePoolPolicy {
    pub resume_on_limit: bool,
    pub compact_before_limit: bool,
    pub compact_at_utilisation: Option<f64>,
}

/// Parses [`SupervisePoolPolicy`] from `global_config["pools"]` for `pool_name`.
#[must_use]
pub fn parse_supervise_pool_policy(
    pools_val: Option<&Value>,
    pool_name: &str,
) -> Option<SupervisePoolPolicy> {
    let obj = pools_val?.as_object()?.get(pool_name)?.as_object()?;
    let resume_on_limit = obj
        .get("resumeOnLimit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let compact_before_limit = obj
        .get("compactBeforeLimit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let compact_at_utilisation = obj
        .get("compactAtUtilisation")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite());
    Some(SupervisePoolPolicy {
        resume_on_limit,
        compact_before_limit,
        compact_at_utilisation,
    })
}

/// Returns `true` when `policy.resume_on_limit` is enabled and `passthrough` starts an interactive
/// Claude session rather than a subcommand (`supervisesLaunch`).
#[must_use]
pub fn supervises_launch(policy: Option<&SupervisePoolPolicy>, passthrough: &[String]) -> bool {
    policy.is_some_and(|p| p.resume_on_limit) && !is_claude_subcommand(passthrough)
}

/// Staged settings file handle with idempotent removal (`stageSupervisedSettings`).
pub struct StagedSupervisedSettings {
    pub file: String,
    fs: Arc<dyn FarmFs + Send + Sync>,
    released: std::sync::atomic::AtomicBool,
}

impl StagedSupervisedSettings {
    /// Removes the temporary settings file idempotently.
    pub fn release(&self) {
        if !self
            .released
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            // Named for a launcher that has gone once this one ends, and holding nothing but hook commands.
            let _ = self.fs.remove_recursive(&self.file);
        }
    }
}

impl Drop for StagedSupervisedSettings {
    fn drop(&mut self) {
        self.release();
    }
}

/// Stages merged caller+hook `--settings` JSON into a private file (`stageSupervisedSettings`).
///
/// # Errors
///
/// Returns the fault of a file that cannot be written.
pub fn stage_supervised_settings(
    fs: Arc<dyn FarmFs + Send + Sync>,
    paths: &LayoutPaths,
    pool: &str,
    session_id: &str,
    pid: u32,
    contents: &str,
) -> Result<StagedSupervisedSettings, SystemFault> {
    let directory = join_path(&supervise_dir_of(paths, pool), "settings");
    let file = join_path(&directory, &format!("{session_id}.{pid}.json"));
    fs.mkdir_private(&directory)?;
    fs.write_file_private(&file, &format!("{contents}\n"), false)?;
    Ok(StagedSupervisedSettings {
        file,
        fs,
        released: std::sync::atomic::AtomicBool::new(false),
    })
}

/// Preparation callback invoked by the supervisor for the initial launch and every relaunch.
pub type SupervisePrepareFn =
    Arc<dyn Fn(&SupervisedLaunch) -> Result<LaunchPlan, LaunchError> + Send + Sync>;

/// Inputs required by [`run_supervised`] (`RunSupervisedParams`).
pub struct RunSupervisedParams<'a> {
    pub paths: &'a LayoutPaths,
    pub pool: &'a str,
    pub pools: &'a BTreeMap<String, PoolDefinition>,
    pub policy: Option<SupervisePoolPolicy>,
    pub claude_home: &'a str,
    pub home: &'a str,
    pub cwd: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub passthrough: &'a [String],
    pub extra_flags: &'a [String],
    pub prepare: SupervisePrepareFn,
    pub log: &'a dyn LogPort,
    pub stdin_tty: bool,
    pub stdout_tty: bool,
}

/// Orchestrates an interactive TTY supervised Claude session, or returns `Ok(None)` when the
/// launch cannot be supervised and should run normally (`runSupervised`).
///
/// # Errors
///
/// Returns [`LaunchError`] if settings merging, staging, identity resolution, or child execution fails.
pub async fn run_supervised(params: &RunSupervisedParams<'_>) -> Result<Option<i32>, LaunchError> {
    if !params.stdin_tty || !params.stdout_tty {
        return Ok(None);
    }
    if cfg!(windows) {
        params.log.warn(&format!(
            "agent-shim: pool \"{}\" resumes on a spent quota, which needs a POSIX terminal; this launch runs unsupervised",
            params.pool
        ));
        return Ok(None);
    }
    if params.extra_flags.iter().any(|t| t == "--") {
        params.log.warn(&format!(
            "agent-shim: pool \"{}\" cannot supervise a launch whose extra flags end option parsing",
            params.pool
        ));
        return Ok(None);
    }

    let farm_fs: Arc<dyn FarmFs + Send + Sync> = Arc::new(RealFarmFs::new());
    let first_outcome = initial_conversation_of(params.passthrough, &random_uuid_v4, &|| {
        latest_conversation_id(&*farm_fs, params.claude_home, params.cwd)
    })
    .map_err(|fault| LaunchError::Io(fault.to_string()))?;
    let (session_id, conversation) = match first_outcome {
        InitialConversationOutcome::Unsupervisable { reason } => {
            params.log.warn(&format!(
                "agent-shim: pool \"{}\" resumes on a spent quota, but this launch runs unsupervised: {reason}",
                params.pool
            ));
            return Ok(None);
        }
        InitialConversationOutcome::Supervisable {
            session_id,
            conversation,
        } => (session_id, conversation),
    };

    let entrypoint_sha256 = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .map(|bytes| hex(&sha256(&bytes)));
    if entrypoint_sha256.is_none() {
        params
            .log
            .warn("agent-shim: could not fingerprint the supervisor entrypoint");
    }

    let pid = std::process::id();
    let shared_log: Arc<dyn LogPort> = Arc::new(crate::launcher::StdioLogPort::detect());
    let lifecycle = create_lifecycle_recorder(LifecycleRecorderParams {
        fs: farm_fs.clone(),
        logs_dir: params.paths.logs_dir.clone(),
        file_id: random_uuid_v4(),
        session_id: session_id.clone(),
        supervisor_pid: pid,
        supervisor_version: env!("CARGO_PKG_VERSION").to_owned(),
        entrypoint_sha256_at_start: entrypoint_sha256,
        now_ms: Arc::new(now_epoch_ms),
        log: Arc::clone(&shared_log),
    });

    let mark_settings = mark_hooks_settings(
        &current_binary_invocation(),
        &params.paths.root,
        params.pool,
        &session_id,
    );
    let mut settings_args = Vec::with_capacity(params.extra_flags.len() + params.passthrough.len());
    settings_args.extend_from_slice(params.extra_flags);
    settings_args.extend_from_slice(params.passthrough);
    let combined_settings = if has_settings_argument(&settings_args) {
        let cwd_path = PathBuf::from(params.cwd);
        let farm_ref = &*farm_fs;
        Some(
            combine_caller_settings(&settings_args, &mark_settings, &|name| {
                let resolved = cwd_path.join(name);
                farm_ref.read_file_utf8(&resolved.to_string_lossy())
            })
            .map_err(LaunchError::refused)?,
        )
    } else {
        None
    };

    let plugin = Arc::new(
        stage_session_control_plugin(None, Some(pid), Some(&real_is_pid_running))
            .map_err(LaunchError::Io)?,
    );

    let policy = params.policy.unwrap_or_default();
    let watch_transcript = policy.compact_before_limit;
    let compaction = if policy.compact_before_limit {
        let fs_hooks = farm_fs.clone();
        let paths_hooks = params.paths.clone();
        let pool_hooks = params.pool.to_owned();
        let controller: Arc<dyn CompactionController> =
            Arc::new(create_compaction_deps(CompactionWiring {
                paths: params.paths.clone(),
                fs: farm_fs.clone(),
                pool: params.pool.to_owned(),
                compact_at_utilisation: policy.compact_at_utilisation,
                pid,
                token_fn: Arc::new(next_token),
                now_ms: Arc::new(now_epoch_ms),
                is_running: Arc::new(real_is_pid_running),
                sleep_u64: Arc::new(sleep_sync_u64),
                hooks_finished: Arc::new(move |session, state| {
                    if hooks_pending(&*fs_hooks, &paths_hooks, &pool_hooks, &session.session_id)? {
                        return Ok(false);
                    }
                    let conv_id = state
                        .conversation_id
                        .as_deref()
                        .unwrap_or(&session.session_id);
                    let Some(transcript) = state.transcript_path.as_deref() else {
                        return Ok(false);
                    };
                    Ok(fs_hooks
                        .read_file_utf8(transcript)?
                        .is_some_and(|text| stop_hooks_finished(&text, conv_id, &state.at)))
                }),
                compact: create_real_compactor(
                    params.paths.clone(),
                    params.env.clone(),
                    params.home.to_owned(),
                ),
            }));
        let plugin_ready = Arc::clone(&plugin);
        let plugin_compact = Arc::clone(&plugin);
        Some(SupervisorCompaction {
            controller,
            live: Some(LiveCompactionPort {
                ready: Arc::new(move || session_control_ready(&plugin_ready.paths)),
                compact: Arc::new(move |conversation_id, abort| {
                    let p = Arc::clone(&plugin_compact);
                    Box::pin(async move {
                        compact_in_session(
                            &p.paths,
                            &conversation_id,
                            SessionControlRequestOptions {
                                abort,
                                expires_in_ms: COMPACT_TIMEOUT_MS,
                                now_ms: None,
                                poll_ms: None,
                            },
                            None,
                        )
                        .await
                    })
                }),
            }),
        })
    } else {
        None
    };

    let mover_deps = Arc::new(MoverDeps {
        paths: params.paths.clone(),
        config_fs: Arc::new(RealConfigFs),
        farm_fs: farm_fs.clone(),
        pool: params.pool.to_owned(),
        pools: params.pools.clone(),
        cwd: params.cwd.to_owned(),
        pid,
        token_fn: Arc::new(next_token),
        now_ms: Arc::new(now_epoch_ms),
        is_running: Arc::new(real_is_pid_running),
        sleep_u64: Arc::new(sleep_sync_u64),
        sleep_f64: Arc::new(sleep_sync),
        pick_member: Arc::new(resolve_pool_launch),
        log: Arc::clone(&shared_log),
    });
    let mover = Arc::new(create_mover(Arc::clone(&mover_deps)));
    let identity_mover = Arc::new(create_identity_mover(mover_deps));

    let staged_settings = combined_settings
        .map(|contents| {
            stage_supervised_settings(
                farm_fs.clone(),
                params.paths,
                params.pool,
                &session_id,
                pid,
                &contents,
            )
        })
        .transpose()
        .map_err(|fault| LaunchError::Io(fault.to_string()))?;

    let first_launch = match staged_settings {
        Some(ref staged) => SupervisedLaunch {
            session_id: session_id.clone(),
            conversation_id: None,
            conversation: Some(conversation),
            member: None,
            from: None,
            model: None,
            settings: None,
            settings_file: Some(staged.file.clone()),
        },
        None => SupervisedLaunch {
            session_id: session_id.clone(),
            conversation_id: None,
            conversation: Some(conversation),
            member: None,
            from: None,
            model: None,
            settings: Some(mark_settings),
            settings_file: None,
        },
    };

    let prepare_fn = Arc::clone(&params.prepare);
    let plugin_for_prepare = Arc::clone(&plugin);
    let paths_owned = params.paths.clone();
    let pool_owned = params.pool.to_owned();
    let cwd_owned = params.cwd.to_owned();
    let env_owned = params.env.clone();
    let home_owned = params.home.to_owned();

    let watch_port: Arc<dyn DirectoryWatchPort> = Arc::new(RealDirectoryWatchPort);

    let deps = SupervisorDeps {
        pool: pool_owned.clone(),
        cwd: cwd_owned.clone(),
        lifecycle: Some(lifecycle),
        pid,
        prepare: Arc::new(move |next_launch| {
            let mut plan = prepare_fn(next_launch)?;
            let _ = std::fs::remove_file(&plugin_for_prepare.paths.ready);
            plan.args = with_session_control_plugin(&plan.args, plugin_for_prepare.directory());
            Ok(plan)
        }),
        spawn: Arc::new(RealSupervisedSpawnPort),
        signals: Arc::new(RealSignalPort),
        timer: Arc::new(RealTimerPort),
        watch_changes: {
            let p_watch = paths_owned.clone();
            let pool_watch = pool_owned.clone();
            let sid_watch = session_id.clone();
            let fs_watch = farm_fs.clone();
            let log_watch = Arc::clone(&shared_log);
            let plugin_watch = Arc::clone(&plugin);
            let wp = Arc::clone(&watch_port);
            Arc::new(
                move |identity: &str, on_change: Arc<dyn Fn() + Send + Sync>| {
                    let stop_plugin = wp
                        .watch_existing_directory(
                            plugin_watch.directory(),
                            Box::new(|filename| filename == "ready.json"),
                            "the control plugin",
                            &*log_watch,
                            Arc::clone(&on_change),
                        )
                        .ok();
                    let stop_snapshot = wp.watch_directory(
                        &p_watch.usage_snapshots_dir,
                        {
                            let snap_name = format!("{identity}.json");
                            Box::new(move |filename| filename == snap_name)
                        },
                        &format!("{identity}'s usage"),
                        &*log_watch,
                        Arc::clone(&on_change),
                    );
                    let stop_session = watch_session_files(
                        WatchSessionFilesParams {
                            paths: p_watch.clone(),
                            pool: pool_watch.clone(),
                            session_id: sid_watch.clone(),
                            watch_transcript,
                            fs: Arc::clone(&fs_watch),
                            log: Arc::clone(&log_watch),
                            watch: Arc::clone(&wp),
                        },
                        Arc::clone(&on_change),
                    );
                    if session_control_ready(&plugin_watch.paths) {
                        let cb = Arc::clone(&on_change);
                        drop(tokio::spawn(async move {
                            cb();
                        }));
                    }
                    Box::new(move || {
                        if let Some(stop) = stop_plugin {
                            stop();
                        }
                        stop_snapshot();
                        stop_session();
                    })
                },
            )
        },
        quota_hit: {
            let fs_q = farm_fs.clone();
            let p_q = paths_owned.clone();
            Arc::new(move |identity, sid, since_ms| {
                quota_hit_of(&*fs_q, &p_q, identity, sid, since_ms, now_epoch_ms())
            })
        },
        decide_move: {
            let p_m = paths_owned.clone();
            let cwd_m = cwd_owned.clone();
            let env_m = env_owned.clone();
            let home_m = home_owned.clone();
            let pool_m = pool_owned.clone();
            let log_m = Arc::clone(&shared_log);
            let mover_fn = Arc::clone(&mover);
            Arc::new(move |request| {
                let p = p_m.clone();
                let c = cwd_m.clone();
                let e = env_m.clone();
                let h = home_m.clone();
                let pl = pool_m.clone();
                let l = Arc::clone(&log_m);
                let mf = Arc::clone(&mover_fn);
                Box::pin(async move {
                    let warn_log = Arc::new(move |line: &str| {
                        l.warn(line);
                    });
                    refresh_pools(&p, &c, &e, &h, &[pl], None, warn_log)
                        .await
                        .map_err(|error| error.to_string())?;
                    mf(&request)
                })
            })
        },
        claim_model_move: {
            let fs_c = farm_fs.clone();
            let p_c = paths_owned.clone();
            Arc::new(move |sid| {
                let found =
                    read_model_move(&*fs_c, &p_c, sid).map_err(|fault| fault.to_string())?;
                let Some(req) = found else {
                    return Ok(None);
                };
                remove_model_move(&*fs_c, &p_c, sid).map_err(|fault| fault.to_string())?;
                Ok(Some(ClaimedModelMove {
                    to: req.to,
                    model: req.model,
                }))
            })
        },
        decide_remodel: Arc::new(move |req| identity_mover(req)),
        watch_model_moves: {
            let p_w = paths_owned.clone();
            let wp = Arc::clone(&watch_port);
            let l_w = Arc::clone(&shared_log);
            Some(Arc::new(move |on_change| {
                wp.watch_directory(
                    &p_w.model_moves_dir,
                    Box::new(|_| true),
                    "the model-move requests",
                    &*l_w,
                    on_change,
                )
            }))
        },
        context_tokens: {
            let fs_t = farm_fs.clone();
            let p_t = paths_owned.clone();
            let pool_t = pool_owned.clone();
            let launch_sid = session_id.clone();
            Arc::new(move |conv_id| {
                read_supervised_context_tokens(&*fs_t, &p_t, &pool_t, &launch_sid, conv_id)
                    .map_err(|fault| fault.to_string())
            })
        },
        current_conversation_id: {
            let fs_conv = farm_fs.clone();
            let p_conv = paths_owned.clone();
            let pool_conv = pool_owned.clone();
            Arc::new(move |sid| {
                current_conversation(&*fs_conv, &p_conv, &pool_conv, sid)
                    .map_err(|fault| fault.to_string())
            })
        },
        compaction,
        register: {
            let fs_r = farm_fs.clone();
            let p_r = paths_owned.clone();
            let pool_r = pool_owned.clone();
            let dir_r = plugin.directory().to_owned();
            Arc::new(move |session| {
                register_supervised(&*fs_r, &p_r, session).map_err(|fault| fault.to_string())?;
                write_session_control(
                    &*fs_r,
                    &p_r,
                    &pool_r,
                    &session.session_id,
                    &SessionControl {
                        pid: session.pid,
                        directory: dir_r.clone(),
                    },
                )
                .map_err(|fault| fault.to_string())
            })
        },
        unregister: {
            let fs_u = farm_fs.clone();
            let p_u = paths_owned.clone();
            let pool_u = pool_owned.clone();
            Arc::new(move |sid| {
                // An entry left behind names a launcher that has gone, which whoever lists the pool next removes.
                let _ = unregister_supervised(&*fs_u, &p_u, &pool_u, sid);
            })
        },
        reset_terminal: Arc::new(reset_terminal),
        now_ms: Arc::new(now_epoch_ms),
        log: shared_log,
        name_of: {
            let paths = params.paths.clone();
            Arc::new(move |id| {
                let records = identity_records(&RealConfigFs, &paths)?;
                Ok(records
                    .into_iter()
                    .find(|c| c.id == id)
                    .map(|c| c.name.unwrap_or(c.id)))
            })
        },
    };

    let code = supervise(&deps, first_launch).await?;
    if let Some(staged) = staged_settings {
        staged.release();
    }
    plugin.release();
    Ok(Some(code))
}
