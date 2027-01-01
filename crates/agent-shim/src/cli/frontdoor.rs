//! CLI handler for `agent-shim frontdoor status|restart|start`; `rc` is in [`super::rc`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_shim_core::doctor::checks::FrontDoorListenerKind;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::identity_id_of;
use agent_shim_core::stores::pools::read_pools;
use agent_shim_core::stores::read_global_config;
use agent_shim_core::usage::pool_pick::load_pool_members;
use agent_shim_door::capture::append_door_log;
use agent_shim_door::control_api::{BoxFuture, DoorApiError, UpdateCheckError};
use agent_shim_door::control_api::{
    FrontDoorListenerReading, FrontDoorStatus, collect_front_door_status,
    format_front_door_listeners, format_front_door_status,
};
use agent_shim_door::ensure::{RestartFrontDoorResult, StartFrontDoorResult};
use agent_shim_door::headroom_routing::{HeadroomSocketTarget, RealHeadroomSocketTrust};
use agent_shim_door::provider_route::{
    AccountMovesFn, DoorConfigFs, LocalStateFault, ModelTargetsFn,
};
use agent_shim_door::real_port::{
    default_spawn_supervisor, read_front_door_listeners, real_front_door_listener_probes,
    real_is_process_running, real_restart_front_door, real_start_front_door, run_async_sync,
    spawn_detached_self,
};
use agent_shim_door::replacement::RequestedReplacementReason;
use agent_shim_door::runtime::{
    CheckReportFn, DoctorReportFn, FrontDoorRuntimeConfig, FrontDoorRuntimeHooks,
    RefreshPoolUsageFn, ResolveLaunchFn, run_front_door_daemon,
};
use agent_shim_door::state::RealDoorFs;
use agent_shim_host::is_time_zone;
use agent_shim_host::tty_prompts::TtyPrompts;
use serde_json::{Map, Value, json};

use crate::headroom::HEADROOM_SUPERVISOR_ARGUMENT;
use crate::launcher::LaunchError;
use crate::launcher::claude::resolve_launch_at;
use crate::launcher::pool::{real_anthropic_usage_refresher, refresh_stale_pool_members};
use crate::launcher::provider::offered_target_refs;
use crate::launcher::real_ports::{
    RealConfigFs, RealCredentialCachePort, RealFarmFs, now_epoch_ms,
};
use crate::parse::Parsed;
use crate::supervise::control::{door_launched_rc_lookup, door_supervised_rc_lookup};
use crate::supervise::ports::real_running_among_set;
use crate::supervise::registry::request_account_move;
use crate::update::commands::check_for_update;
use crate::update::self_update::UpdateError;

use super::check::{CheckRequest, collect_check_report, live_check_ports};
use super::doctor::{collect_doctor_report, live_doctor_ports};
use super::error::CliError;
use super::format::{CliContext, CliIo, print_json};
use super::rc::handle_rc;

/// The status as `--json` prints it: the collected read-only status, then the listeners the command probed itself.
fn status_json(status: &FrontDoorStatus, listeners: &[FrontDoorListenerReading]) -> Value {
    let mut object = Map::new();
    object.insert("state".to_owned(), status.state.to_json());
    object.insert("supervisorAlive".to_owned(), json!(status.supervisor_alive));
    object.insert("draining".to_owned(), json!(status.draining));
    let sessions: Vec<Value> = status
        .sessions
        .iter()
        .map(|session| {
            let mut entry = Map::new();
            entry.insert("pid".to_owned(), json!(session.pid));
            entry.insert("startedAt".to_owned(), json!(session.started_at));
            if let Some(supervisor_pid) = session.supervisor_pid {
                entry.insert("supervisorPid".to_owned(), json!(supervisor_pid));
            }
            entry.insert("alive".to_owned(), json!(session.alive));
            Value::Object(entry)
        })
        .collect();
    object.insert("sessions".to_owned(), Value::Array(sessions));
    match &status.headroom_socket {
        None => {}
        Some(HeadroomSocketTarget::SocketPath(path)) => {
            object.insert("headroomSocket".to_owned(), json!({ "socketPath": path }));
        }
        Some(HeadroomSocketTarget::Refused(reason)) => {
            object.insert("headroomSocket".to_owned(), json!({ "refused": reason }));
        }
    }
    object.insert("logPath".to_owned(), json!(status.log_path));
    object.insert("logExists".to_owned(), json!(status.log_exists));
    let readings: Vec<Value> = listeners
        .iter()
        .map(|reading| {
            let mut entry = Map::new();
            entry.insert(
                "listener".to_owned(),
                json!(match reading.listener {
                    FrontDoorListenerKind::Provider => "provider",
                    FrontDoorListenerKind::Connect => "connect",
                }),
            );
            entry.insert("port".to_owned(), json!(reading.port));
            entry.insert("ok".to_owned(), json!(reading.ok));
            if let Some(reason) = &reading.reason {
                entry.insert("reason".to_owned(), json!(reason));
            }
            entry.insert("elapsedMs".to_owned(), json!(reading.elapsed_ms));
            Value::Object(entry)
        })
        .collect();
    object.insert("listeners".to_owned(), Value::Array(readings));
    Value::Object(object)
}

/// What the door cannot do from its own crate, as the command line wires it.
fn door_hooks(ctx: &CliContext<'_>, idle_shutdown_minutes: Option<u64>) -> FrontDoorRuntimeHooks {
    let paths = ctx.paths.clone();
    let version = ctx.version.clone();
    FrontDoorRuntimeHooks {
        version: Some(ctx.version.clone()),
        enable_keepers: true,
        idle_shutdown_minutes,
        supervised_rc_lookup: Some(door_supervised_rc_lookup(ctx.paths.clone())),
        launched_rc_lookup: Some(door_launched_rc_lookup(ctx.paths.clone())),
        spawn_headroom_supervisor: Some(Arc::new(|layout| {
            spawn_detached_self(
                layout,
                &[HEADROOM_SUPERVISOR_ARGUMENT],
                Path::new(&layout.headroom_log_path),
            )
            .map_err(std::io::Error::other)
        })),
        check_for_update: Some(Arc::new(move || {
            let paths = paths.clone();
            let version = version.clone();
            Box::pin(async move {
                // The check's ports are not `Send`, so it runs on a thread of its own.
                tokio::task::spawn_blocking(move || {
                    run_async_sync(move || async move { check_for_update(&paths, &version).await })
                })
                .await
                .map_err(|error| UpdateCheckError::Internal(error.to_string()))?
                .map(|report| report.to_json())
                .map_err(|error| match error {
                    UpdateError::Channel(message) => UpdateCheckError::Channel(message),
                    UpdateError::Conflict(message) => UpdateCheckError::Conflict(message),
                    UpdateError::Download(message) => UpdateCheckError::Download(message),
                    other => UpdateCheckError::Internal(other.to_string()),
                })
            })
        })),
        resolve_launch: Some(resolve_launch_hook(ctx)),
        check_report: Some(check_report_hook(ctx)),
        doctor_report: Some(doctor_report_hook(ctx)),
        refresh_pool_usage: Some(refresh_pool_usage_hook(ctx)),
        model_targets: Some(model_targets_hook(ctx)),
        account_moves: Some(account_moves_hook(ctx)),
        credential_cache: Some(Arc::new(RealCredentialCachePort::new(ctx.paths.clone()))),
        ..FrontDoorRuntimeHooks::default()
    }
}

fn model_targets_hook(ctx: &CliContext<'_>) -> ModelTargetsFn {
    let paths = ctx.paths.clone();
    let env = ctx.env.clone();
    let home = ctx.home.to_string_lossy().into_owned();
    Arc::new(move || offered_target_refs(Arc::new(RealDoorFs), &paths, &env, &home))
}

/// Leaves the request the session's supervisor moves it by. False when no supervisor watches the session or the name is no identity's.
fn account_moves_hook(ctx: &CliContext<'_>) -> AccountMovesFn {
    let paths = ctx.paths.clone();
    Arc::new(move |session_id, to, model| {
        let paths = paths.clone();
        Box::pin(async move {
            // The move's ports are not `Send`, so it runs on a thread of its own.
            tokio::task::spawn_blocking(move || {
                run_async_sync(move || async move {
                    let mut running_among =
                        |pids: Vec<u32>| async move { real_running_among_set(&pids) };
                    request_account_move(
                        &RealFarmFs::new(),
                        &RealConfigFs,
                        &paths,
                        &mut running_among,
                        &|name| identity_id_of(&RealConfigFs, &paths, name),
                        &now_epoch_ms,
                        &session_id,
                        &to,
                        &model,
                    )
                    .await
                })
            })
            .await
            .unwrap_or_else(|panicked| std::panic::resume_unwind(panicked.into_panic()))
            .map_err(|error| LocalStateFault::from_config_error(&error))
        })
    })
}

/// A pool member that has made no request lately has no current quota for a launch to rank on, so the door asks about stale members itself.
fn refresh_pool_usage_hook(ctx: &CliContext<'_>) -> RefreshPoolUsageFn {
    let paths = ctx.paths.clone();
    let log_paths = ctx.paths.clone();
    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |line| {
        append_door_log(
            &log_paths,
            &format!("frontdoor {}: {line}", std::process::id()),
        );
    });
    // One refresher for the door's life: it remembers which identities it failed to ask about.
    let refresher = Arc::new(real_anthropic_usage_refresher(
        ctx.paths.clone(),
        ctx.cwd.to_string_lossy().into_owned(),
        ctx.env.clone(),
        ctx.home.to_string_lossy().into_owned(),
        Arc::clone(&log),
    ));
    Arc::new(move || {
        let paths = paths.clone();
        let log = Arc::clone(&log);
        let refresher = Arc::clone(&refresher);
        Box::pin(async move {
            // A configuration this door cannot read is logged each time and never ends the process.
            let pools = match read_pools(&RealConfigFs, &paths, &is_time_zone) {
                Ok(pools) => pools,
                Err(error) => {
                    log(&format!("pool usage refresh failed: {error}"));
                    return;
                }
            };
            let names: Vec<String> = pools.keys().cloned().collect();
            let id_of = |name: &str| identity_id_of(&RealConfigFs, &paths, name);
            let members = |identities: &[String]| {
                load_pool_members(
                    &RealConfigFs,
                    &paths,
                    identities,
                    now_epoch_ms(),
                    &id_of,
                    None,
                )
            };
            let refresh = refresh_stale_pool_members(&names, &pools, &members, &refresher);
            if let Err(error) = refresh.await {
                log(&format!("pool usage refresh failed: {error}"));
            }
        })
    })
}

/// What a command collects its report from, taken out of the command that started the door so a request can build the same context.
#[derive(Clone)]
struct DoorCommandContext {
    paths: LayoutPaths,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    home: PathBuf,
    version: String,
}

impl DoorCommandContext {
    fn of(ctx: &CliContext<'_>) -> Self {
        Self {
            paths: ctx.paths.clone(),
            env: ctx.env.clone(),
            cwd: ctx.cwd.clone(),
            home: ctx.home.clone(),
            version: ctx.version.clone(),
        }
    }

    /// Runs `collect` with that context off the door's loop, since it reads files, spawns commands and probes listeners.
    fn collect<T: Send + 'static>(
        &self,
        collect: impl FnOnce(&CliContext<'_>) -> Result<T, CliError> + Send + 'static,
    ) -> BoxFuture<'static, Result<T, String>> {
        let this = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut prompts = TtyPrompts;
                let ctx = CliContext {
                    paths: this.paths,
                    env: this.env,
                    cwd: this.cwd,
                    home: this.home,
                    version: this.version,
                    is_interactive: false,
                    prompts: &mut prompts,
                    io: CliIo::stdio(),
                };
                collect(&ctx).map_err(|error| error.to_string())
            })
            .await
            .map_err(|_| "Internal server error".to_owned())?
        })
    }
}

fn check_report_hook(ctx: &CliContext<'_>) -> CheckReportFn {
    let context = DoorCommandContext::of(ctx);
    Arc::new(move |path, identity| {
        context.collect(move |ctx| {
            let request = CheckRequest {
                agent: None,
                identity: identity.as_deref(),
                path: Some(&path),
            };
            collect_check_report(ctx, &request, &live_check_ports())
        })
    })
}

fn doctor_report_hook(ctx: &CliContext<'_>) -> DoctorReportFn {
    let context = DoorCommandContext::of(ctx);
    Arc::new(move || context.collect(|ctx| collect_doctor_report(ctx, &live_doctor_ports())))
}

/// The door's `launch.resolve`: the launcher's own decision for the caller's directory, arguments and environment. A refusal is the caller's described launch being impossible, answered with the launcher's message.
fn resolve_launch_hook(ctx: &CliContext<'_>) -> ResolveLaunchFn {
    let paths = ctx.paths.clone();
    let host_env = ctx.env.clone();
    Arc::new(move |cwd, argv, env| {
        let paths = paths.clone();
        let host_env = host_env.clone();
        Box::pin(async move {
            // It reads files and may run `git` and a Keychain probe, which must not hold the door's loop.
            let resolved = tokio::task::spawn_blocking(move || {
                resolve_launch_at(&paths, &host_env, &cwd, &env, &argv)
            })
            .await
            .map_err(|_| DoorApiError::internal_error("Internal server error"))?;
            match resolved {
                Ok((resolution, warnings)) => Ok(resolution.to_json(&warnings)),
                Err(LaunchError::Io(_)) => {
                    Err(DoorApiError::internal_error("Internal server error"))
                }
                Err(error) => Err(DoorApiError::bad_request(error.to_string())),
            }
        })
    })
}

/// Runs `__frontdoor-supervisor`: serves the routing listeners until the door retires.
///
/// # Errors
///
/// Returns [`CliError::Failure`] when the door cannot be assembled or started, and the door's own status when it exits with one.
pub fn serve_front_door(ctx: &CliContext<'_>) -> Result<(), CliError> {
    let fs = DoorConfigFs(Arc::new(RealDoorFs));
    let configured = read_global_config(&fs, &ctx.paths, &is_time_zone)?.and_then(|config| {
        config
            .value
            .get("frontdoor")?
            .get("idleShutdownMinutes")?
            .as_u64()
    });
    let config = FrontDoorRuntimeConfig {
        paths: ctx.paths.clone(),
        home_dir: ctx.home.clone(),
        env: ctx.env.clone(),
        hooks: door_hooks(ctx, configured),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::Failure(error.to_string()))?;
    match runtime
        .block_on(run_front_door_daemon(config))
        .map_err(CliError::Failure)?
    {
        0 => Ok(()),
        code => Err(CliError::SilentExit(u8::try_from(code).unwrap_or(1))),
    }
}

/// Runs an `agent-shim frontdoor` command.
///
/// # Errors
///
/// Returns [`CliError::Failure`] when a door cannot be started or replaced, and whatever an `rc` verb refuses. `status` fails only when a directory it lists cannot be read; a file it cannot use is reported in the status.
pub fn handle_frontdoor(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    match parsed.path.get(2).copied() {
        Some("restart") => restart(parsed, ctx),
        Some("start") => start(parsed, ctx),
        Some("rc") => handle_rc(parsed, ctx),
        _ => status(parsed, ctx),
    }
}

fn restart(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let result = real_restart_front_door(
        &ctx.paths,
        default_spawn_supervisor(),
        RequestedReplacementReason::RestartCommand,
    )
    .map_err(|error| CliError::Failure(error.to_string()))?;
    if parsed.flag("json") {
        let report = match result {
            RestartFrontDoorResult::NotRunning => json!({ "action": "not-running" }),
            RestartFrontDoorResult::Restarted { previous_pid, pid } => {
                json!({ "action": "restarted", "previousPid": previous_pid, "pid": pid })
            }
        };
        print_json(&mut ctx.io, &report);
        return Ok(());
    }
    ctx.io.out_line(&match result {
        RestartFrontDoorResult::NotRunning => {
            "no front door is serving; nothing to restart".to_owned()
        }
        RestartFrontDoorResult::Restarted { previous_pid, pid } => {
            format!("front door restarted: pid {previous_pid} -> {pid}")
        }
    });
    Ok(())
}

fn start(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let result = real_start_front_door(&ctx.paths, default_spawn_supervisor())
        .map_err(|error| CliError::Failure(error.to_string()))?;
    let (action, words, pid) = match result {
        StartFrontDoorResult::AlreadyRunning { pid } => ("already-running", "already running", pid),
        StartFrontDoorResult::Started { pid } => ("started", "started", pid),
    };
    if parsed.flag("json") {
        print_json(&mut ctx.io, &json!({ "action": action, "pid": pid }));
    } else {
        ctx.io.out_line(&format!("front door {words}: pid {pid}"));
    }
    Ok(())
}

fn status(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let status = collect_front_door_status(
        &RealDoorFs,
        &RealHeadroomSocketTrust,
        &ctx.paths,
        &real_is_process_running,
    )
    .map_err(|err| CliError::Failure(format!("could not read the front door's status: {err}")))?;
    // Probed here and not in the collected status: the collection is read-only and shared with the door's own typed API, while this is the command asking the listeners themselves whether they accept.
    let listeners = read_front_door_listeners(
        &status.state,
        status.supervisor_alive,
        &real_front_door_listener_probes(ctx.paths.clone()),
    );
    if parsed.flag("json") {
        print_json(&mut ctx.io, &status_json(&status, &listeners));
    } else {
        for line in format_front_door_status(&status, &ctx.paths.frontdoor_ca_cert_file)
            .into_iter()
            .chain(format_front_door_listeners(&listeners))
        {
            ctx.io.out_line(&line);
        }
    }
    Ok(())
}
