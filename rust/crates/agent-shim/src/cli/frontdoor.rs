//! CLI handler for `agent-shim frontdoor status|restart|start` matching `src/frontdoor/commands.ts`, `frontdoorStartCommand.ts` and `status.ts`; `rc` is in [`super::rc`].

use agent_shim_core::doctor::checks::FrontDoorListenerKind;
use agent_shim_core::stores::read_global_config;
use agent_shim_door::control_api::UpdateCheckError;
use agent_shim_door::control_api::{
    FrontDoorListenerReading, FrontDoorStatus, collect_front_door_status,
    format_front_door_listeners, format_front_door_status,
};
use agent_shim_door::ensure::{RestartFrontDoorResult, StartFrontDoorResult};
use agent_shim_door::headroom_routing::{HeadroomSocketTarget, RealHeadroomSocketTrust};
use agent_shim_door::provider_route::DoorConfigFs;
use agent_shim_door::real_port::{
    default_spawn_supervisor, read_front_door_listeners, real_front_door_listener_probes,
    real_is_process_running, real_restart_front_door, real_start_front_door, run_async_sync,
    spawn_detached_self,
};
use agent_shim_door::replacement::RequestedReplacementReason;
use agent_shim_door::runtime::{
    FrontDoorRuntimeConfig, FrontDoorRuntimeHooks, run_front_door_daemon,
};
use agent_shim_door::state::RealDoorFs;
use serde_json::{Map, Value, json};

use crate::headroom::HEADROOM_SUPERVISOR_ARGUMENT;
use crate::parse::Parsed;
use crate::supervise::control::{door_launched_rc_lookup, door_supervised_rc_lookup};
use crate::update::commands::check_for_update;
use crate::update::self_update::UpdateError;

use super::error::CliError;
use super::format::{CliContext, print_json};
use super::rc::handle_rc;
use agent_shim_host::is_time_zone;
use std::path::Path;
use std::sync::Arc;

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
        ..FrontDoorRuntimeHooks::default()
    }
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
/// Returns [`CliError::Failure`] when a door cannot be started or replaced, and whatever an `rc` verb refuses. `status` never fails: every file it reads is reported in the status, not refused.
pub fn handle_frontdoor(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    match parsed.path.get(2).copied() {
        Some("restart") => restart(parsed, ctx),
        Some("start") => start(parsed, ctx),
        Some("rc") => handle_rc(parsed, ctx),
        _ => {
            status(parsed, ctx);
            Ok(())
        }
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

fn status(parsed: &Parsed, ctx: &mut CliContext<'_>) {
    let status = collect_front_door_status(
        &RealDoorFs,
        &RealHeadroomSocketTrust,
        &ctx.paths,
        &real_is_process_running,
    );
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
}
