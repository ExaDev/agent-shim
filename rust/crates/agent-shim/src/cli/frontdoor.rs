//! CLI handler for `agent-shim frontdoor status` matching `src/frontdoor/commands.ts` and `src/frontdoor/status.ts`.

use agent_shim_core::doctor::checks::FrontDoorListenerKind;
use agent_shim_door::control_api::{
    FrontDoorListenerReading, FrontDoorStatus, collect_front_door_status,
    format_front_door_listeners, format_front_door_status,
};
use agent_shim_door::headroom_routing::{HeadroomSocketTarget, RealHeadroomSocketTrust};
use agent_shim_door::real_port::{
    read_front_door_listeners, real_front_door_listener_probes, real_is_process_running,
};
use agent_shim_door::state::RealDoorFs;
use serde_json::{Map, Value, json};

use crate::parse::Parsed;

use super::error::CliError;
use super::format::{CliContext, print_json};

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

/// Runs `agent-shim frontdoor status [--json]`. Returns `Ok(false)` for `frontdoor restart` and `frontdoor rc`, which act on the serving door and are handed over.
///
/// # Errors
///
/// Never fails: every file it reads is reported in the status, not refused.
pub fn handle_frontdoor(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<bool, CliError> {
    if parsed.path.get(2).copied() != Some("status") {
        return Ok(false);
    }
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
    Ok(true)
}
