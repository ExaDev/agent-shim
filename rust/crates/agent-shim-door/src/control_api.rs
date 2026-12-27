//! Unified front door control plane, Remote Control API, configuration CRUD,
//! agent-tree reads, live event streams, OpenAPI 3.2.0 specification, and
//! bespoke Remote Control HTTP routes.
//!
//! Mirrors `src/frontdoor/{status,rcApi,rcControl,rcEventLogApi,controlApi,configApi,launchApi,lifecycleApi,codexApi,agentTreesApi,eventsApi}.ts`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_shim_core::agents::live_tasks::{LiveTask, MergedAgentTree, merge_live_tasks};
use agent_shim_core::agents::read::SessionSummary;
use agent_shim_core::agents::sessions::SessionView;
use agent_shim_core::check_report::{CheckReport, check_report_to_json, display_base_url};
use agent_shim_core::config_parse::UrlParser;
use agent_shim_core::config_schema::TimeZoneCheck;
use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::credentials::cache::{
    CacheMergeOutcome, CredentialCacheConfig, CredentialCacheRequest, CredentialCacheStore,
    merge_credential_cache,
};
use agent_shim_core::credentials::summarise_credential;
use agent_shim_core::doctor::checks::FrontDoorListenerKind;
use agent_shim_core::doctor::report::{DoctorReport, doctor_report_to_json};
use agent_shim_core::door_api_shapes::{
    DOOR_EVENT_BUFFER_EVENTS, DoorApiShapeId, door_api_schema_json, validate_door_api_input,
    validate_door_api_output,
};
use agent_shim_core::identity_rename::IdentityRenameError;
use agent_shim_core::identity_rename::engine::{
    guard_identity_add_name, guard_identity_remove_name, guard_identity_unfinished,
};
use agent_shim_core::identity_rename::journal::remove_settled_name_renames;
use agent_shim_core::identity_rename::locks::{
    AcquiredLock, LockOptions, LockPorts, acquire_identity_names_lock,
};
use agent_shim_core::launcher_core::flags::checked_proxy_bypass;
use agent_shim_core::launcher_core::identity::pool_name_of;
use agent_shim_core::launcher_core::launch_records::live_launches_on;
use agent_shim_core::launcher_core::lock::{
    AcquireIdentityLockParams, IdentityLockError, acquire_identity_lock,
};
use agent_shim_core::names::is_file_name;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::directory_rules::{
    AddDirectoryRuleOptions, UpdateDirectoryRuleOptions, add_directory_rule, remove_directory_rule,
    require_rule_selector, update_directory_rule,
};
use agent_shim_core::stores::identities::{
    IdentityCredentialChange, REMOVED_STATE, add_identity, identity_cache_key, identity_directory,
    identity_exists, identity_id_of, identity_not_found, list_identities, read_identity,
    remove_identity, set_allow_ambient_credential, set_default_config_profile,
    set_identity_anchors, set_identity_credential, set_identity_label, set_identity_provider,
    set_tool_login, use_identity,
};
use agent_shim_core::stores::pools::{
    PoolChange, PoolPolicy, add_pool, change_pool, read_pools, remove_pool, require_pool,
};
use agent_shim_core::stores::profiles::{
    ProfileChange, StatuslineChange, add_profile, apply_profile_change, list_profile_names,
    read_profile, remove_profile, require_profile_exists, set_profile_metadata,
};
use agent_shim_core::stores::providers::{
    add_provider, list_provider_names, provider_exists, read_provider, remove_provider,
    update_provider,
};
use agent_shim_core::stores::route_overrides::{
    OverrideNames, RouteOverrideScope, override_key_of, override_scope_problem,
    override_target_problem, read_route_overrides, read_route_overrides_for_repair,
    with_route_override, write_route_overrides,
};
use agent_shim_core::stores::{patch_global_config, read_global_config};
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::rate_limit::QuotaWindow;
use agent_shim_core::usage::resets::collect_resets;
use agent_shim_core::usage::store::{list_usage_snapshots, read_usage_log, read_usage_snapshot};
use agent_shim_core::usage::windows::{UsageSnapshot, effective_window};
use agent_shim_host::{is_time_zone, parse_url};
use agent_shim_net::http_client::{
    BoxBody, channel_body, collect_body_bounded, empty_body, full_body,
};
use bytes::Bytes;
use http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, mpsc, watch};

use crate::capability::is_live_capability;
use crate::events::{
    DoorEventHub, RcEventFanout, RcSessionEventCursorExpiredError, RcSessionEventLog,
    RcStreamEvent, follow_rc_session_events,
};
use crate::headroom_routing::{
    HeadroomSocketTarget, HeadroomSocketTrustPorts, verify_headroom_socket,
};
use crate::keepers::read_headroom_state;
use crate::listeners::{PrePipelineHandler, PrePipelineSurface};
use crate::provider_route::DoorConfigFs;
use crate::rc_self_host::DoorFarmFs;
use crate::rest_query;
use crate::state::{
    DoorFs, FrontDoorState, list_draining_front_doors, list_front_door_sessions,
    read_front_door_state,
};

// ===========================================================================
// Public Protocol & OpenAPI Constants
// ===========================================================================

/// Path prefix serving all unified oRPC, REST, SSE, and OpenAPI routes.
pub const RC_ORPC_PATH_PREFIX: &str = "/__agent-shim/orpc";
/// Sub-path under [`RC_ORPC_PATH_PREFIX`] serving the OpenAPI 3.2.0 specification.
pub const RC_OPENAPI_DOC_PATH: &str = "/openapi.json";
/// Path prefix serving the bespoke Remote Control HTTP routes (`src/frontdoor/rcControl.ts`).
pub const CONTROL_PATH_PREFIX: &str = "/__agent-shim/rc";
/// Maximum request body accepted by control API endpoints (10 MiB).
pub const CONTROL_BODY_CAP_BYTES: usize = 10_485_760;

/// OpenAPI operation extension marking a `POST` operation as read-only for MCP permission gating.
pub const READ_ONLY_OPERATION_EXTENSION: &str = "x-agent-shim-read-only";
/// OpenAPI tag for Remote Control procedures.
pub const RC_API_TAG: &str = "remote-control";
/// OpenAPI tag for directive-level Remote Control procedures (`goalSet`, `compactWithInstructions`, `turn`).
pub const RC_DIRECTIVE_TAG: &str = "remote-control-directives";
/// OpenAPI tag for agent-tree session history reads.
pub const SESSION_HISTORY_TAG: &str = "agent-trees";

const USAGE_API_TAG: &str = "usage";
const FRONTDOOR_API_TAG: &str = "frontdoor";
const CHECK_API_TAG: &str = "check";
const DOCTOR_API_TAG: &str = "doctor";
const POOL_API_TAG: &str = "pool";
const UPDATE_API_TAG: &str = "update";
const CODEX_API_TAG: &str = "codex";
const LAUNCH_API_TAG: &str = "launch";
const EVENTS_API_TAG: &str = "events";
const CONFIG_API_TAG: &str = "config";

const REPORT_DESCRIPTION: &str =
    "Collected synchronously against the configuration layout without mutating state.";

const RC_PERMISSION_MODES: [&str; 6] = [
    "default",
    "acceptEdits",
    "bypassPermissions",
    "plan",
    "dontAsk",
    "auto",
];
const RC_CONTEXT_USAGE_DETAILS: [&str; 2] = ["summary", "full"];
const RC_READ_FILE_ENCODINGS: [&str; 2] = ["utf-8", "base64"];

// ===========================================================================
// Front Door Status Collector & Formatters (src/frontdoor/status.ts)
// ===========================================================================

/// Registered launcher entry paired with live PID liveness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontDoorSessionStatus {
    pub pid: u32,
    pub started_at: u64,
    pub supervisor_pid: Option<u32>,
    pub alive: bool,
}

impl FrontDoorSessionStatus {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("pid".to_owned(), Value::from(self.pid));
        obj.insert("startedAt".to_owned(), Value::from(self.started_at));
        obj.insert("alive".to_owned(), Value::Bool(self.alive));
        Value::Object(obj)
    }
}

/// Complete read-only frontdoor status returned by `frontdoor.status` and formatted for CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontDoorStatus {
    pub state: FrontDoorState,
    pub supervisor_alive: bool,
    pub draining: Vec<u32>,
    pub sessions: Vec<FrontDoorSessionStatus>,
    pub headroom_socket: Option<HeadroomSocketTarget>,
    pub log_path: String,
    pub log_exists: bool,
}

impl FrontDoorStatus {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let headroom = self.headroom_socket.as_ref().map(|target| match target {
            HeadroomSocketTarget::SocketPath(p) => json!({ "socketPath": p }),
            HeadroomSocketTarget::Refused(r) => json!({ "refused": r }),
        });
        let mut obj = Map::new();
        obj.insert("state".to_owned(), self.state.to_json());
        obj.insert(
            "supervisorAlive".to_owned(),
            Value::Bool(self.supervisor_alive),
        );
        obj.insert(
            "draining".to_owned(),
            Value::Array(self.draining.iter().copied().map(Value::from).collect()),
        );
        obj.insert(
            "sessions".to_owned(),
            Value::Array(
                self.sessions
                    .iter()
                    .map(FrontDoorSessionStatus::to_json)
                    .collect(),
            ),
        );
        if let Some(hr) = headroom {
            obj.insert("headroomSocket".to_owned(), hr);
        }
        obj.insert("logPath".to_owned(), Value::String(self.log_path.clone()));
        obj.insert("logExists".to_owned(), Value::Bool(self.log_exists));
        Value::Object(obj)
    }
}

/// Live listener probe reading formatted beside [`FrontDoorStatus`].
#[derive(Clone, Debug, PartialEq)]
pub struct FrontDoorListenerReading {
    pub listener: FrontDoorListenerKind,
    pub port: u16,
    pub ok: bool,
    pub elapsed_ms: f64,
    pub reason: Option<String>,
}

/// Resolves and verifies the headroom Unix domain socket target from `headroom/state.json`.
#[must_use]
pub fn headroom_socket_target(
    fs: &dyn DoorFs,
    trust: &dyn HeadroomSocketTrustPorts,
    paths: &LayoutPaths,
) -> Option<HeadroomSocketTarget> {
    // The shared name's record first, then the earlier release's: each is asked for the socket it records, so a record that names none leaves the other to answer.
    let recorded =
        |file: &str| read_headroom_state(fs, Path::new(file)).and_then(|record| record.socket_path);
    let socket_path = recorded(&paths.headroom_state_file)
        .or_else(|| recorded(&paths.headroom_legacy_state_file))
        .map(PathBuf::from)?;
    Some(verify_headroom_socket(&socket_path, trust))
}

/// Collects the front door's read-only status without starting or mutating anything.
#[must_use]
pub fn collect_front_door_status(
    fs: &dyn DoorFs,
    socket_trust: &dyn HeadroomSocketTrustPorts,
    paths: &LayoutPaths,
    is_running: &dyn Fn(u32) -> bool,
) -> FrontDoorStatus {
    let state = read_front_door_state(fs, Path::new(&paths.frontdoor_state_file), false)
        .ok()
        .flatten()
        .unwrap_or_default();
    let supervisor_alive = state.supervisor_pid.is_some_and(is_running);
    let mut draining =
        list_draining_front_doors(fs, Path::new(&paths.frontdoor_draining_dir), is_running);
    draining.sort_unstable();
    let sessions = list_front_door_sessions(fs, Path::new(&paths.frontdoor_sessions_dir));
    let sessions = sessions
        .into_iter()
        .map(|s| FrontDoorSessionStatus {
            pid: s.pid,
            started_at: s.started_at,
            supervisor_pid: s.supervisor_pid,
            alive: is_running(s.pid),
        })
        .collect();
    let headroom_socket = headroom_socket_target(fs, socket_trust, paths);
    let log_path = paths.frontdoor_log_path.clone();
    let log_exists = fs
        .lstat_fingerprint(Path::new(&log_path))
        .ok()
        .flatten()
        .is_some();
    FrontDoorStatus {
        state,
        supervisor_alive,
        draining,
        sessions,
        headroom_socket,
        log_path,
        log_exists,
    }
}

/// Formats [`FrontDoorStatus`] into CLI output lines (`formatFrontDoorStatus`).
#[must_use]
pub fn format_front_door_status(status: &FrontDoorStatus, ca_cert_path: &str) -> Vec<String> {
    let mut lines = Vec::new();
    match status.state.supervisor_pid {
        None => lines.push("supervisor: not running".to_owned()),
        Some(pid) => lines.push(format!(
            "supervisor: pid {pid} ({})",
            if status.supervisor_alive {
                "alive"
            } else {
                "NOT running"
            }
        )),
    }
    match status.state.port {
        None => {
            let suffix = status
                .state
                .last_port
                .map_or_else(String::new, |p| format!(" (next start on 127.0.0.1:{p})"));
            lines.push(format!("front door: not listening{suffix}"));
        }
        Some(port) => lines.push(format!(
            "front door: listening on https://127.0.0.1:{port}, routing /providers/<name> requests"
        )),
    }
    match status.state.connect_port {
        None => {
            let suffix = status
                .state
                .last_connect_port
                .map_or_else(String::new, |p| format!(" (next start on 127.0.0.1:{p})"));
            lines.push(format!("connect surface: not listening{suffix}"));
        }
        Some(port) => lines.push(format!(
            "connect surface: listening on 127.0.0.1:{port}, CA {ca_cert_path}"
        )),
    }
    if !status.draining.is_empty() {
        let joined = status
            .draining
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "draining: {joined} (finishing connections opened before the last restart; each exits when they have ended)"
        ));
    }
    match &status.headroom_socket {
        None => lines.push(
            "headroom hop: the daemon is not serving (sessions asking for headroom fail until it is up)"
                .to_owned(),
        ),
        Some(HeadroomSocketTarget::SocketPath(socket_path)) => {
            lines.push(format!("headroom hop: daemon on unix socket {socket_path}"));
        }
        Some(HeadroomSocketTarget::Refused(reason)) => lines.push(format!(
            "headroom hop: REFUSING the daemon's socket (sessions asking for headroom fail until it is fixed): {reason}"
        )),
    }
    if status.sessions.is_empty() {
        lines.push("sessions: none".to_owned());
    } else {
        let pids = status
            .sessions
            .iter()
            .map(|s| format!("{}{}", s.pid, if s.alive { "" } else { " (dead)" }))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "sessions: {} registered ({pids})",
            status.sessions.len()
        ));
    }
    if let Some(ref err) = status.state.last_error {
        lines.push(format!("last error: {err}"));
    }
    let suffix = if status.log_exists {
        ""
    } else {
        " (not created yet)"
    };
    lines.push(format!("daemon log: {}{suffix}", status.log_path));
    lines
}

/// Formats listener probe timings (`formatFrontDoorListeners`).
#[must_use]
pub fn format_front_door_listeners(readings: &[FrontDoorListenerReading]) -> Vec<String> {
    readings
        .iter()
        .map(|reading| {
            let what = match reading.listener {
                FrontDoorListenerKind::Provider => "provider listener",
                FrontDoorListenerKind::Connect => "connect surface",
            };
            if reading.ok {
                format!(
                    "{what}: accepting on 127.0.0.1:{} (probe took {} ms)",
                    reading.port,
                    reading.elapsed_ms.round()
                )
            } else {
                let detail = reading
                    .reason
                    .as_deref()
                    .map_or_else(String::new, |r| format!(" ({r})"));
                format!(
                    "{what}: NOT accepting on 127.0.0.1:{}{detail}",
                    reading.port
                )
            }
        })
        .collect()
}

// ===========================================================================
// Errors, Refusals & Result Types
// ===========================================================================

/// Formats the canonical refusal for an unobserved Remote Control session.
#[must_use]
pub fn rc_session_not_observed_message(session_id: &str) -> String {
    format!(
        "the front door has not observed Remote Control session {session_id}: it may never have passed through this door, or it ended or expired (an entry lives only a bounded idle period past its last observed traffic)"
    )
}

/// Unified JSON error returned across RPC, REST, and OpenAPI routes (`ORPCError.toJSON()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoorApiError {
    pub code: String,
    pub status: StatusCode,
    pub message: String,
    /// Boxed because few errors carry any, and every fallible function of this module returns the type.
    pub data: Option<Box<Value>>,
}

impl DoorApiError {
    #[must_use]
    pub fn new(code: impl Into<String>, status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            status,
            message: message.into(),
            data: None,
        }
    }

    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new("BAD_REQUEST", StatusCode::BAD_REQUEST, message)
    }

    /// The refusal of a body that is not the JSON the request says it is.
    #[must_use]
    pub fn malformed() -> Self {
        Self::bad_request(
            "Malformed request. Ensure the request body is properly formatted and the 'Content-Type' header is set correctly.",
        )
    }

    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new("UNAUTHORIZED", StatusCode::UNAUTHORIZED, message)
    }

    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("NOT_FOUND", StatusCode::NOT_FOUND, message)
    }

    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new("CONFLICT", StatusCode::CONFLICT, message)
    }

    #[must_use]
    pub fn gone(message: impl Into<String>, head: String) -> Self {
        Self {
            code: "GONE".to_owned(),
            status: StatusCode::GONE,
            message: message.into(),
            data: Some(Box::new(json!({ "head": head }))),
        }
    }

    #[must_use]
    pub fn precondition_failed(message: impl Into<String>) -> Self {
        Self::new(
            "PRECONDITION_FAILED",
            StatusCode::PRECONDITION_FAILED,
            message,
        )
    }

    #[must_use]
    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new("PAYLOAD_TOO_LARGE", StatusCode::PAYLOAD_TOO_LARGE, message)
    }

    #[must_use]
    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(
            "SERVICE_UNAVAILABLE",
            StatusCode::SERVICE_UNAVAILABLE,
            message,
        )
    }

    #[must_use]
    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::new("BAD_GATEWAY", StatusCode::BAD_GATEWAY, message)
    }

    #[must_use]
    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new(
            "INTERNAL_SERVER_ERROR",
            StatusCode::INTERNAL_SERVER_ERROR,
            message,
        )
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("defined".to_owned(), Value::Bool(false));
        obj.insert("code".to_owned(), Value::String(self.code.clone()));
        // The status travels as the response's own: the client refuses an error object with a member it does not know.
        obj.insert("message".to_owned(), Value::String(self.message.clone()));
        if let Some(ref data) = self.data {
            obj.insert("data".to_owned(), data.as_ref().clone());
        }
        Value::Object(obj)
    }
}

/// Fault classification carried by failed Remote Control operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RcRefusalKind {
    InvalidInput,
    NotObserved,
    SessionState,
}

/// Structured Remote Control operation failure mapped to HTTP status codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcFailure {
    pub message: String,
    pub refusal: Option<RcRefusalKind>,
}

impl RcFailure {
    #[must_use]
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            refusal: Some(RcRefusalKind::InvalidInput),
        }
    }

    #[must_use]
    pub fn not_observed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            refusal: Some(RcRefusalKind::NotObserved),
        }
    }

    #[must_use]
    pub fn session_state(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            refusal: Some(RcRefusalKind::SessionState),
        }
    }

    #[must_use]
    pub fn upstream(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            refusal: None,
        }
    }

    #[must_use]
    pub fn into_api_error(self) -> DoorApiError {
        match self.refusal {
            Some(RcRefusalKind::InvalidInput) => DoorApiError::bad_request(self.message),
            Some(RcRefusalKind::NotObserved) => DoorApiError::not_found(self.message),
            Some(RcRefusalKind::SessionState) => DoorApiError::conflict(self.message),
            None => DoorApiError::bad_gateway(self.message),
        }
    }
}

/// Outcome of a Remote Control prompt/control/teleport write (`RcEventWriteResult`).
#[derive(Clone, Debug, PartialEq)]
pub enum RcWriteResult {
    Ok {
        sequence_nums: Vec<f64>,
        request_id: Option<String>,
    },
    Err(RcFailure),
}

/// Outcome of `rc.archive` or `rc.unarchive`.
#[derive(Clone, Debug, PartialEq)]
pub enum RcLifecycleResult {
    Ok { before: Value, after: Value },
    Err(RcFailure),
}

/// Outcome of `rc.rename`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RcTitleResult {
    Ok { title: String },
    Err(RcFailure),
}

/// Outcome of `rc.goalGet/Set/Clear`, `rc.compact`, `rc.compactWithInstructions`, or `rc.turn`.
#[derive(Clone, Debug, PartialEq)]
pub enum RcCommandResult {
    Ok(Value),
    Err(RcFailure),
}

/// Refusals raised by `update.check`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCheckError {
    Channel(String),
    Conflict(String),
    Download(String),
    Internal(String),
}

impl From<UpdateCheckError> for DoorApiError {
    fn from(value: UpdateCheckError) -> Self {
        match value {
            UpdateCheckError::Channel(msg) => Self::precondition_failed(msg),
            UpdateCheckError::Conflict(msg) => Self::conflict(msg),
            UpdateCheckError::Download(msg) => Self::bad_gateway(msg),
            UpdateCheckError::Internal(msg) => Self::internal_error(msg),
        }
    }
}

/// Refusals raised by Keychain checks during `config.identity.add` and `config.identity.remove`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigKeychainError {
    Lookup(String),
    Conflict(String),
    CacheDelete(String),
}

impl From<ConfigKeychainError> for DoorApiError {
    fn from(value: ConfigKeychainError) -> Self {
        match value {
            ConfigKeychainError::Lookup(msg) => Self::service_unavailable(msg),
            ConfigKeychainError::Conflict(msg) => Self::conflict(msg),
            ConfigKeychainError::CacheDelete(msg) => Self::internal_error(msg),
        }
    }
}

// ===========================================================================
// Post-Response Callback Body Wrapper
// ===========================================================================

type PostResponseCallback = Box<dyn FnOnce() + Send>;

struct AfterResponseDrop(Mutex<Vec<PostResponseCallback>>);

impl Drop for AfterResponseDrop {
    fn drop(&mut self) {
        let callbacks = self
            .0
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default();
        for cb in callbacks {
            cb();
        }
    }
}

fn after_response_body(bytes: Bytes, callbacks: Vec<PostResponseCallback>) -> BoxBody {
    if callbacks.is_empty() {
        return full_body(bytes);
    }
    let guard = Arc::new(AfterResponseDrop(Mutex::new(callbacks)));
    BoxBody::new(
        Full::new(bytes)
            .map_err(|never| match never {})
            .map_frame(move |frame| {
                let _keep = Arc::clone(&guard);
                frame
            }),
    )
}

// ===========================================================================
// Declarative 69-Procedure Registry & OpenAPI 3.2.0 Generator
// ===========================================================================

/// HTTP method of a REST-annotated procedure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestMethod {
    Get,
    Post,
}

impl RestMethod {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Post => "post",
        }
    }

    #[must_use]
    pub fn matches(self, method: &Method) -> bool {
        match self {
            Self::Get => method == Method::GET,
            Self::Post => method == Method::POST,
        }
    }
}

/// Complete declarative contract entry for one control-plane procedure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcedureSpec {
    pub operation_id: &'static str,
    pub rpc_path: &'static str,
    pub rest_method: RestMethod,
    pub rest_path: &'static str,
    pub summary: &'static str,
    pub description: Option<&'static str>,
    pub tag: &'static str,
    pub read_only_post: bool,
    pub sse: bool,
    pub input_shape: Option<DoorApiShapeId>,
    pub output_shape: DoorApiShapeId,
}

/// Complete 69-procedure catalog exposed under `/__agent-shim/orpc` and OpenAPI `3.2.0`.
pub const DOOR_API_PROCEDURES: &[ProcedureSpec] = &[
    // --- Remote Control (29) ---
    ProcedureSpec {
        operation_id: "rc.list",
        rpc_path: "rc/list",
        rest_method: RestMethod::Get,
        rest_path: "/rest/rc/sessions",
        summary: "List the observed Remote Control sessions",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::RcListOutput,
    },
    ProcedureSpec {
        operation_id: "rc.status",
        rpc_path: "rc/status",
        rest_method: RestMethod::Get,
        rest_path: "/rest/rc/status",
        summary: "Read session status, one session's when named",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionQuery),
        output_shape: DoorApiShapeId::RcStatusOutput,
    },
    ProcedureSpec {
        operation_id: "rc.pending",
        rpc_path: "rc/pending",
        rest_method: RestMethod::Get,
        rest_path: "/rest/rc/pending",
        summary: "Read the control requests awaiting an answer",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionQuery),
        output_shape: DoorApiShapeId::RcPendingOutput,
    },
    ProcedureSpec {
        operation_id: "rc.send",
        rpc_path: "rc/send",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/send",
        summary: "Send one message into a session",
        description: Some(crate::rc_writes::RC_SEND_DELIVERY_NOTE),
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSendInput),
        output_shape: DoorApiShapeId::RcWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.answer",
        rpc_path: "rc/answer",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/answer",
        summary: "Answer one pending control request: approve or deny it, or choose the options of a pending question",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcAnswerInput),
        output_shape: DoorApiShapeId::RcAnswerOutput,
    },
    ProcedureSpec {
        operation_id: "rc.interrupt",
        rpc_path: "rc/interrupt",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/interrupt",
        summary: "Interrupt a session's running turn",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionOnlyInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.setModel",
        rpc_path: "rc/setModel",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/set-model",
        summary: "Switch a session's model",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSetModelInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.setPermissionMode",
        rpc_path: "rc/setPermissionMode",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/set-permission-mode",
        summary: "Switch a session's permission mode",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSetPermissionModeInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.endSession",
        rpc_path: "rc/endSession",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/end-session",
        summary: "End a session",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcEndSessionInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.archive",
        rpc_path: "rc/archive",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/archive",
        summary: "Archive an ended session, reporting the host's state before and after",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionLifecycleInput),
        output_shape: DoorApiShapeId::RcSessionLifecycleOutput,
    },
    ProcedureSpec {
        operation_id: "rc.unarchive",
        rpc_path: "rc/unarchive",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/unarchive",
        summary: "Unarchive an archived session, reporting the host's state before and after",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionLifecycleInput),
        output_shape: DoorApiShapeId::RcSessionLifecycleOutput,
    },
    ProcedureSpec {
        operation_id: "rc.rename",
        rpc_path: "rc/rename",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/rename",
        summary: "Set the title claude.ai lists a session under",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcRenameSessionInput),
        output_shape: DoorApiShapeId::RcRenameSessionOutput,
    },
    ProcedureSpec {
        operation_id: "rc.getUsage",
        rpc_path: "rc/getUsage",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/get-usage",
        summary: "Ask a session for its usage snapshot",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcGetUsageInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.getContextUsage",
        rpc_path: "rc/getContextUsage",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/get-context-usage",
        summary: "Ask a session for its context usage",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcGetContextUsageInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.readFile",
        rpc_path: "rc/readFile",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/read-file",
        summary: "Ask a session to read one file",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcReadFileInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.fileSuggestions",
        rpc_path: "rc/fileSuggestions",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/file-suggestions",
        summary: "Ask a session for file-path suggestions",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcFileSuggestionsInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.keepAlive",
        rpc_path: "rc/keepAlive",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/keep-alive",
        summary: "Keep a session's bridge alive",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionOnlyInput),
        output_shape: DoorApiShapeId::RcWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.mcpStatus",
        rpc_path: "rc/mcpStatus",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/mcp-status",
        summary: "Ask a session for its MCP servers' status",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionOnlyInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.mcpReconnect",
        rpc_path: "rc/mcpReconnect",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/mcp-reconnect",
        summary: "Ask a session to reconnect one MCP server",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcMcpReconnectInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.mcpAuthenticate",
        rpc_path: "rc/mcpAuthenticate",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/mcp-authenticate",
        summary: "Start OAuth for one MCP server on a session",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcMcpAuthenticateInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.mcpOAuthCallbackUrl",
        rpc_path: "rc/mcpOAuthCallbackUrl",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/mcp-oauth-callback-url",
        summary: "Hand a completed MCP OAuth callback to a session",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcMcpOAuthCallbackUrlInput),
        output_shape: DoorApiShapeId::RcControlWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.teleport",
        rpc_path: "rc/teleport",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/teleport",
        summary: "Teleport a session to a conversation marker",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcTeleportInput),
        output_shape: DoorApiShapeId::RcWriteOutput,
    },
    ProcedureSpec {
        operation_id: "rc.goalGet",
        rpc_path: "rc/goalGet",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/goal/get",
        summary: "Read a session's goal",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcGoalSessionInput),
        output_shape: DoorApiShapeId::RcGoalGetOutput,
    },
    ProcedureSpec {
        operation_id: "rc.goalSet",
        rpc_path: "rc/goalSet",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/goal/set",
        summary: "Set a session's goal, a directive its model then works to",
        description: None,
        tag: RC_DIRECTIVE_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcGoalSetInput),
        output_shape: DoorApiShapeId::RcGoalSetOutput,
    },
    ProcedureSpec {
        operation_id: "rc.goalClear",
        rpc_path: "rc/goalClear",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/goal/clear",
        summary: "Clear a session's goal",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcGoalSessionInput),
        output_shape: DoorApiShapeId::RcGoalClearOutput,
    },
    ProcedureSpec {
        operation_id: "rc.compact",
        rpc_path: "rc/compact",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/compact",
        summary: "Compact a session's conversation",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcGoalSessionInput),
        output_shape: DoorApiShapeId::RcCompactOutput,
    },
    ProcedureSpec {
        operation_id: "rc.compactWithInstructions",
        rpc_path: "rc/compactWithInstructions",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/compact-with-instructions",
        summary: "Compact a session's conversation under summary instructions, a directive to its model",
        description: None,
        tag: RC_DIRECTIVE_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcCompactWithInstructionsInput),
        output_shape: DoorApiShapeId::RcCompactOutput,
    },
    ProcedureSpec {
        operation_id: "rc.turn",
        rpc_path: "rc/turn",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/turn",
        summary: "Put a person's typed turn into a session, which its model reads as its user's words",
        description: None,
        tag: RC_DIRECTIVE_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcTurnInput),
        output_shape: DoorApiShapeId::RcTurnOutput,
    },
    ProcedureSpec {
        operation_id: "rc.subscribe",
        rpc_path: "rc/subscribe",
        rest_method: RestMethod::Get,
        rest_path: "/rest/rc/events",
        summary: "Stream a session's Remote Control events (SSE)",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: true,
        input_shape: Some(DoorApiShapeId::RcSessionQuery),
        output_shape: DoorApiShapeId::RcStreamEvent,
    },
    // --- rcSessions (2) ---
    ProcedureSpec {
        operation_id: "rcSessions.events",
        rpc_path: "rcSessions/events",
        rest_method: RestMethod::Get,
        rest_path: "/rest/rc/session-events",
        summary: "Stream every observed session's state transitions, pending requests and endings (SSE), resumable by cursor",
        description: None,
        tag: RC_API_TAG,
        read_only_post: false,
        sse: true,
        input_shape: Some(DoorApiShapeId::RcSessionEventsStreamInput),
        output_shape: DoorApiShapeId::RcSessionEvent,
    },
    ProcedureSpec {
        operation_id: "rcSessions.eventsPage",
        rpc_path: "rcSessions/eventsPage",
        rest_method: RestMethod::Post,
        rest_path: "/rest/rc/session-events/page",
        summary: "Read every observed session's state transitions, pending requests and endings after a cursor, one page at a time",
        description: None,
        tag: RC_API_TAG,
        read_only_post: true,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionEventsPageInput),
        output_shape: DoorApiShapeId::RcSessionEventsReadOutput,
    },
    // --- usage (4) ---
    ProcedureSpec {
        operation_id: "usage.list",
        rpc_path: "usage/list",
        rest_method: RestMethod::Get,
        rest_path: "/rest/usage/snapshots",
        summary: "List every identity's usage snapshot",
        description: None,
        tag: USAGE_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::UsageListOutput,
    },
    ProcedureSpec {
        operation_id: "usage.resets",
        rpc_path: "usage/resets",
        rest_method: RestMethod::Get,
        rest_path: "/rest/usage/resets",
        summary: "List every recorded quota window with when it resets",
        description: None,
        tag: USAGE_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::ResetSchedule,
    },
    ProcedureSpec {
        operation_id: "usage.effectiveWindow",
        rpc_path: "usage/effectiveWindow",
        rest_method: RestMethod::Get,
        rest_path: "/rest/usage/windows",
        summary: "Read one identity's effective quota windows",
        description: None,
        tag: USAGE_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::UsageWindowsInput),
        output_shape: DoorApiShapeId::UsageWindowsOutput,
    },
    ProcedureSpec {
        operation_id: "usage.live",
        rpc_path: "usage/live",
        rest_method: RestMethod::Get,
        rest_path: "/rest/usage/live",
        summary: "Read the live rate-limit observations the event backbone files",
        description: None,
        tag: USAGE_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::RcSessionQuery),
        output_shape: DoorApiShapeId::UsageLiveOutput,
    },
    // --- frontdoor (4) ---
    ProcedureSpec {
        operation_id: "frontdoor.status",
        rpc_path: "frontdoor/status",
        rest_method: RestMethod::Get,
        rest_path: "/rest/frontdoor/status",
        summary: "Read the front door's status",
        description: None,
        tag: FRONTDOOR_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::FrontDoorStatusOutput,
    },
    ProcedureSpec {
        operation_id: "frontdoor.sessions",
        rpc_path: "frontdoor/sessions",
        rest_method: RestMethod::Get,
        rest_path: "/rest/frontdoor/sessions",
        summary: "Read the front door's session registry",
        description: None,
        tag: FRONTDOOR_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::FrontDoorSessionsOutput,
    },
    ProcedureSpec {
        operation_id: "frontdoor.refreshCatalogues",
        rpc_path: "frontdoor/refreshCatalogues",
        rest_method: RestMethod::Post,
        rest_path: "/rest/frontdoor/catalogues/refresh",
        summary: "Request a catalogue refresh tick",
        description: None,
        tag: FRONTDOOR_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::FrontDoorRefreshCataloguesOutput,
    },
    ProcedureSpec {
        operation_id: "frontdoor.restart",
        rpc_path: "frontdoor/restart",
        rest_method: RestMethod::Post,
        rest_path: "/rest/frontdoor/restart",
        summary: "Replace the serving front door in place",
        description: Some(
            "Answers with the pid of the door being replaced, then replaces it. The replacement is a new generation with its own control token: the caller reopens its client from the state root once the door's supervisor pid differs from the one returned.",
        ),
        tag: FRONTDOOR_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::FrontDoorRestartOutput,
    },
    // --- diagnostics, pool, update, codex, launch (7) ---
    ProcedureSpec {
        operation_id: "check.run",
        rpc_path: "check/run",
        rest_method: RestMethod::Get,
        rest_path: "/rest/check",
        summary: "Run the check report for one directory",
        description: Some(REPORT_DESCRIPTION),
        tag: CHECK_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::CheckRunInput),
        output_shape: DoorApiShapeId::CheckReport,
    },
    ProcedureSpec {
        operation_id: "doctor.run",
        rpc_path: "doctor/run",
        rest_method: RestMethod::Get,
        rest_path: "/rest/doctor",
        summary: "Run the doctor report",
        description: Some(REPORT_DESCRIPTION),
        tag: DOCTOR_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::DoctorRunOutput,
    },
    ProcedureSpec {
        operation_id: "pool.pick",
        rpc_path: "pool/pick",
        rest_method: RestMethod::Get,
        rest_path: "/rest/pool/pick",
        summary: "Rank one pool exactly as a launch from a directory would right now",
        description: None,
        tag: POOL_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::PoolPickInput),
        output_shape: DoorApiShapeId::PoolPickReport,
    },
    ProcedureSpec {
        operation_id: "update.check",
        rpc_path: "update/check",
        rest_method: RestMethod::Get,
        rest_path: "/rest/update/check",
        summary: "Check whether a newer release exists",
        description: None,
        tag: UPDATE_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::UpdateCheckOutput,
    },
    ProcedureSpec {
        operation_id: "codex.status",
        rpc_path: "codex/status",
        rest_method: RestMethod::Get,
        rest_path: "/rest/codex/status",
        summary: "Read the Codex sign-in and the codex providers",
        description: None,
        tag: CODEX_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::CodexStatusOutput,
    },
    ProcedureSpec {
        operation_id: "codex.logout",
        rpc_path: "codex/logout",
        rest_method: RestMethod::Post,
        rest_path: "/rest/codex/logout",
        summary: "Revoke the Sign in with ChatGPT login and remove it",
        description: None,
        tag: CODEX_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: None,
        output_shape: DoorApiShapeId::CodexLogoutOutput,
    },
    ProcedureSpec {
        operation_id: "launch.resolve",
        rpc_path: "launch/resolve",
        rest_method: RestMethod::Post,
        rest_path: "/rest/launch/resolve",
        summary: "Resolve what a launch from one directory would do, without performing it",
        description: None,
        tag: LAUNCH_API_TAG,
        read_only_post: true,
        sse: false,
        input_shape: Some(DoorApiShapeId::LaunchResolveInput),
        output_shape: DoorApiShapeId::LaunchResolveOutput,
    },
    // --- agentTrees (2) ---
    ProcedureSpec {
        operation_id: "agentTrees.list",
        rpc_path: "agentTrees/list",
        rest_method: RestMethod::Post,
        rest_path: "/rest/agent-trees/list",
        summary: "List the sessions that spawned agents or ran workflows, newest transcript first",
        description: None,
        tag: SESSION_HISTORY_TAG,
        read_only_post: true,
        sse: false,
        input_shape: Some(DoorApiShapeId::AgentTreesListInput),
        output_shape: DoorApiShapeId::AgentTreesListOutput,
    },
    ProcedureSpec {
        operation_id: "agentTrees.show",
        rpc_path: "agentTrees/show",
        rest_method: RestMethod::Post,
        rest_path: "/rest/agent-trees/show",
        summary: "Show one session's agent tree, task list and workflow runs, with the live Remote Control tasks merged in",
        description: None,
        tag: SESSION_HISTORY_TAG,
        read_only_post: true,
        sse: false,
        input_shape: Some(DoorApiShapeId::AgentTreesShowInput),
        output_shape: DoorApiShapeId::AgentTreesShowOutput,
    },
    // --- events (1) ---
    ProcedureSpec {
        operation_id: "events.subscribe",
        rpc_path: "events/subscribe",
        rest_method: RestMethod::Get,
        rest_path: "/rest/events",
        summary: "Stream the door's every event source (SSE)",
        description: None,
        tag: EVENTS_API_TAG,
        read_only_post: false,
        sse: true,
        input_shape: Some(DoorApiShapeId::DoorEventSourceQuery),
        output_shape: DoorApiShapeId::DoorEvent,
    },
    // --- config (20) ---
    ProcedureSpec {
        operation_id: "config.identity.add",
        rpc_path: "config/identity/add",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/identity/add",
        summary: "Create an identity",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigIdentityAddInput),
        output_shape: DoorApiShapeId::ConfigIdentityAddOutput,
    },
    ProcedureSpec {
        operation_id: "config.identity.set",
        rpc_path: "config/identity/set",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/identity/set",
        summary: "Update an identity's label, default profile, provider, ambient-credential setting, credential or anchors",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigIdentitySetInput),
        output_shape: DoorApiShapeId::ConfigIdentitySetOutput,
    },
    ProcedureSpec {
        operation_id: "config.identity.remove",
        rpc_path: "config/identity/remove",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/identity/remove",
        summary: "Delete an identity and its directory",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigNameConfirmInput),
        output_shape: DoorApiShapeId::ConfigIdentityRemoveOutput,
    },
    ProcedureSpec {
        operation_id: "config.identity.use",
        rpc_path: "config/identity/use",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/identity/use",
        summary: "Select the active identity",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigNameInput),
        output_shape: DoorApiShapeId::ConfigIdentityUseOutput,
    },
    ProcedureSpec {
        operation_id: "config.profile.add",
        rpc_path: "config/profile/add",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/profile/add",
        summary: "Create a configuration profile",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigProfileAddInput),
        output_shape: DoorApiShapeId::ConfigProfileAddOutput,
    },
    ProcedureSpec {
        operation_id: "config.profile.set",
        rpc_path: "config/profile/set",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/profile/set",
        summary: "Update a configuration profile's categories, entries, extends list, description or launch settings",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigProfileSetInput),
        output_shape: DoorApiShapeId::ConfigProfileSetOutput,
    },
    ProcedureSpec {
        operation_id: "config.profile.remove",
        rpc_path: "config/profile/remove",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/profile/remove",
        summary: "Delete a configuration profile",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigNameConfirmInput),
        output_shape: DoorApiShapeId::ConfigProfileRemoveOutput,
    },
    ProcedureSpec {
        operation_id: "config.profile.use",
        rpc_path: "config/profile/use",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/profile/use",
        summary: "Make a configuration profile the global default",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigNameInput),
        output_shape: DoorApiShapeId::ConfigProfileUseOutput,
    },
    ProcedureSpec {
        operation_id: "config.pool.add",
        rpc_path: "config/pool/add",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/pool/add",
        summary: "Define a pool",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigPoolAddInput),
        output_shape: DoorApiShapeId::ConfigPoolAddOutput,
    },
    ProcedureSpec {
        operation_id: "config.pool.set",
        rpc_path: "config/pool/set",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/pool/set",
        summary: "Replace a pool's members, change its preference or whether it resumes on a spent quota",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigPoolSetInput),
        output_shape: DoorApiShapeId::ConfigPoolSetOutput,
    },
    ProcedureSpec {
        operation_id: "config.pool.remove",
        rpc_path: "config/pool/remove",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/pool/remove",
        summary: "Delete a pool",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigNameConfirmInput),
        output_shape: DoorApiShapeId::ConfigPoolRemoveOutput,
    },
    ProcedureSpec {
        operation_id: "config.pool.use",
        rpc_path: "config/pool/use",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/pool/use",
        summary: "Make launches with no other selection pick a member of a pool",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigNameInput),
        output_shape: DoorApiShapeId::ConfigPoolUseOutput,
    },
    ProcedureSpec {
        operation_id: "config.provider.add",
        rpc_path: "config/provider/add",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/provider/add",
        summary: "Create an API provider definition",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigProviderAddInput),
        output_shape: DoorApiShapeId::ConfigProviderAddOutput,
    },
    ProcedureSpec {
        operation_id: "config.provider.set",
        rpc_path: "config/provider/set",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/provider/set",
        summary: "Update an API provider definition",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigProviderSetInput),
        output_shape: DoorApiShapeId::ConfigProviderSetOutput,
    },
    ProcedureSpec {
        operation_id: "config.provider.remove",
        rpc_path: "config/provider/remove",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/provider/remove",
        summary: "Delete an API provider definition",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigNameConfirmInput),
        output_shape: DoorApiShapeId::ConfigProviderRemoveOutput,
    },
    ProcedureSpec {
        operation_id: "config.rule.add",
        rpc_path: "config/rule/add",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/rule/add",
        summary: "Add a directory rule for a path",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigRuleAddInput),
        output_shape: DoorApiShapeId::ConfigRuleAddOutput,
    },
    ProcedureSpec {
        operation_id: "config.rule.set",
        rpc_path: "config/rule/set",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/rule/set",
        summary: "Update the directory rule for a path",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigRuleSetInput),
        output_shape: DoorApiShapeId::ConfigRuleSetOutput,
    },
    ProcedureSpec {
        operation_id: "config.rule.remove",
        rpc_path: "config/rule/remove",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/rule/remove",
        summary: "Remove the directory rule for a path",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigRuleRemoveInput),
        output_shape: DoorApiShapeId::ConfigRuleRemoveOutput,
    },
    ProcedureSpec {
        operation_id: "config.route.set",
        rpc_path: "config/route/set",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/route/set",
        summary: "Route a Claude model name or class to a target in one scope, from each session's next request",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigRouteSetInput),
        output_shape: DoorApiShapeId::ConfigRouteSetOutput,
    },
    ProcedureSpec {
        operation_id: "config.route.remove",
        rpc_path: "config/route/remove",
        rest_method: RestMethod::Post,
        rest_path: "/rest/config/route/remove",
        summary: "Remove one route override",
        description: None,
        tag: CONFIG_API_TAG,
        read_only_post: false,
        sse: false,
        input_shape: Some(DoorApiShapeId::ConfigRouteRemoveInput),
        output_shape: DoorApiShapeId::ConfigRouteRemoveOutput,
    },
];

/// Generates the full OpenAPI `3.2.0` JSON specification over [`DOOR_API_PROCEDURES`].
#[must_use]
pub fn build_openapi_document(version: &str) -> Value {
    let mut paths = Map::new();
    for proc_spec in DOOR_API_PROCEDURES {
        let mut op = Map::new();
        op.insert(
            "operationId".to_owned(),
            Value::String(proc_spec.operation_id.to_owned()),
        );
        op.insert(
            "summary".to_owned(),
            Value::String(proc_spec.summary.to_owned()),
        );
        if let Some(desc) = proc_spec.description {
            op.insert("description".to_owned(), Value::String(desc.to_owned()));
        }
        op.insert("tags".to_owned(), json!([proc_spec.tag]));
        if proc_spec.read_only_post {
            op.insert(READ_ONLY_OPERATION_EXTENSION.to_owned(), Value::Bool(true));
        }
        if let Some(in_id) = proc_spec.input_shape {
            let input_schema = door_api_schema_json(in_id);
            match proc_spec.rest_method {
                RestMethod::Get => {
                    let params = query_params_from_schema(&input_schema);
                    if !params.is_empty() {
                        op.insert("parameters".to_owned(), Value::Array(params));
                    }
                }
                RestMethod::Post => {
                    op.insert(
                        "requestBody".to_owned(),
                        json!({
                            "required": true,
                            "content": {
                                "application/json": {
                                    "schema": input_schema,
                                }
                            }
                        }),
                    );
                }
            }
        }
        let out_schema = door_api_schema_json(proc_spec.output_shape);
        let response_content = if proc_spec.sse {
            json!({
                "text/event-stream": {
                    "schema": event_stream_schema(&out_schema),
                }
            })
        } else {
            json!({
                "application/json": {
                    "schema": out_schema,
                }
            })
        };
        op.insert(
            "responses".to_owned(),
            json!({
                "200": {
                    "description": "OK",
                    "content": response_content,
                }
            }),
        );
        let path_entry = paths
            .entry(proc_spec.rest_path.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(methods) = path_entry {
            methods.insert(proc_spec.rest_method.as_str().to_owned(), Value::Object(op));
        }
    }
    json!({
        "openapi": "3.2.0",
        "info": {
            "title": "agent-shim front door API",
            "version": version,
        },
        "paths": paths,
    })
}

/// The schema of an event stream's frames: a `message` carrying `data`, then the `close` and `error` frames that end it.
fn event_stream_schema(data: &Value) -> Value {
    let frame = |event: &str, data: &Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": {
                "event": { "const": event },
                "data": data,
                "id": { "type": "string" },
                "retry": { "type": "number" },
            },
            "required": required,
        })
    };
    let open = json!({});
    json!({
        "oneOf": [
            frame("message", data, &["event", "data"]),
            frame("close", &open, &["event"]),
            frame("error", &open, &["event"]),
        ]
    })
}

fn query_params_from_schema(schema: &Value) -> Vec<Value> {
    let Some(obj) = schema.as_object() else {
        return Vec::new();
    };
    let Some(props) = obj.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: BTreeSet<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    props
        .iter()
        .map(|(name, prop_schema)| {
            let mut param = Map::new();
            param.insert("in".to_owned(), Value::String("query".to_owned()));
            param.insert("name".to_owned(), Value::String(name.clone()));
            if required.contains(name.as_str()) {
                param.insert("required".to_owned(), Value::Bool(true));
            }
            param.insert("schema".to_owned(), prop_schema.clone());
            Value::Object(param)
        })
        .collect()
}

// ===========================================================================
// DoorApiDeps Port Surface
// ===========================================================================

/// Async future alias used by port methods inside [`DoorApiDeps`] and [`RcControlDeps`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Summary of an observed Remote Control answer decision passed to `rc.answer`.
#[derive(Clone, Debug, PartialEq)]
pub struct RcAnswerDecision {
    pub approve: bool,
    pub message: Option<String>,
    pub choices: Option<Value>,
}

/// Optional options for `rc.readFile`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RcReadFileOptions {
    pub max_bytes: Option<u64>,
    pub encoding: Option<String>,
}

/// Options for `rc.goal*`, `rc.compact*`, and `rc.turn`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RcSessionCommandOptions {
    pub wait_ms: Option<u64>,
}

/// Optional asynchronous Keychain port used by `config.identity.add` and `config.identity.remove`.
pub trait DoorKeychainPort: Send + Sync {
    /// Returns whether this platform uses Keychain caching.
    fn is_darwin(&self) -> bool {
        false
    }

    /// Probes whether the credential cache in Keychain holds an entry for `owner` (`"identity <id>"`).
    fn cache_holds<'a>(&'a self, _owner: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }

    /// Checks whether a Claude Code Keychain login exists for `identity_dir`, refusing if `!keep_keychain_login`.
    fn require_no_login_conflict<'a>(
        &'a self,
        _identity_dir: &'a str,
        _name: &'a str,
        _keep_keychain_login: bool,
    ) -> BoxFuture<'a, Result<(), ConfigKeychainError>> {
        Box::pin(async { Ok(()) })
    }

    /// Deletes any Keychain cached credential entry for `owner`.
    fn delete_cache<'a>(
        &'a self,
        _owner: &'a str,
        _identity_name: &'a str,
    ) -> BoxFuture<'a, Result<(), ConfigKeychainError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Default no-op Keychain port on platforms without macOS Keychain hooks.
pub struct NoopDoorKeychainPort;
impl DoorKeychainPort for NoopDoorKeychainPort {}

/// Port implementing all Remote Control write/query operations wired in Commit #23 (`rc_sessions`, `rc_writes`, `rc_session_commands`).
#[allow(clippy::too_many_arguments)]
pub trait RcRuntimePort: Send + Sync {
    fn list(&self) -> Vec<Value>;
    fn status_of(&self, session_id: Option<&str>) -> Vec<Value>;
    fn pending_of(&self, session_id: Option<&str>) -> Vec<Value>;
    fn inject<'a>(&'a self, session_id: &'a str, text: &'a str) -> BoxFuture<'a, RcWriteResult>;
    fn answer<'a>(
        &'a self,
        session_id: &'a str,
        request_id: &'a str,
        decision: RcAnswerDecision,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn interrupt<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult>;
    fn set_model<'a>(&'a self, session_id: &'a str, model: &'a str)
    -> BoxFuture<'a, RcWriteResult>;
    fn set_permission_mode<'a>(
        &'a self,
        session_id: &'a str,
        mode: &'a str,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn end_session<'a>(
        &'a self,
        session_id: &'a str,
        reason: Option<&'a str>,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn archive<'a>(&'a self, session_id: &'a str, force: bool) -> BoxFuture<'a, RcLifecycleResult>;
    fn unarchive<'a>(
        &'a self,
        session_id: &'a str,
        force: bool,
    ) -> BoxFuture<'a, RcLifecycleResult>;
    fn rename<'a>(&'a self, session_id: &'a str, title: &'a str) -> BoxFuture<'a, RcTitleResult>;
    fn get_usage<'a>(
        &'a self,
        session_id: &'a str,
        skip_behaviors: Option<bool>,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn get_context_usage<'a>(
        &'a self,
        session_id: &'a str,
        detail: Option<&'a str>,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn read_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        options: RcReadFileOptions,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn file_suggestions<'a>(
        &'a self,
        session_id: &'a str,
        query: &'a str,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn keep_alive<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult>;
    fn mcp_status<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult>;
    fn mcp_reconnect<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn mcp_authenticate<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
        redirect_uri: &'a str,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn mcp_oauth_callback_url<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
        callback_url: &'a str,
    ) -> BoxFuture<'a, RcWriteResult>;
    fn teleport<'a>(&'a self, session_id: &'a str, marker: &'a str)
    -> BoxFuture<'a, RcWriteResult>;
    fn goal_get<'a>(
        &'a self,
        session_id: &'a str,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult>;
    fn goal_set<'a>(
        &'a self,
        session_id: &'a str,
        condition: &'a str,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult>;
    fn goal_clear<'a>(
        &'a self,
        session_id: &'a str,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult>;
    fn compact<'a>(
        &'a self,
        session_id: &'a str,
        instructions: Option<&'a str>,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult>;
    fn turn<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult>;
    /// Which route the goal, compaction and turn verbs would take for each session, resolved in one pass; every session asked about has an entry.
    fn routes_of<'a>(&'a self, session_ids: &'a [String]) -> BoxFuture<'a, HashMap<String, Value>>;
    fn server_state_of<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, Value>;
    fn live_rate_limits(&self, session_id: Option<&str>) -> Vec<Value>;
    fn latest_rate_limit(&self) -> Option<Value>;
    fn live_tasks(&self) -> Vec<LiveTask>;
}

/// Aggregated session summary paired with exposing identities returned by `agentTrees.list`.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentTreeSessionItem {
    pub summary: SessionSummary,
    pub identities: Vec<String>,
}

/// Complete dependencies injected into [`create_door_api_surface`].
#[allow(clippy::type_complexity)]
pub struct DoorApiDeps {
    pub version: String,
    pub expected_token: String,
    pub paths: LayoutPaths,
    pub fs: Arc<dyn DoorFs>,
    pub door_pid: u32,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    pub socket_trust: Arc<dyn HeadroomSocketTrustPorts>,
    pub keychain: Arc<dyn DoorKeychainPort>,
    pub rc: Arc<dyn RcRuntimePort>,
    pub fanout: RcEventFanout,
    pub session_events: RcSessionEventLog,
    pub events: DoorEventHub,
    pub restart_door: Arc<dyn Fn() + Send + Sync>,
    pub refresh_catalogues: Arc<dyn Fn() + Send + Sync>,
    pub check_for_update:
        Arc<dyn Fn() -> BoxFuture<'static, Result<Value, UpdateCheckError>> + Send + Sync>,
    pub check_report: Arc<
        dyn Fn(String, Option<String>) -> BoxFuture<'static, Result<CheckReport, String>>
            + Send
            + Sync,
    >,
    pub doctor_report:
        Arc<dyn Fn() -> BoxFuture<'static, Result<DoctorReport, String>> + Send + Sync>,
    pub codex_status: Arc<dyn Fn() -> Value + Send + Sync>,
    pub codex_logout: Arc<dyn Fn() -> BoxFuture<'static, Value> + Send + Sync>,
    pub resolve_launch: Arc<
        dyn Fn(
                String,
                Vec<String>,
                BTreeMap<String, String>,
            ) -> BoxFuture<'static, Result<Value, DoorApiError>>
            + Send
            + Sync,
    >,
    pub pool_pick: Arc<dyn Fn(&str, &str) -> Result<Option<Value>, String> + Send + Sync>,
    pub session_list: Arc<
        dyn Fn(Option<&str>, Option<bool>) -> Result<Vec<AgentTreeSessionItem>, String>
            + Send
            + Sync,
    >,
    pub session_show: Arc<dyn Fn(&str, Option<&str>) -> Result<SessionView, String> + Send + Sync>,
    pub usage_snapshots_override: Option<Arc<dyn Fn() -> Vec<UsageSnapshot> + Send + Sync>>,
    pub frontdoor_status_override: Option<Arc<dyn Fn() -> FrontDoorStatus + Send + Sync>>,
}

impl DoorApiDeps {
    fn config_fs(&self) -> DoorConfigFs {
        DoorConfigFs(Arc::clone(&self.fs))
    }

    fn read_door_status(&self) -> FrontDoorStatus {
        if let Some(ref f) = self.frontdoor_status_override {
            return f();
        }
        collect_front_door_status(
            self.fs.as_ref(),
            self.socket_trust.as_ref(),
            &self.paths,
            self.is_running.as_ref(),
        )
    }

    fn read_usage_snapshots(&self) -> Result<Vec<UsageSnapshot>, DoorApiError> {
        if let Some(ref f) = self.usage_snapshots_override {
            return Ok(f());
        }
        let cfg_fs = self.config_fs();
        list_usage_snapshots(&cfg_fs, Path::new(&self.paths.usage_snapshots_dir))
            .map_err(|err| DoorApiError::internal_error(err.detail))
    }

    fn read_usage_snapshot_of(
        &self,
        identity: &str,
    ) -> Result<Option<UsageSnapshot>, DoorApiError> {
        if let Some(ref f) = self.usage_snapshots_override {
            return Ok(f().into_iter().find(|s| s.identity == identity));
        }
        let cfg_fs = self.config_fs();
        read_usage_snapshot(
            &cfg_fs,
            Path::new(&self.paths.usage_snapshots_dir),
            identity,
        )
        .map_err(|err| DoorApiError::internal_error(err.detail))
    }
}

// ===========================================================================
// Store Error Translation & Config View Helpers
// ===========================================================================

fn map_store_error(err: ConfigStoreError) -> DoorApiError {
    match err {
        ConfigStoreError::NotFound { detail, .. } => DoorApiError::not_found(detail),
        ConfigStoreError::AlreadyExists { detail, .. } => DoorApiError::conflict(detail),
        ConfigStoreError::Busy { message, .. } => DoorApiError::service_unavailable(message),
        other => DoorApiError::bad_request(other.to_string()),
    }
}

fn require_confirmation(confirm: bool, what: &str) -> Result<(), DoorApiError> {
    if !confirm {
        return Err(DoorApiError::bad_request(format!(
            "removing {what} needs confirm: true, the API's form of the CLI's --yes"
        )));
    }
    Ok(())
}

fn require_change(given: bool, fields: &str) -> Result<(), DoorApiError> {
    if !given {
        return Err(DoorApiError::bad_request(format!(
            "Nothing to change: pass {fields}."
        )));
    }
    Ok(())
}

fn parse_url_fn<'a>() -> UrlParser<'a> {
    &parse_url
}

fn tz_check<'a>() -> TimeZoneCheck<'a> {
    &is_time_zone
}

fn new_write_token(now_ms: &dyn Fn() -> f64) -> String {
    let sys_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let now_bits = (now_ms()).to_bits();
    format!("api-{now_bits:x}-{sys_nanos:x}")
}

fn identity_write_view(identity: &Value) -> Value {
    let mut out = Map::new();
    if let Some(agent) = identity.get("agent") {
        out.insert("agent".to_owned(), agent.clone());
    }
    if let Some(name) = identity.get("name") {
        out.insert("name".to_owned(), name.clone());
    }
    if let Some(label) = identity.get("label") {
        out.insert("label".to_owned(), label.clone());
    }
    if let Some(dcp) = identity.get("defaultConfigProfile") {
        out.insert("defaultConfigProfile".to_owned(), dcp.clone());
    }
    if let Some(prov) = identity.get("provider") {
        out.insert("provider".to_owned(), prov.clone());
    }
    if let Some(allow) = identity.get("allowAmbientCredential") {
        out.insert("allowAmbientCredential".to_owned(), allow.clone());
    }
    if let Some(cred_val) = identity.get("credential")
        && let Some(block) = crate::provider_route::parse_credential_block(cred_val)
    {
        out.insert(
            "credential".to_owned(),
            summarise_credential(&block).to_json(),
        );
    }
    if let Some(anchors) = identity.get("anchors") {
        out.insert("anchors".to_owned(), anchors.clone());
    }
    if let Some(grants) = identity.get("grants") {
        out.insert("grants".to_owned(), grants.clone());
    }
    if let Some(tool_logins) = identity.get("toolLogins") {
        out.insert("toolLogins".to_owned(), tool_logins.clone());
    }
    Value::Object(out)
}

fn provider_write_view(name: &str, provider: &Value) -> Value {
    let kind = provider
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http");
    let mut out = Map::new();
    out.insert("name".to_owned(), Value::String(name.to_owned()));
    out.insert("kind".to_owned(), Value::String(kind.to_owned()));
    if let Some(dn) = provider.get("displayName") {
        out.insert("displayName".to_owned(), dn.clone());
    }
    match kind {
        "codex" => {
            if let Some(codex) = provider.get("codex") {
                out.insert("codex".to_owned(), codex.clone());
            }
        }
        "antigravity" => {
            if let Some(agy) = provider.get("antigravity") {
                out.insert("antigravity".to_owned(), agy.clone());
            }
        }
        "router" => {}
        _ => {
            if let Some(base_url) = provider.get("baseUrl").and_then(Value::as_str) {
                out.insert(
                    "baseUrl".to_owned(),
                    Value::String(display_base_url(base_url)),
                );
            }
        }
    }
    if kind != "router" {
        if let Some(cred_val) = provider.get("credential")
            && let Some(block) = crate::provider_route::parse_credential_block(cred_val)
        {
            out.insert(
                "credential".to_owned(),
                summarise_credential(&block).to_json(),
            );
        }
        if let Some(env) = provider.get("env") {
            out.insert("env".to_owned(), env.clone());
        }
    }
    Value::Object(out)
}

fn profile_write_view(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<Value, DoorApiError> {
    let mut profile = read_profile(fs, paths, name)
        .map_err(map_store_error)?
        .ok_or_else(|| DoorApiError::not_found(format!("Config profile \"{name}\" not found.")))?;
    if let Value::Object(ref mut map) = profile {
        map.shift_remove("$schema");
    }
    Ok(profile)
}

fn parse_route_scope(scope_val: &Value) -> Result<RouteOverrideScope, DoorApiError> {
    let kind = scope_val
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| DoorApiError::bad_request("route scope missing kind"))?;
    match kind {
        "global" => Ok(RouteOverrideScope::Global),
        "session" => Ok(RouteOverrideScope::Session(
            scope_val
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )),
        "identity" => Ok(RouteOverrideScope::Identity(
            scope_val
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )),
        "provider" => Ok(RouteOverrideScope::Provider(
            scope_val
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )),
        other => Err(DoorApiError::bad_request(format!(
            "unknown route scope kind \"{other}\""
        ))),
    }
}

fn describe_route_scope(scope: &RouteOverrideScope) -> String {
    match scope {
        RouteOverrideScope::Global => "globally".to_owned(),
        RouteOverrideScope::Provider(n)
        | RouteOverrideScope::Identity(n)
        | RouteOverrideScope::Session(n) => format!("for {} \"{n}\"", scope.kind()),
    }
}

fn stored_override_keys(before: &Value, scope: &RouteOverrideScope, model: &str) -> Vec<String> {
    let canonical = override_key_of(model);
    let table = match scope {
        RouteOverrideScope::Global => before.get("global").and_then(Value::as_object),
        RouteOverrideScope::Provider(n) => before
            .get("providers")
            .and_then(|m| m.get(n))
            .and_then(Value::as_object),
        RouteOverrideScope::Identity(n) => before
            .get("identities")
            .and_then(|m| m.get(n))
            .and_then(Value::as_object),
        RouteOverrideScope::Session(n) => before
            .get("sessions")
            .and_then(|m| m.get(n))
            .and_then(Value::as_object),
    };
    table
        .map(|map| {
            map.keys()
                .filter(|k| k.to_lowercase() == canonical)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn parse_credential_cache_block(cache_val: Option<&Value>) -> Option<CredentialCacheConfig> {
    let obj = cache_val?.as_object()?;
    let ttl = obj.get("ttl").and_then(Value::as_str).map(str::to_owned);
    let store = obj
        .get("store")
        .and_then(Value::as_str)
        .and_then(|s| match s {
            "file" => Some(CredentialCacheStore::File),
            "keychain" => Some(CredentialCacheStore::Keychain),
            _ => None,
        });
    Some(CredentialCacheConfig { ttl, store })
}

fn merge_api_cache_field(
    cache_input: Option<&Value>,
    existing_cache_val: Option<&Value>,
) -> Result<Option<Option<Value>>, DoorApiError> {
    let Some(val) = cache_input else {
        return Ok(None);
    };
    let request = match val {
        Value::Bool(false) => CredentialCacheRequest {
            enabled: Some(false),
            ttl: None,
            store: None,
        },
        Value::Object(map) => CredentialCacheRequest {
            enabled: Some(true),
            ttl: map.get("ttl").and_then(Value::as_str).map(str::to_owned),
            store: map
                .get("store")
                .and_then(Value::as_str)
                .and_then(|s| match s {
                    "file" => Some(CredentialCacheStore::File),
                    "keychain" => Some(CredentialCacheStore::Keychain),
                    _ => None,
                }),
        },
        _ => {
            return Err(DoorApiError::bad_request(
                "credential.cache must be a cache configuration object or false",
            ));
        }
    };
    let existing = parse_credential_cache_block(existing_cache_val);
    let outcome =
        merge_credential_cache(&request, existing.as_ref()).map_err(DoorApiError::bad_request)?;
    match outcome {
        CacheMergeOutcome::Unchanged => Ok(None),
        CacheMergeOutcome::Remove => Ok(Some(None)),
        CacheMergeOutcome::Set(cfg) => {
            let mut map = Map::new();
            if let Some(ttl) = cfg.ttl {
                map.insert("ttl".to_owned(), Value::String(ttl));
            }
            if let Some(store) = cfg.store {
                let s = match store {
                    CredentialCacheStore::File => "file",
                    CredentialCacheStore::Keychain => "keychain",
                };
                map.insert("store".to_owned(), Value::String(s.to_owned()));
            }
            Ok(Some(Some(Value::Object(map))))
        }
    }
}

struct DoorLockPorts<'a> {
    now_ms: &'a dyn Fn() -> f64,
    pid: u32,
    is_running: &'a dyn Fn(u32) -> bool,
}

impl LockPorts for DoorLockPorts<'_> {
    fn now_ms(&self) -> u64 {
        let t = (self.now_ms)();
        if t.is_finite() && t >= 0.0 {
            t as u64
        } else {
            0
        }
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn is_running(&self, pid: u32) -> bool {
        (self.is_running)(pid)
    }

    fn sleep_ms(&self, _ms: u64) {}
}

/// The identity names lock, released when dropped.
struct DoorNamesLock<'a> {
    fs: &'a DoorConfigFs,
    lock: AcquiredLock,
}

impl Drop for DoorNamesLock<'_> {
    fn drop(&mut self) {
        self.lock.release(self.fs);
    }
}

/// Takes the identity names lock without waiting, since the door's event loop must not be held: a lock that is held is reported as worth retrying.
fn door_names_lock<'a>(
    fs: &'a DoorConfigFs,
    paths: &LayoutPaths,
    deps: &DoorApiDeps,
    pid: u32,
    token: &str,
) -> Result<DoorNamesLock<'a>, DoorApiError> {
    let ports = DoorLockPorts {
        now_ms: deps.now_ms.as_ref(),
        pid,
        is_running: deps.is_running.as_ref(),
    };
    let lock = acquire_identity_names_lock(
        fs,
        paths,
        &ports,
        LockOptions {
            stale_ms: None,
            retry_delay_ms: 0,
            max_attempts: 1,
        },
        token,
    )
    .map_err(map_rename_error)?;
    Ok(DoorNamesLock { fs, lock })
}

fn map_rename_error(error: IdentityRenameError) -> DoorApiError {
    match error {
        busy @ IdentityRenameError::LockBusy { .. } => {
            DoorApiError::service_unavailable(busy.to_string())
        }
        other => DoorApiError::bad_request(other.to_string()),
    }
}

/// Removes identity `name` with the guards `identity remove` applies: no unfinished rename holds it, and its resync lock is held, after the names lock, so a launch resyncing it is never deleted from under. Returns the id it was stored under.
fn remove_identity_locked(
    fs: &DoorConfigFs,
    paths: &LayoutPaths,
    deps: &DoorApiDeps,
    name: &str,
    pid: u32,
    token: &str,
) -> Result<String, DoorApiError> {
    let _guard = door_names_lock(fs, paths, deps, pid, token)?;
    remove_settled_name_renames(fs, paths);
    guard_identity_remove_name(fs, paths, name).map_err(map_rename_error)?;
    let id = identity_id_of(fs, paths, name)
        .map_err(map_store_error)?
        .ok_or_else(|| DoorApiError::not_found(format!("Identity \"{name}\" not found.")))?;
    let farm_fs = DoorFarmFs(deps.fs.as_ref());
    let is_running = deps.is_running.as_ref();
    let live_pids = live_launches_on(&farm_fs, &paths.launches_dir, &id, &is_running);
    if id != name {
        guard_identity_unfinished(fs, paths, &id, &format!("remove identity \"{id}\""))
            .map_err(map_rename_error)?;
    }
    let resync = acquire_identity_lock(&AcquireIdentityLockParams {
        identity: &id,
        dir: &paths.identities_dir,
        fs: &farm_fs,
        now_ms: deps.now_ms.as_ref(),
        pid,
        token,
        is_running: &is_running,
        sleep: &|_| {},
        stale_after_ms: None,
        retry_delay_ms: Some(0),
        max_attempts: Some(1),
    })
    .map_err(|error| match error {
        IdentityLockError::Busy {
            lock_path,
            holder_pid,
            ..
        } => {
            let holder = holder_pid.map_or_else(String::new, |held| format!(" (pid {held})"));
            DoorApiError::service_unavailable(format!(
                "Cannot remove identity \"{name}\": a launch of it{holder} is resyncing its directory and holds its lock at {lock_path}. Let that launch start, or stop it, then run the command again; nothing was changed."
            ))
        }
        lost @ IdentityLockError::Lost { .. } => {
            DoorApiError::service_unavailable(lost.to_string())
        }
    })?;
    let lock_file = format!(".{id}.lock");
    let removed = remove_identity(
        fs,
        paths,
        name,
        &live_pids,
        Some(&lock_file),
        tz_check(),
        pid,
        token,
    );
    resync.release(&farm_fs);
    removed.map_err(map_store_error)
}

fn identity_exists_on_disk(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
) -> Result<(), DoorApiError> {
    if !identity_exists(fs, paths, name).map_err(map_store_error)? {
        return Err(map_store_error(
            identity_not_found(fs, paths, name).map_err(map_store_error)?,
        ));
    }
    Ok(())
}

// ===========================================================================
// Execution Dispatcher for All 69 Procedures
// ===========================================================================

enum DispatchOutcome {
    Json(Value),
    Stream {
        stream: mpsc::Receiver<Result<SseFrame, DoorApiError>>,
    },
}

struct SseFrame {
    id: Option<String>,
    data: Value,
}

async fn run_config_procedure(
    deps: &DoorApiDeps,
    op_id: &str,
    input: &Value,
) -> Result<Value, DoorApiError> {
    let fs = deps.config_fs();
    let paths = &deps.paths;
    let tok = new_write_token(deps.now_ms.as_ref());
    let pid = deps.door_pid;

    match op_id {
        "config.identity.add" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let keep_keychain_login = input
                .get("keepKeychainLogin")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if identity_exists(&fs, paths, name).map_err(map_store_error)? {
                return Err(DoorApiError::conflict(format!(
                    "Identity \"{name}\" already exists."
                )));
            }
            if !is_file_name(name) {
                return Err(DoorApiError::bad_request(format!(
                    "Invalid identity name \"{name}\": a name may contain letters, numbers, '.', '_' or '-', and must not start with '.'."
                )));
            }
            let logged_ids: BTreeSet<String> =
                read_usage_log(&fs, Path::new(&paths.usage_log_dir), None)
                    .records
                    .into_iter()
                    .filter_map(|r| r.identity)
                    .collect();

            // Pick a free id resolving any async Keychain cache hits first.
            let mut keychain_cached_ids: BTreeSet<String> = BTreeSet::new();
            let chosen_id = loop {
                let candidate = agent_shim_core::stores::identities::free_identity_id_for_add(
                    &fs,
                    paths,
                    name,
                    &logged_ids,
                    Some(&|owner: &str| {
                        let candidate_id = owner.strip_prefix("identity ").unwrap_or(owner);
                        keychain_cached_ids.contains(candidate_id)
                    }),
                );
                if deps.keychain.is_darwin() {
                    let owner = identity_cache_key(&candidate);
                    match deps.keychain.cache_holds(&owner).await {
                        Ok(true) => {
                            keychain_cached_ids.insert(candidate);
                            continue;
                        }
                        Ok(false) => {}
                        Err(msg) => return Err(DoorApiError::service_unavailable(msg)),
                    }
                }
                break candidate;
            };

            if deps.keychain.is_darwin() {
                let id_dir = identity_directory(paths, &chosen_id);
                let id_dir_str = id_dir.to_string_lossy();
                deps.keychain
                    .require_no_login_conflict(&id_dir_str, name, keep_keychain_login)
                    .await
                    .map_err(DoorApiError::from)?;
            }

            // The write holds the names lock, so no rename or second add takes the name or the directory between the checks and the file.
            let _guard = door_names_lock(&fs, paths, deps, pid, &tok)?;
            remove_settled_name_renames(&fs, paths);
            guard_identity_add_name(&fs, paths, name).map_err(map_rename_error)?;
            let (_id, created) = add_identity(
                &fs,
                paths,
                name,
                None,
                Some(&chosen_id),
                &logged_ids,
                Some(&|owner: &str| {
                    let candidate_id = owner.strip_prefix("identity ").unwrap_or(owner);
                    keychain_cached_ids.contains(candidate_id)
                }),
                tz_check(),
                pid,
                &tok,
            )
            .map_err(map_store_error)?;
            Ok(json!({
                "action": "created",
                "kind": "identity",
                "name": name,
                "value": identity_write_view(&created),
            }))
        }

        "config.identity.set" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let has_label = input.get("label").is_some();
            let has_profile = input.get("defaultConfigProfile").is_some();
            let has_provider = input.get("provider").is_some();
            let has_ambient = input.get("allowAmbientCredential").is_some();
            let has_cred = input.get("credential").is_some();
            let has_anchors = input.get("anchors").is_some();
            let has_tool_login = input.get("toolLogin").is_some();
            let has_clear_tool = input.get("clearToolLogin").is_some();
            require_change(
                has_label
                    || has_profile
                    || has_provider
                    || has_ambient
                    || has_cred
                    || has_anchors
                    || has_tool_login
                    || has_clear_tool,
                "label, defaultConfigProfile, provider, allowAmbientCredential, credential, anchors, toolLogin or clearToolLogin",
            )?;
            identity_exists_on_disk(&fs, paths, name)?;
            if let Some(Value::String(prof)) = input.get("defaultConfigProfile") {
                require_profile_exists(&fs, paths, prof).map_err(map_store_error)?;
            }
            if let Some(Value::String(prov)) = input.get("provider")
                && !provider_exists(&fs, paths, prov).map_err(map_store_error)?
            {
                return Err(DoorApiError::not_found(format!(
                    "No provider named \"{prov}\"."
                )));
            }
            if let Some(tool_logins) = input.get("toolLogin").and_then(Value::as_array) {
                for entry in tool_logins {
                    if let Some(lender) = entry.get("lender").and_then(Value::as_str) {
                        identity_exists_on_disk(&fs, paths, lender)?;
                    }
                }
            }

            if let Some(v) = input.get("label") {
                let next = match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                };
                set_identity_label(&fs, paths, name, next, tz_check(), pid, &tok)
                    .map_err(map_store_error)?;
            }
            if let Some(v) = input.get("defaultConfigProfile") {
                let next = match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                };
                set_default_config_profile(&fs, paths, name, next, tz_check(), pid, &tok)
                    .map_err(map_store_error)?;
            }
            if let Some(v) = input.get("provider") {
                let next = match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                };
                set_identity_provider(&fs, paths, name, next, tz_check(), pid, &tok)
                    .map_err(map_store_error)?;
            }
            if let Some(allow) = input.get("allowAmbientCredential").and_then(Value::as_bool) {
                set_allow_ambient_credential(&fs, paths, name, allow, tz_check(), pid, &tok)
                    .map_err(map_store_error)?;
            }
            if let Some(cred_val) = input.get("credential") {
                if cred_val == &Value::Bool(false) {
                    set_identity_credential(
                        &fs,
                        paths,
                        name,
                        &IdentityCredentialChange::Clear,
                        tz_check(),
                        pid,
                        &tok,
                    )
                    .map_err(map_store_error)?;
                } else if let Some(obj) = cred_val.as_object() {
                    let existing_cache = read_identity(&fs, paths, name, tz_check())
                        .map_err(map_store_error)?
                        .and_then(|v| v.get("credential").and_then(|c| c.get("cache")).cloned());
                    let cache = merge_api_cache_field(obj.get("cache"), existing_cache.as_ref())?;
                    let change = IdentityCredentialChange::Update {
                        sources: obj.get("sources").and_then(Value::as_array).cloned(),
                        target: obj.get("target").and_then(Value::as_str).map(str::to_owned),
                        cache,
                    };
                    set_identity_credential(&fs, paths, name, &change, tz_check(), pid, &tok)
                        .map_err(map_store_error)?;
                }
            }
            if let Some(v) = input.get("anchors") {
                let next = match v {
                    Value::Bool(false) => None,
                    Value::Array(arr) => Some(arr.as_slice()),
                    _ => None,
                };
                set_identity_anchors(&fs, paths, name, next, tz_check(), pid, &tok)
                    .map_err(map_store_error)?;
            }
            if let Some(clear_surfaces) = input.get("clearToolLogin").and_then(Value::as_array) {
                for s in clear_surfaces {
                    if let Some(surface) = s.as_str() {
                        set_tool_login(&fs, paths, name, surface, None, tz_check(), pid, &tok)
                            .map_err(map_store_error)?;
                    }
                }
            }
            if let Some(tool_logins) = input.get("toolLogin").and_then(Value::as_array) {
                for entry in tool_logins {
                    if let (Some(surface), Some(lender)) = (
                        entry.get("surface").and_then(Value::as_str),
                        entry.get("lender").and_then(Value::as_str),
                    ) {
                        set_tool_login(
                            &fs,
                            paths,
                            name,
                            surface,
                            Some(lender),
                            tz_check(),
                            pid,
                            &tok,
                        )
                        .map_err(map_store_error)?;
                    }
                }
            }

            let updated = read_identity(&fs, paths, name, tz_check())
                .map_err(map_store_error)?
                .ok_or_else(|| {
                    DoorApiError::not_found(format!("Identity \"{name}\" not found."))
                })?;
            Ok(json!({
                "action": "updated",
                "kind": "identity",
                "name": name,
                "value": identity_write_view(&updated),
            }))
        }

        "config.identity.remove" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let confirm = input
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirmation(
                confirm,
                &format!("identity \"{name}\", its directory, and {REMOVED_STATE}"),
            )?;
            let removed_id = remove_identity_locked(&fs, paths, deps, name, pid, &tok)?;
            if deps.keychain.is_darwin() {
                let owner = identity_cache_key(&removed_id);
                deps.keychain
                    .delete_cache(&owner, name)
                    .await
                    .map_err(DoorApiError::from)?;
            }
            Ok(json!({
                "action": "removed",
                "kind": "identity",
                "name": name,
            }))
        }

        "config.identity.use" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            if pool_name_of(name).is_none() {
                identity_exists_on_disk(&fs, paths, name)?;
            }
            use_identity(&fs, paths, name, tz_check(), pid, &tok).map_err(map_store_error)?;
            Ok(json!({
                "action": "selected",
                "kind": "identity",
                "name": name,
            }))
        }

        "config.profile.add" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            add_profile(&fs, paths, name, &[], None, pid, &tok).map_err(map_store_error)?;
            let extends: Option<Vec<String>> =
                input.get("extends").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                });
            let description = input.get("description").and_then(Value::as_str);
            if extends.is_some() || description.is_some() {
                set_profile_metadata(
                    &fs,
                    paths,
                    name,
                    extends.as_deref(),
                    description.map(Some),
                    pid,
                    &tok,
                )
                .map_err(map_store_error)?;
            }
            Ok(json!({
                "action": "created",
                "kind": "profile",
                "name": name,
                "value": profile_write_view(&fs, paths, name)?,
            }))
        }

        "config.profile.set" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let category = input.get("category").and_then(Value::as_object).cloned();
            let entry = input.get("entry").and_then(Value::as_object).cloned();
            let extends_val = input.get("extends");
            let desc_val = input.get("description");
            let launch_val = input.get("launch");
            require_change(
                category.is_some()
                    || entry.is_some()
                    || extends_val.is_some()
                    || desc_val.is_some()
                    || launch_val.is_some(),
                "category, entry, extends, description or launch",
            )?;
            require_profile_exists(&fs, paths, name).map_err(map_store_error)?;

            let extends = extends_val.map(|v| match v {
                Value::Bool(false) => None,
                Value::Array(arr) => Some(
                    arr.iter()
                        .filter_map(|i| i.as_str().map(str::to_owned))
                        .collect(),
                ),
                _ => None,
            });
            let description = desc_val.map(|v| match v {
                Value::Bool(false) => None,
                Value::String(s) => Some(s.clone()),
                _ => None,
            });
            let mut change = ProfileChange {
                category,
                entry,
                extends,
                description,
                ..ProfileChange::default()
            };
            if let Some(launch) = launch_val.and_then(Value::as_object) {
                change.launch_skip_permissions =
                    launch.get("skipPermissions").and_then(Value::as_bool);
                change.launch_remote_control = launch.get("remoteControl").and_then(Value::as_bool);
                change.launch_headroom = launch.get("headroom").and_then(Value::as_bool);
                change.launch_track_usage = launch.get("trackUsage").and_then(Value::as_bool);
                change.launch_provider = launch.get("provider").map(|v| match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                });
                change.launch_claude_version = launch.get("claudeVersion").map(|v| match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                });
                change.launch_delay = launch.get("delay").map(|v| match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                });
                change.launch_pause = launch.get("pause").and_then(Value::as_bool);
                change.launch_explain = launch.get("explain").and_then(Value::as_bool);
                if let Some(pb) = launch.get("proxyBypass") {
                    change.launch_proxy_bypass = Some(match pb {
                        Value::Bool(false) => None,
                        Value::Array(arr) => {
                            let items: Vec<String> = arr
                                .iter()
                                .filter_map(|s| s.as_str().map(str::to_owned))
                                .collect();
                            let checked = checked_proxy_bypass(&items, "launch.proxyBypass")
                                .map_err(DoorApiError::bad_request)?;
                            Some(checked)
                        }
                        _ => None,
                    });
                }
                if let Some(sl) = launch.get("statusline").and_then(Value::as_object) {
                    let set = sl
                        .get("set")
                        .and_then(Value::as_object)
                        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                        .unwrap_or_default();
                    let unset = sl
                        .get("unset")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|s| s.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    change.launch_statusline = Some(StatuslineChange { set, unset });
                }
            }

            apply_profile_change(&fs, paths, name, &change, pid, &tok).map_err(map_store_error)?;
            Ok(json!({
                "action": "updated",
                "kind": "profile",
                "name": name,
                "value": profile_write_view(&fs, paths, name)?,
            }))
        }

        "config.profile.remove" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let confirm = input
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirmation(confirm, &format!("configuration profile \"{name}\""))?;
            remove_profile(&fs, paths, name).map_err(map_store_error)?;
            Ok(json!({
                "action": "removed",
                "kind": "profile",
                "name": name,
            }))
        }

        "config.profile.use" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            require_profile_exists(&fs, paths, name).map_err(map_store_error)?;
            let name_val = Value::String(name.to_owned());
            patch_global_config(
                &fs,
                paths,
                &[("defaultConfigProfile", Some(&name_val))],
                tz_check(),
                pid,
                &tok,
            )
            .map_err(map_store_error)?;
            Ok(json!({
                "action": "selected",
                "kind": "profile",
                "name": name,
            }))
        }

        "config.pool.add" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let identities_arr = input
                .get("identities")
                .and_then(Value::as_array)
                .ok_or_else(|| DoorApiError::bad_request("missing identities"))?;
            let identity_names: Vec<String> = identities_arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            agent_shim_core::stores::identities::require_identity_names(
                &fs,
                paths,
                &identity_names,
                tz_check(),
            )
            .map_err(map_store_error)?;
            let policy = PoolPolicy {
                preference: input
                    .get("preference")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                resume_on_limit: input.get("resumeOnLimit").and_then(Value::as_bool),
                compact_before_limit: input.get("compactBeforeLimit").and_then(Value::as_bool),
                compact_at_utilisation: input.get("compactAtUtilisation").and_then(Value::as_u64),
            };
            let created = add_pool(
                &fs,
                paths,
                name,
                identities_arr,
                &policy,
                tz_check(),
                pid,
                &tok,
            )
            .map_err(map_store_error)?;
            Ok(json!({
                "action": "created",
                "kind": "pool",
                "name": name,
                "value": created,
            }))
        }

        "config.pool.set" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let change = PoolChange {
                identities: input.get("identities").and_then(Value::as_array).cloned(),
                preference: input.get("preference").map(|v| match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                }),
                resume_on_limit: input.get("resumeOnLimit").and_then(Value::as_bool),
                compact_before_limit: input.get("compactBeforeLimit").and_then(Value::as_bool),
                compact_at_utilisation: input.get("compactAtUtilisation").map(|v| match v {
                    Value::Bool(false) => None,
                    Value::Number(n) => n.as_u64(),
                    _ => None,
                }),
            };
            require_change(
                change.is_non_empty(),
                "identities, preference, resumeOnLimit, compactBeforeLimit or compactAtUtilisation",
            )?;
            require_pool(&fs, paths, name, tz_check()).map_err(map_store_error)?;
            if let Some(ref ids) = change.identities {
                let names: Vec<String> = ids
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                agent_shim_core::stores::identities::require_identity_names(
                    &fs,
                    paths,
                    &names,
                    tz_check(),
                )
                .map_err(map_store_error)?;
            }
            let updated = change_pool(&fs, paths, name, &change, tz_check(), pid, &tok)
                .map_err(map_store_error)?;
            Ok(json!({
                "action": "updated",
                "kind": "pool",
                "name": name,
                "value": updated,
            }))
        }

        "config.pool.remove" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let confirm = input
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirmation(confirm, &format!("pool \"{name}\""))?;
            remove_pool(&fs, paths, name, tz_check(), pid, &tok).map_err(map_store_error)?;
            Ok(json!({
                "action": "removed",
                "kind": "pool",
                "name": name,
            }))
        }

        "config.pool.use" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            if !read_pools(&fs, paths, tz_check())
                .map_err(map_store_error)?
                .contains_key(name)
            {
                return Err(DoorApiError::not_found(format!(
                    "No pool named \"{name}\"."
                )));
            }
            use_identity(&fs, paths, &format!("pool:{name}"), tz_check(), pid, &tok)
                .map_err(map_store_error)?;
            Ok(json!({
                "action": "selected",
                "kind": "pool",
                "name": name,
            }))
        }

        "config.provider.add" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let cred = input
                .get("credential")
                .and_then(Value::as_object)
                .ok_or_else(|| DoorApiError::bad_request("missing credential"))?;
            let mut candidate = Map::new();
            if let Some(kind) = input.get("kind") {
                candidate.insert("kind".to_owned(), kind.clone());
            }
            if let Some(dn) = input.get("displayName") {
                candidate.insert("displayName".to_owned(), dn.clone());
            }
            if let Some(bu) = input.get("baseUrl") {
                candidate.insert("baseUrl".to_owned(), bu.clone());
            }
            if let Some(sources) = cred.get("sources") {
                candidate.insert("sources".to_owned(), sources.clone());
            }
            if let Some(target) = cred.get("target") {
                candidate.insert("target".to_owned(), target.clone());
            }
            if let Some(codex) = input.get("codex") {
                candidate.insert("codex".to_owned(), codex.clone());
            }
            let created = add_provider(
                &fs,
                paths,
                name,
                &Value::Object(candidate),
                parse_url_fn(),
                pid,
                &tok,
            )
            .map_err(map_store_error)?;
            let stored = match cred.get("cache") {
                None | Some(Value::Bool(false)) => created,
                Some(cache_val) => {
                    let mut patch = Map::new();
                    patch.insert("cache".to_owned(), cache_val.clone());
                    update_provider(
                        &fs,
                        paths,
                        name,
                        &Value::Object(patch),
                        parse_url_fn(),
                        pid,
                        &tok,
                    )
                    .map_err(map_store_error)?
                }
            };
            Ok(json!({
                "action": "created",
                "kind": "provider",
                "name": name,
                "value": provider_write_view(name, &stored),
            }))
        }

        "config.provider.set" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            require_change(
                input.get("displayName").is_some()
                    || input.get("baseUrl").is_some()
                    || input.get("credential").is_some()
                    || input.get("codex").is_some(),
                "displayName, baseUrl, credential or codex",
            )?;
            let existing = read_provider(&fs, paths, name, parse_url_fn())
                .map_err(map_store_error)?
                .ok_or_else(|| DoorApiError::not_found(format!("No provider named \"{name}\".")))?;
            let existing_kind = existing
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("http");
            let cred_obj = input.get("credential").and_then(Value::as_object);
            let cred_has_sources = cred_obj.and_then(|c| c.get("sources")).is_some();
            if let Some(next_base_url) = input.get("baseUrl").and_then(Value::as_str)
                && existing_kind == "http"
                && existing.get("baseUrl").and_then(Value::as_str) != Some(next_base_url)
                && !cred_has_sources
            {
                return Err(DoorApiError::bad_request(format!(
                    "Changing the base URL of provider \"{name}\" requires a credential block in the same call: the stored credential is not sent to a different endpoint."
                )));
            }
            let existing_cache = if existing_kind == "router" {
                None
            } else {
                existing
                    .get("credential")
                    .and_then(|c| c.get("cache"))
                    .cloned()
            };
            let merged_cache = if existing_kind == "router" {
                None
            } else {
                merge_api_cache_field(
                    cred_obj.and_then(|c| c.get("cache")),
                    existing_cache.as_ref(),
                )?
            };
            let mut patch = Map::new();
            if let Some(dn) = input.get("displayName") {
                patch.insert("displayName".to_owned(), dn.clone());
            }
            if let Some(bu) = input.get("baseUrl") {
                patch.insert("baseUrl".to_owned(), bu.clone());
            }
            if let Some(sources) = cred_obj.and_then(|c| c.get("sources")) {
                patch.insert("sources".to_owned(), sources.clone());
            }
            if let Some(target) = cred_obj.and_then(|c| c.get("target")) {
                patch.insert("target".to_owned(), target.clone());
            }
            if let Some(cache_change) = merged_cache {
                patch.insert(
                    "cache".to_owned(),
                    cache_change.unwrap_or(Value::Bool(false)),
                );
            }
            if let Some(codex) = input.get("codex") {
                patch.insert("codex".to_owned(), codex.clone());
            }
            let updated = update_provider(
                &fs,
                paths,
                name,
                &Value::Object(patch),
                parse_url_fn(),
                pid,
                &tok,
            )
            .map_err(map_store_error)?;
            Ok(json!({
                "action": "updated",
                "kind": "provider",
                "name": name,
                "value": provider_write_view(name, &updated),
            }))
        }

        "config.provider.remove" => {
            let name = input
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing name"))?;
            let confirm = input
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirmation(confirm, &format!("provider \"{name}\""))?;
            if !provider_exists(&fs, paths, name).map_err(map_store_error)? {
                return Err(DoorApiError::not_found(format!(
                    "No provider named \"{name}\"."
                )));
            }
            remove_provider(&fs, paths, name).map_err(map_store_error)?;
            Ok(json!({
                "action": "removed",
                "kind": "provider",
                "name": name,
            }))
        }

        "config.rule.add" => {
            let rule_path = input
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing path"))?;
            let config_profile = input
                .get("configProfile")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let identity = input
                .get("identity")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(ref sel) = identity {
                require_rule_selector(&fs, paths, sel, tz_check()).map_err(map_store_error)?;
            }
            if let Some(ref prof) = config_profile {
                require_profile_exists(&fs, paths, prof).map_err(map_store_error)?;
            }
            let created = add_directory_rule(
                &fs,
                paths,
                rule_path,
                &AddDirectoryRuleOptions {
                    config_profile,
                    identity,
                },
                pid,
                &tok,
            )
            .map_err(map_store_error)?;
            Ok(json!({
                "action": "created",
                "kind": "rule",
                "name": rule_path,
                "value": created,
            }))
        }

        "config.rule.set" => {
            let rule_path = input
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing path"))?;
            let prof_val = input.get("configProfile");
            let id_val = input.get("identity");
            require_change(
                prof_val.is_some() || id_val.is_some(),
                "configProfile or identity",
            )?;
            if let Some(Value::String(sel)) = id_val {
                require_rule_selector(&fs, paths, sel, tz_check()).map_err(map_store_error)?;
            }
            if let Some(Value::String(prof)) = prof_val {
                require_profile_exists(&fs, paths, prof).map_err(map_store_error)?;
            }
            let opts = UpdateDirectoryRuleOptions {
                config_profile: prof_val.map(|v| match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                }),
                identity: id_val.map(|v| match v {
                    Value::Bool(false) => None,
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                }),
            };
            let updated = update_directory_rule(&fs, paths, rule_path, &opts, pid, &tok)
                .map_err(map_store_error)?;
            Ok(json!({
                "action": "updated",
                "kind": "rule",
                "name": rule_path,
                "value": updated,
            }))
        }

        "config.rule.remove" => {
            let rule_path = input
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing path"))?;
            let confirm = input
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirmation(confirm, &format!("the directory rule for \"{rule_path}\""))?;
            remove_directory_rule(&fs, paths, rule_path, pid, &tok).map_err(map_store_error)?;
            Ok(json!({
                "action": "removed",
                "kind": "rule",
                "name": rule_path,
            }))
        }

        "config.route.set" => {
            let scope = parse_route_scope(
                input
                    .get("scope")
                    .ok_or_else(|| DoorApiError::bad_request("missing scope"))?,
            )?;
            let model = input
                .get("model")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing model"))?;
            let target = input
                .get("target")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing target"))?;

            let providers: BTreeSet<String> =
                list_provider_names(&fs, Path::new(&paths.providers_dir))
                    .map_err(map_store_error)?
                    .into_iter()
                    .collect();
            let identities: BTreeSet<String> = list_identities(&fs, paths, tz_check())
                .map_err(map_store_error)?
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            let profiles: BTreeSet<String> = list_profile_names(&fs, paths)
                .map_err(map_store_error)?
                .into_iter()
                .collect();
            let pools: BTreeSet<String> = read_pools(&fs, paths, tz_check())
                .map_err(map_store_error)?
                .keys()
                .cloned()
                .collect();
            let global = read_global_config(&fs, paths, tz_check())
                .map_err(map_store_error)?
                .map(|o| o.value);
            let models_val = global.as_ref().and_then(|g| g.get("models"));
            let virtual_models: BTreeSet<String> = models_val
                .and_then(|m| m.get("virtual"))
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();

            let mut targets = Vec::new();
            for p_name in &providers {
                if let Ok(Some(prov)) = read_provider(&fs, paths, p_name, parse_url_fn()) {
                    if let Some(arr) = prov.get("pickerModels").and_then(Value::as_array) {
                        for entry in arr {
                            if let Some(m) = entry.get("model").and_then(Value::as_str) {
                                targets.push(format!("{p_name}/{m}"));
                            }
                        }
                    }
                    if let Some(codex_models) = prov
                        .get("codex")
                        .and_then(|c| c.get("models"))
                        .and_then(Value::as_object)
                    {
                        for m in codex_models.values().filter_map(Value::as_str) {
                            targets.push(format!("{p_name}/{m}"));
                        }
                    }
                }
            }
            let assertions = agent_shim_core::models::IdentityAssertions::default();
            let settings: Vec<(String, Value)> = models_val
                .and_then(|m| m.get("families"))
                .and_then(Value::as_object)
                .map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            let built_families =
                agent_shim_core::families::build_families(&targets, &assertions, &settings);
            let family_fn = |key: &str| {
                agent_shim_core::families::family_named(
                    &built_families,
                    &format!("{}{key}", agent_shim_core::families::FAMILY_PREFIX),
                )
                .is_some()
            };
            let names = OverrideNames {
                providers,
                identities,
                profiles,
                pools,
                virtual_models,
                family: &family_fn,
            };
            if let Some(problem) = override_scope_problem(&scope, &names) {
                return Err(DoorApiError::bad_request(format!(
                    "Cannot set an override {}: {problem}.",
                    describe_route_scope(&scope)
                )));
            }
            if let Some(problem) = override_target_problem(target, &names, None) {
                return Err(DoorApiError::bad_request(format!(
                    "Cannot route {model:?} to {target:?}: {problem}."
                )));
            }
            let current = read_route_overrides(&fs, paths).map_err(map_store_error)?;
            let next = with_route_override(&current, &scope, model, Some(target))
                .map_err(map_store_error)?;
            write_route_overrides(&fs, paths, &next, pid, &tok).map_err(map_store_error)?;
            let stored = override_key_of(model);
            Ok(json!({
                "action": "updated",
                "kind": "route",
                "name": stored,
                "value": {
                    "scope": scope.scope_label(),
                    "model": stored,
                    "target": target,
                }
            }))
        }

        "config.route.remove" => {
            let scope = parse_route_scope(
                input
                    .get("scope")
                    .ok_or_else(|| DoorApiError::bad_request("missing scope"))?,
            )?;
            let model = input
                .get("model")
                .and_then(Value::as_str)
                .ok_or_else(|| DoorApiError::bad_request("missing model"))?;
            let confirm = input
                .get("confirm")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            require_confirmation(confirm, &format!("the route override of \"{model}\""))?;
            let before = read_route_overrides_for_repair(&fs, paths).map_err(map_store_error)?;
            let next =
                with_route_override(&before, &scope, model, None).map_err(map_store_error)?;
            write_route_overrides(&fs, paths, &next, pid, &tok).map_err(map_store_error)?;
            let removed = stored_override_keys(&before, &scope, model);
            Ok(json!({
                "action": "removed",
                "kind": "route",
                "name": override_key_of(model),
                "removed": removed,
            }))
        }

        other => Err(DoorApiError::internal_error(format!(
            "unhandled config procedure: {other}"
        ))),
    }
}

async fn dispatch_procedure(
    deps: &Arc<DoorApiDeps>,
    spec: ProcedureSpec,
    input: Value,
    last_event_id: Option<&str>,
    after_response: &mut Vec<PostResponseCallback>,
    cancel_rx: watch::Receiver<bool>,
) -> Result<DispatchOutcome, DoorApiError> {
    match spec.operation_id {
        // --- Remote Control ---
        "rc.list" => Ok(DispatchOutcome::Json(json!({ "sessions": deps.rc.list() }))),

        "rc.status" => {
            let session = input.get("session").and_then(Value::as_str);
            let raw_statuses = deps.rc.status_of(session);
            if let Some(id) = session
                && !raw_statuses
                    .iter()
                    .any(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
            {
                return Err(DoorApiError::not_found(rc_session_not_observed_message(id)));
            }
            let ids: Vec<String> = raw_statuses
                .iter()
                .map(|entry| {
                    entry
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect();
            let mut routes = deps.rc.routes_of(&ids).await;
            let mut enriched = Vec::with_capacity(raw_statuses.len());
            for (mut entry, id) in raw_statuses.into_iter().zip(&ids) {
                let server_state = deps.rc.server_state_of(id).await;
                if let Value::Object(ref mut map) = entry {
                    map.insert("route".to_owned(), routes.remove(id).unwrap_or_default());
                    map.insert("serverState".to_owned(), server_state);
                }
                enriched.push(entry);
            }
            Ok(DispatchOutcome::Json(json!({ "statuses": enriched })))
        }

        "rc.pending" => {
            let session = input.get("session").and_then(Value::as_str);
            let pending = deps.rc.pending_of(session);
            let statuses = deps.rc.status_of(session);
            if let Some(id) = session
                && statuses.is_empty()
            {
                return Err(DoorApiError::not_found(rc_session_not_observed_message(id)));
            }
            let dropped: Vec<Value> = statuses
                .iter()
                .filter_map(|s| {
                    let count = s.get("pendingDropped")?.clone();
                    let sid = s.get("id")?.clone();
                    Some(json!({ "sessionId": sid, "count": count }))
                })
                .collect();
            let mut obj = Map::new();
            obj.insert("pending".to_owned(), Value::Array(pending));
            if !dropped.is_empty() {
                obj.insert("dropped".to_owned(), Value::Array(dropped));
            }
            Ok(DispatchOutcome::Json(Value::Object(obj)))
        }

        "rc.send" => {
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let text = input
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match deps.rc.inject(session, text).await {
                RcWriteResult::Ok { sequence_nums, .. } => Ok(DispatchOutcome::Json(json!({
                    "session": session,
                    "sequenceNums": sequence_nums,
                }))),
                RcWriteResult::Err(err) => Err(err.into_api_error()),
            }
        }

        "rc.answer" => {
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let request = input
                .get("request")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let approve = input
                .get("approve")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let message = if approve {
                None
            } else {
                input.get("text").and_then(Value::as_str).map(str::to_owned)
            };
            let choices = input.get("choices").cloned();
            match deps
                .rc
                .answer(
                    session,
                    request,
                    RcAnswerDecision {
                        approve,
                        message,
                        choices,
                    },
                )
                .await
            {
                RcWriteResult::Ok { sequence_nums, .. } => Ok(DispatchOutcome::Json(json!({
                    "session": session,
                    "request": request,
                    "sequenceNums": sequence_nums,
                }))),
                RcWriteResult::Err(err) => Err(err.into_api_error()),
            }
        }

        "rc.interrupt"
        | "rc.setModel"
        | "rc.setPermissionMode"
        | "rc.endSession"
        | "rc.getUsage"
        | "rc.getContextUsage"
        | "rc.readFile"
        | "rc.fileSuggestions"
        | "rc.keepAlive"
        | "rc.mcpStatus"
        | "rc.mcpReconnect"
        | "rc.mcpAuthenticate"
        | "rc.mcpOAuthCallbackUrl"
        | "rc.teleport" => {
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (is_plain_write, res) = match spec.operation_id {
                "rc.interrupt" => (false, deps.rc.interrupt(session).await),
                "rc.setModel" => {
                    let model = input
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (false, deps.rc.set_model(session, model).await)
                }
                "rc.setPermissionMode" => {
                    let mode = input
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (false, deps.rc.set_permission_mode(session, mode).await)
                }
                "rc.endSession" => {
                    let reason = input.get("reason").and_then(Value::as_str);
                    (false, deps.rc.end_session(session, reason).await)
                }
                "rc.getUsage" => {
                    let skip = input.get("skipBehaviors").and_then(Value::as_bool);
                    (false, deps.rc.get_usage(session, skip).await)
                }
                "rc.getContextUsage" => {
                    let detail = input.get("detail").and_then(Value::as_str);
                    (false, deps.rc.get_context_usage(session, detail).await)
                }
                "rc.readFile" => {
                    let path = input
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let opts = RcReadFileOptions {
                        max_bytes: input.get("maxBytes").and_then(Value::as_u64),
                        encoding: input
                            .get("encoding")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    };
                    (false, deps.rc.read_file(session, path, opts).await)
                }
                "rc.fileSuggestions" => {
                    let query = input
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (false, deps.rc.file_suggestions(session, query).await)
                }
                "rc.keepAlive" => (true, deps.rc.keep_alive(session).await),
                "rc.mcpStatus" => (false, deps.rc.mcp_status(session).await),
                "rc.mcpReconnect" => {
                    let srv = input
                        .get("serverName")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (false, deps.rc.mcp_reconnect(session, srv).await)
                }
                "rc.mcpAuthenticate" => {
                    let srv = input
                        .get("serverName")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let redirect = input
                        .get("redirectUri")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (
                        false,
                        deps.rc.mcp_authenticate(session, srv, redirect).await,
                    )
                }
                "rc.mcpOAuthCallbackUrl" => {
                    let srv = input
                        .get("serverName")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let cb = input
                        .get("callbackUrl")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (
                        false,
                        deps.rc.mcp_oauth_callback_url(session, srv, cb).await,
                    )
                }
                "rc.teleport" => {
                    let marker = input
                        .get("marker")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (true, deps.rc.teleport(session, marker).await)
                }
                _ => unreachable!(),
            };
            match res {
                RcWriteResult::Ok {
                    sequence_nums,
                    request_id,
                } => {
                    if is_plain_write {
                        Ok(DispatchOutcome::Json(json!({
                            "session": session,
                            "sequenceNums": sequence_nums,
                        })))
                    } else {
                        let req_id = request_id.ok_or_else(|| {
                            DoorApiError::internal_error(
                                "the control request was delivered but the door cannot name the request id it minted, so the worker's answer cannot be matched",
                            )
                        })?;
                        Ok(DispatchOutcome::Json(json!({
                            "session": session,
                            "request": req_id,
                            "sequenceNums": sequence_nums,
                        })))
                    }
                }
                RcWriteResult::Err(err) => Err(err.into_api_error()),
            }
        }

        "rc.archive" | "rc.unarchive" => {
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let force = input.get("force").and_then(Value::as_bool).unwrap_or(false);
            let res = if spec.operation_id == "rc.archive" {
                deps.rc.archive(session, force).await
            } else {
                deps.rc.unarchive(session, force).await
            };
            match res {
                RcLifecycleResult::Ok { before, after } => Ok(DispatchOutcome::Json(json!({
                    "session": session,
                    "before": before,
                    "after": after,
                }))),
                RcLifecycleResult::Err(err) => Err(err.into_api_error()),
            }
        }

        "rc.rename" => {
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let title = input
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match deps.rc.rename(session, title).await {
                RcTitleResult::Ok { title } => Ok(DispatchOutcome::Json(json!({
                    "session": session,
                    "title": title,
                }))),
                RcTitleResult::Err(err) => Err(err.into_api_error()),
            }
        }

        "rc.goalGet"
        | "rc.goalSet"
        | "rc.goalClear"
        | "rc.compact"
        | "rc.compactWithInstructions"
        | "rc.turn" => {
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let opts = RcSessionCommandOptions {
                wait_ms: input.get("waitMs").and_then(Value::as_u64),
            };
            let res = match spec.operation_id {
                "rc.goalGet" => deps.rc.goal_get(session, opts).await,
                "rc.goalSet" => {
                    let cond = input
                        .get("condition")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    deps.rc.goal_set(session, cond, opts).await
                }
                "rc.goalClear" => deps.rc.goal_clear(session, opts).await,
                "rc.compact" => deps.rc.compact(session, None, opts).await,
                "rc.compactWithInstructions" => {
                    let inst = input
                        .get("instructions")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    deps.rc.compact(session, Some(inst), opts).await
                }
                "rc.turn" => {
                    let text = input
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    deps.rc.turn(session, text, opts).await
                }
                _ => unreachable!(),
            };
            match res {
                RcCommandResult::Ok(mut report) => {
                    if let Value::Object(ref mut map) = report {
                        map.insert("session".to_owned(), Value::String(session.to_owned()));
                    }
                    Ok(DispatchOutcome::Json(report))
                }
                RcCommandResult::Err(err) => Err(err.into_api_error()),
            }
        }

        "rc.subscribe" => {
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let queue = Arc::new(Mutex::new(VecDeque::with_capacity(
                DOOR_EVENT_BUFFER_EVENTS,
            )));
            let notify = Arc::new(Notify::new());
            let q_cb = Arc::clone(&queue);
            let n_cb = Arc::clone(&notify);
            let guard = deps
                .fanout
                .subscribe(session.as_deref(), move |ev: &RcStreamEvent| {
                    let mut q = q_cb.lock().expect("rc stream queue lock");
                    if q.len() >= DOOR_EVENT_BUFFER_EVENTS {
                        q.pop_front();
                    }
                    q.push_back(ev.clone());
                    n_cb.notify_one();
                });
            let (tx, rx) = mpsc::channel(32);
            let mut cancel = cancel_rx;
            tokio::spawn(async move {
                let _hold = guard;
                loop {
                    let item = { queue.lock().expect("rc stream queue lock").pop_front() };
                    if let Some(ev) = item {
                        let frame = SseFrame {
                            id: ev.sequence_num().map(|n| n.to_string()),
                            data: ev.to_json(),
                        };
                        if tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    tokio::select! {
                        () = notify.notified() => {}
                        _ = cancel.changed() => {
                            if *cancel.borrow() {
                                break;
                            }
                        }
                    }
                }
            });
            Ok(DispatchOutcome::Stream { stream: rx })
        }

        // --- rcSessions ---
        "rcSessions.events" => {
            let since_owned = last_event_id
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    input
                        .get("since")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mut follower = follow_rc_session_events(
                &deps.session_events,
                since_owned.as_deref(),
                session,
                cancel_rx,
            );
            // Fix the follower's start synchronously BEFORE sending response headers so an
            // expired cursor fails cleanly with HTTP 410 GONE naming `head`.
            follower.check_start_cursor().map_err(
                |RcSessionEventCursorExpiredError { message, head }| {
                    DoorApiError::gone(message, head)
                },
            )?;
            let (tx, rx) = mpsc::channel(32);
            tokio::spawn(async move {
                loop {
                    match follower.next().await {
                        Ok(Some(ev)) => {
                            let frame = SseFrame {
                                id: Some(ev.cursor.clone()),
                                data: ev.to_json(),
                            };
                            if tx.send(Ok(frame)).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(crate::events::RcEventFollowError::Expired(e)) => {
                            let _ = tx.send(Err(DoorApiError::gone(e.message, e.head))).await;
                            break;
                        }
                        Err(crate::events::RcEventFollowError::Cancelled) => break,
                    }
                }
            });
            Ok(DispatchOutcome::Stream { stream: rx })
        }

        "rcSessions.eventsPage" => {
            let since = input.get("since").and_then(Value::as_str);
            let session = input.get("session").and_then(Value::as_str);
            let limit = input
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok());
            Ok(DispatchOutcome::Json(
                deps.session_events.read(since, session, limit).to_json(),
            ))
        }

        // --- usage ---
        "usage.list" => {
            let snaps: Vec<Value> = deps
                .read_usage_snapshots()?
                .iter()
                .map(UsageSnapshot::to_json)
                .collect();
            Ok(DispatchOutcome::Json(json!({ "snapshots": snaps })))
        }

        "usage.resets" => {
            let snaps = deps.read_usage_snapshots()?;
            let sched = collect_resets(&snaps, (deps.now_ms)());
            Ok(DispatchOutcome::Json(sched.to_json()))
        }

        "usage.effectiveWindow" => {
            let identity = input
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let provider = input
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or(ANTHROPIC_PROVIDER);
            let snapshot = deps.read_usage_snapshot_of(identity)?.ok_or_else(|| {
                DoorApiError::not_found(format!(
                    "identity {identity} has no usage snapshot yet, so no quota window has been observed for it"
                ))
            })?;
            let now = (deps.now_ms)();
            let rate_limit = snapshot
                .providers
                .get(provider)
                .and_then(|p| p.rate_limit.as_ref());
            let mut out = Map::new();
            out.insert("identity".to_owned(), Value::String(snapshot.identity));
            out.insert("provider".to_owned(), Value::String(provider.to_owned()));
            if let Some(rl) = rate_limit {
                out.insert(
                    "observedAt".to_owned(),
                    Value::String(rl.observed_at.clone()),
                );
                if let Some(ref unified) = rl.unified {
                    if let Some(ref fh) = unified.five_hour {
                        out.insert("fiveHour".to_owned(), effective_window_json(fh, now));
                    }
                    if let Some(ref sd) = unified.seven_day {
                        out.insert("sevenDay".to_owned(), effective_window_json(sd, now));
                    }
                }
            }
            Ok(DispatchOutcome::Json(Value::Object(out)))
        }

        "usage.live" => {
            let session = input.get("session").and_then(Value::as_str);
            let sessions = deps.rc.live_rate_limits(session);
            if let Some(sid) = session
                && sessions.is_empty()
            {
                let observed = deps
                    .rc
                    .list()
                    .iter()
                    .any(|s| s.get("id").and_then(Value::as_str) == Some(sid));
                if observed {
                    return Err(DoorApiError::not_found(format!(
                        "session {sid} has filed no rate_limit_event on its stream yet: the worker emits one only once a turn has completed, so retry after this session's next turn"
                    )));
                }
                return Err(DoorApiError::not_found(rc_session_not_observed_message(
                    sid,
                )));
            }
            let latest = deps.rc.latest_rate_limit();
            let mut obj = Map::new();
            if let Some(l) = latest {
                obj.insert("latest".to_owned(), l);
            }
            obj.insert("sessions".to_owned(), Value::Array(sessions));
            Ok(DispatchOutcome::Json(Value::Object(obj)))
        }

        // --- frontdoor ---
        "frontdoor.status" => Ok(DispatchOutcome::Json(deps.read_door_status().to_json())),

        "frontdoor.sessions" => {
            let status = deps.read_door_status();
            let sessions: Vec<Value> = status
                .sessions
                .iter()
                .map(FrontDoorSessionStatus::to_json)
                .collect();
            Ok(DispatchOutcome::Json(json!({ "sessions": sessions })))
        }

        "frontdoor.refreshCatalogues" => {
            (deps.refresh_catalogues)();
            Ok(DispatchOutcome::Json(json!({ "requested": true })))
        }

        "frontdoor.restart" => {
            let restart = Arc::clone(&deps.restart_door);
            after_response.push(Box::new(move || restart()));
            Ok(DispatchOutcome::Json(json!({
                "action": "restarting",
                "previousPid": deps.door_pid,
            })))
        }

        // --- check / doctor / pool / update / codex / launch ---
        "check.run" => {
            let path = input
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let identity = input
                .get("identity")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let report = (deps.check_report)(path, identity)
                .await
                .map_err(DoorApiError::bad_request)?;
            Ok(DispatchOutcome::Json(check_report_to_json(&report)))
        }

        "doctor.run" => {
            let report = (deps.doctor_report)()
                .await
                .map_err(DoorApiError::internal_error)?;
            let val = doctor_report_to_json(&report);
            // Strip top-level summary/checked fields or adapt to DoctorRunOutput { ok, findings }
            let findings = val.get("findings").cloned().unwrap_or_else(|| json!([]));
            let ok = val.get("ok").and_then(Value::as_bool).unwrap_or_else(|| {
                !report.findings.iter().any(|f| {
                    matches!(
                        f.severity,
                        agent_shim_core::doctor::report::DoctorSeverity::Fail
                    )
                })
            });
            Ok(DispatchOutcome::Json(json!({
                "ok": ok,
                "findings": findings,
            })))
        }

        "pool.pick" => {
            let pool = input
                .get("pool")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let path = input
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match (deps.pool_pick)(pool, path).map_err(DoorApiError::bad_request)? {
                Some(report) => Ok(DispatchOutcome::Json(report)),
                None => {
                    let fs = deps.config_fs();
                    let live: Vec<String> = read_pools(&fs, &deps.paths, tz_check())
                        .map_err(map_store_error)?
                        .keys()
                        .cloned()
                        .collect();
                    let msg = if live.is_empty() {
                        format!("no pools are configured, so none is named {pool}")
                    } else {
                        let quoted = live
                            .iter()
                            .map(|n| format!("\"{n}\""))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("no pool is named {pool}; the live pools are {quoted}")
                    };
                    Err(DoorApiError::not_found(msg))
                }
            }
        }

        "update.check" => {
            let out = (deps.check_for_update)()
                .await
                .map_err(DoorApiError::from)?;
            Ok(DispatchOutcome::Json(out))
        }

        "codex.status" => Ok(DispatchOutcome::Json((deps.codex_status)())),

        "codex.logout" => Ok(DispatchOutcome::Json((deps.codex_logout)().await)),

        "launch.resolve" => {
            let path = input
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let argv: Vec<String> = input
                .get("argv")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let env: BTreeMap<String, String> = input
                .get("env")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            let resolved = (deps.resolve_launch)(path, argv, env).await?;
            Ok(DispatchOutcome::Json(resolved))
        }

        // --- agentTrees ---
        "agentTrees.list" => {
            let identity = input.get("identity").and_then(Value::as_str);
            let all = input.get("all").and_then(Value::as_bool);
            let items = (deps.session_list)(identity, all).map_err(DoorApiError::bad_request)?;
            let out: Vec<Value> = items
                .into_iter()
                .map(|item| {
                    let mut val = item.summary.to_json();
                    if let Value::Object(ref mut map) = val {
                        map.insert(
                            "identities".to_owned(),
                            Value::Array(item.identities.into_iter().map(Value::String).collect()),
                        );
                    }
                    val
                })
                .collect();
            Ok(DispatchOutcome::Json(Value::Array(out)))
        }

        "agentTrees.show" => {
            let session = input
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let identity = input.get("identity").and_then(Value::as_str);
            let view = (deps.session_show)(session, identity).map_err(DoorApiError::bad_request)?;
            let live = deps.rc.live_tasks();
            let merged: MergedAgentTree = merge_live_tasks(&view.tree, &live);
            let mut val = merged.to_json();
            if let Value::Object(ref mut map) = val {
                map.insert(
                    "identities".to_owned(),
                    Value::Array(view.identities.into_iter().map(Value::String).collect()),
                );
            }
            Ok(DispatchOutcome::Json(val))
        }

        // --- events ---
        "events.subscribe" => {
            let sources: Option<Vec<String>> =
                input.get("sources").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                });
            if let Some(ref asked) = sources {
                let live = deps.events.sources();
                let unknown: Vec<String> = asked
                    .iter()
                    .filter(|s| !live.contains(s))
                    .map(|s| format!("\"{s}\""))
                    .collect();
                if !unknown.is_empty() {
                    let live_str = live
                        .iter()
                        .map(|s| format!("\"{s}\""))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(DoorApiError::not_found(format!(
                        "the door publishes no event source named {}; the live sources are {live_str}",
                        unknown.join(", ")
                    )));
                }
            }
            let mut stream = deps.events.stream(sources.as_deref());
            let (tx, rx) = mpsc::channel(32);
            let mut cancel = cancel_rx;
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        next = stream.next() => {
                            let Some(ev) = next else { break; };
                            let frame = SseFrame {
                                id: Some(ev.sequence.to_string()),
                                data: ev.to_json(),
                            };
                            if tx.send(Ok(frame)).await.is_err() {
                                break;
                            }
                        }
                        _ = cancel.changed() => {
                            if *cancel.borrow() {
                                break;
                            }
                        }
                    }
                }
                stream.close();
            });
            Ok(DispatchOutcome::Stream { stream: rx })
        }

        // --- config.* ---
        op if op.starts_with("config.") => {
            let val = run_config_procedure(deps, op, &input).await?;
            Ok(DispatchOutcome::Json(val))
        }

        other => Err(DoorApiError::internal_error(format!(
            "unregistered door API procedure: {other}"
        ))),
    }
}

fn effective_window_json(window: &QuotaWindow, now_ms: f64) -> Value {
    let eff = effective_window(window, now_ms);
    let mut obj = Map::new();
    obj.insert("reset".to_owned(), Value::Bool(eff.reset));
    if let Some(u) = eff.utilization {
        obj.insert("utilization".to_owned(), json!(u));
    }
    if let Some(r) = eff.resets_at_ms {
        obj.insert("resetsAtMs".to_owned(), json!(r));
    }
    if let Some(s) = eff.status {
        obj.insert("status".to_owned(), Value::String(s));
    }
    Value::Object(obj)
}

// ===========================================================================
// Request Auth, Query & Body Parsing
// ===========================================================================

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let prefix = "bearer ";
    (raw.len() >= prefix.len() && raw[..prefix.len()].eq_ignore_ascii_case(prefix))
        .then(|| &raw[prefix.len()..])
}

fn percent_decode(raw: &str) -> String {
    fn hex_val(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// The input of a REST GET of the typed API.
fn query_input(query: Option<&str>) -> Value {
    rest_query::input_of(
        query
            .unwrap_or_default()
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(name), percent_decode(value))
            }),
    )
}

fn decode_query_object(query: Option<&str>) -> Value {
    let mut obj = Map::new();
    let Some(q) = query.filter(|s| !s.is_empty()) else {
        return Value::Object(obj);
    };
    let mut multi_arrays: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let key_decoded = percent_decode(raw_k);
        let key = key_decoded
            .strip_suffix("[]")
            .unwrap_or(&key_decoded)
            .to_owned();
        let val = percent_decode(raw_v);
        if key == "sources" || key_decoded.ends_with("[]") {
            multi_arrays
                .entry(key)
                .or_default()
                .push(Value::String(val));
        } else {
            obj.insert(key, Value::String(val));
        }
    }
    for (k, arr) in multi_arrays {
        obj.insert(k, Value::Array(arr));
    }
    Value::Object(obj)
}

async fn read_capped_json_body(body: BoxBody) -> Result<Option<Value>, DoorApiError> {
    let Some(bytes) = collect_body_bounded(body, CONTROL_BODY_CAP_BYTES)
        .await
        .map_err(|err| DoorApiError::bad_request(err.to_string()))?
    else {
        return Err(DoorApiError::payload_too_large(
            "request body exceeds the 10 MiB control body cap",
        ));
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| DoorApiError::malformed())
}

fn json_error_response(err: &DoorApiError, wrap_rpc_json: bool) -> Response<BoxBody> {
    let payload = if wrap_rpc_json {
        json!({ "json": err.to_json() })
    } else {
        err.to_json()
    };
    let bytes = Bytes::from(payload.to_string());
    let len = bytes.len().to_string();
    Response::builder()
        .status(err.status)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(CONTENT_LENGTH, len)
        .body(full_body(bytes))
        .unwrap_or_else(|_| Response::new(empty_body()))
}

fn json_ok_response(val: &Value, after_response: Vec<PostResponseCallback>) -> Response<BoxBody> {
    let bytes = Bytes::from(val.to_string());
    let len = bytes.len().to_string();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(CONTENT_LENGTH, len)
        .body(after_response_body(bytes, after_response))
        .unwrap_or_else(|_| Response::new(empty_body()))
}

#[derive(Clone, Copy)]
enum SseWireMode {
    Rest,
    Rpc,
}

const SSE_COMMENT: &[u8] = b": \n\n";
const SSE_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(15);

fn sse_response(
    mode: SseWireMode,
    mut rx: mpsc::Receiver<Result<SseFrame, DoorApiError>>,
) -> Response<BoxBody> {
    let (body_tx, body_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        // A comment opens the stream and one keeps it alive while nothing happens, so no client's idle limit ends it.
        let _ = body_tx.send(Ok(Bytes::from_static(SSE_COMMENT))).await;
        let mut keep_alive = tokio::time::interval(SSE_KEEP_ALIVE);
        keep_alive.tick().await;
        loop {
            let item = tokio::select! {
                item = rx.recv() => item,
                _ = keep_alive.tick() => {
                    if body_tx.send(Ok(Bytes::from_static(SSE_COMMENT))).await.is_err() {
                        break;
                    }
                    continue;
                }
                () = body_tx.closed() => break,
            };
            let Some(item) = item else {
                // Without this the client reports a stream that ended before complete.
                let _ = body_tx
                    .send(Ok(Bytes::from_static(b"event: close\n\n")))
                    .await;
                break;
            };
            let text = match (mode, item) {
                (SseWireMode::Rest, Ok(frame)) => {
                    let mut buf = String::new();
                    if let Some(id) = frame.id {
                        buf.push_str("id: ");
                        buf.push_str(&id);
                        buf.push('\n');
                    }
                    buf.push_str("data: ");
                    buf.push_str(&frame.data.to_string());
                    buf.push_str("\n\n");
                    buf
                }
                (SseWireMode::Rpc, Ok(frame)) => {
                    let mut buf = String::from("event: message\n");
                    if let Some(id) = frame.id {
                        buf.push_str("id: ");
                        buf.push_str(&id);
                        buf.push('\n');
                    }
                    let wrapped = json!({ "json": frame.data });
                    buf.push_str("data: ");
                    buf.push_str(&wrapped.to_string());
                    buf.push_str("\n\n");
                    buf
                }
                (SseWireMode::Rest, Err(err)) => {
                    let buf = format!("event: error\ndata: {}\n\n", err.to_json());
                    let _ = body_tx.send(Ok(Bytes::from(buf))).await;
                    break;
                }
                (SseWireMode::Rpc, Err(err)) => {
                    let wrapped = json!({ "json": err.to_json() });
                    let buf = format!("event: error\ndata: {wrapped}\n\n");
                    let _ = body_tx.send(Ok(Bytes::from(buf))).await;
                    break;
                }
            };
            if body_tx.send(Ok(Bytes::from(text))).await.is_err() {
                break;
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(
            CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        )
        .header(CACHE_CONTROL, HeaderValue::from_static("no-cache"))
        .body(channel_body(body_rx))
        .unwrap_or_else(|_| Response::new(empty_body()))
}

// ===========================================================================
// Pre-Pipeline HTTP Mount: /__agent-shim/orpc
// ===========================================================================

/// Builds the unified oRPC, REST, SSE, and OpenAPI `/__agent-shim/orpc` surface
/// (`createDoorApiNodeHandler`). Unmatched paths under `/__agent-shim/orpc` yield `None`
/// so [`build_frontdoor_http_handler`](crate::listeners::build_frontdoor_http_handler)
/// answers `404 {"error":"no such API procedure: ..."}`.
#[must_use]
pub fn create_door_api_surface(deps: Arc<DoorApiDeps>) -> PrePipelineSurface {
    let openapi_cache: Arc<Mutex<Option<Bytes>>> = Arc::new(Mutex::new(None));
    let handle: PrePipelineHandler = Arc::new(move |req: Request<BoxBody>, _peer, cancel_rx| {
        let deps = Arc::clone(&deps);
        let openapi_cache = Arc::clone(&openapi_cache);
        Box::pin(async move {
            let pathname = req.uri().path().to_owned();
            if pathname != RC_ORPC_PATH_PREFIX
                && !pathname.starts_with(&format!("{RC_ORPC_PATH_PREFIX}/"))
            {
                return None;
            }
            let sub_path = &pathname[RC_ORPC_PATH_PREFIX.len()..];

            // 1. OpenAPI 3.2.0 specification (GET /__agent-shim/orpc/openapi.json)
            if req.method() == Method::GET && sub_path == RC_OPENAPI_DOC_PATH {
                let authorized = bearer_token(req.headers())
                    .is_some_and(|t| is_live_capability(t, &[deps.expected_token.as_str()]));
                if !authorized {
                    return Some(json_error_response(
                        &DoorApiError::unauthorized(
                            "the front door's OpenAPI document demands this generation's control token as a Bearer credential",
                        ),
                        false,
                    ));
                }
                let bytes = {
                    let mut guard = openapi_cache.lock().expect("openapi cache lock");
                    if let Some(ref cached) = *guard {
                        cached.clone()
                    } else {
                        let rendered =
                            Bytes::from(build_openapi_document(&deps.version).to_string());
                        *guard = Some(rendered.clone());
                        rendered
                    }
                };
                let len = bytes.len().to_string();
                return Some(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
                        .header(CONTENT_LENGTH, len)
                        .body(full_body(bytes))
                        .unwrap_or_else(|_| Response::new(empty_body())),
                );
            }

            // Match REST or RPC route before executing auth so unmatched paths still return `None` -> 404.
            let is_rest = sub_path.starts_with("/rest/");
            let matched = if is_rest {
                DOOR_API_PROCEDURES
                    .iter()
                    .find(|p| p.rest_path == sub_path && p.rest_method.matches(req.method()))
                    .copied()
            } else {
                let rpc_sub = sub_path.strip_prefix('/').unwrap_or("");
                if req.method() == Method::POST {
                    DOOR_API_PROCEDURES
                        .iter()
                        .find(|p| p.rpc_path == rpc_sub)
                        .copied()
                } else {
                    None
                }
            };
            let spec = matched?;

            // Auth check across all REST, RPC, and SSE routes.
            let authorized = bearer_token(req.headers())
                .is_some_and(|t| is_live_capability(t, &[deps.expected_token.as_str()]));
            if !authorized {
                return Some(json_error_response(
                    &DoorApiError::unauthorized(
                        "the front door's typed API demands this generation's control token as a Bearer credential",
                    ),
                    !is_rest,
                ));
            }

            let last_event_id = req
                .headers()
                .get("last-event-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);

            // The input as the typed API reads it: none when the request carries none.
            let input = if spec.rest_method == RestMethod::Get && is_rest {
                Some(query_input(req.uri().query()))
            } else {
                match read_capped_json_body(req.into_body()).await {
                    // The RPC envelope holds the input under `json`; a `null` in its place is no envelope.
                    Ok(Some(Value::Null)) if !is_rest => {
                        return Some(json_error_response(&DoorApiError::malformed(), true));
                    }
                    Ok(Some(Value::Object(mut envelope))) if !is_rest => {
                        envelope.shift_remove("json")
                    }
                    Ok(_) if !is_rest => None,
                    Ok(body) => body,
                    Err(err) => return Some(json_error_response(&err, !is_rest)),
                }
            };
            if let Some(in_shape) = spec.input_shape
                && let Err(issues) =
                    validate_door_api_input(in_shape, input.as_ref(), &is_time_zone)
            {
                // The words the typed API's own validation answers with; what failed travels as data.
                let mut refusal = DoorApiError::bad_request("Input validation failed");
                refusal.data = Some(Box::new(json!({ "issues": issues })));
                return Some(json_error_response(&refusal, !is_rest));
            }
            // A procedure without an input takes none, and one with a shape was given an object.
            let input = input.unwrap_or_else(|| json!({}));

            let mut after_response = Vec::new();
            match dispatch_procedure(
                &deps,
                spec,
                input,
                last_event_id.as_deref(),
                &mut after_response,
                cancel_rx,
            )
            .await
            {
                Ok(DispatchOutcome::Json(out_val)) => {
                    if let Err(issues) = validate_door_api_output(spec.output_shape, &out_val) {
                        return Some(json_error_response(
                            &DoorApiError::internal_error(format!(
                                "procedure {} output failed contract validation: {}",
                                spec.operation_id,
                                issues.join("; ")
                            )),
                            !is_rest,
                        ));
                    }
                    let wire_val = if is_rest {
                        out_val
                    } else {
                        json!({ "json": out_val })
                    };
                    Some(json_ok_response(&wire_val, after_response))
                }
                Ok(DispatchOutcome::Stream { stream }) => Some(sse_response(
                    if is_rest {
                        SseWireMode::Rest
                    } else {
                        SseWireMode::Rpc
                    },
                    stream,
                )),
                Err(err) => Some(json_error_response(&err, !is_rest)),
            }
        })
    });
    PrePipelineSurface {
        path_prefix: RC_ORPC_PATH_PREFIX.to_owned(),
        handle,
    }
}

// ===========================================================================
// Bespoke Remote Control Surface: /__agent-shim/rc (src/frontdoor/rcControl.ts)
// ===========================================================================

/// Dependencies for the bespoke `/__agent-shim/rc` surface (`createRcControlHandler`).
pub struct RcControlDeps {
    pub expected_token: String,
    pub rc: Arc<dyn RcRuntimePort>,
}

fn control_error_response(status: StatusCode, error: &str) -> Response<BoxBody> {
    let bytes = Bytes::from(json!({ "error": error }).to_string());
    let len = bytes.len().to_string();
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(CONTENT_LENGTH, len)
        .body(full_body(bytes))
        .unwrap_or_else(|_| Response::new(empty_body()))
}

fn control_ok_response(body: &Value) -> Response<BoxBody> {
    let bytes = Bytes::from(body.to_string());
    let len = bytes.len().to_string();
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(CONTENT_LENGTH, len)
        .body(full_body(bytes))
        .unwrap_or_else(|_| Response::new(empty_body()))
}

async fn read_control_json_object(
    body: BoxBody,
    route_name: &str,
) -> Result<Map<String, Value>, Response<BoxBody>> {
    let bytes = match collect_body_bounded(body, CONTROL_BODY_CAP_BYTES).await {
        Ok(Some(b)) => b,
        _ => {
            return Err(control_error_response(
                StatusCode::BAD_REQUEST,
                &format!("the {route_name} body is not readable JSON within the control body cap"),
            ));
        }
    };
    let parsed: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            return Err(control_error_response(
                StatusCode::BAD_REQUEST,
                &format!("the {route_name} body is not readable JSON within the control body cap"),
            ));
        }
    };
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(control_error_response(
            StatusCode::BAD_REQUEST,
            &format!("the {route_name} body must be a JSON object"),
        )),
    }
}

fn body_nonempty_str<'a>(map: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    map.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn body_pos_u64(map: &Map<String, Value>, field: &str) -> Option<u64> {
    let val = map.get(field)?;
    let n = val.as_u64().filter(|&v| v > 0)?;
    Some(n)
}

fn validate_answer_choices(val: &Value) -> Result<(), &'static str> {
    let err_msg = "choices must be one non-empty list per question of selections, each an option label, a one-based option number or {\"text\": ...}";
    let Some(outer) = val.as_array() else {
        return Err(err_msg);
    };
    if outer.is_empty() {
        return Err(err_msg);
    }
    for question_sel in outer {
        let Some(inner) = question_sel.as_array() else {
            return Err(err_msg);
        };
        if inner.is_empty() {
            return Err(err_msg);
        }
        for sel in inner {
            match sel {
                Value::String(s) if !s.trim().is_empty() => {}
                Value::Number(n) if n.as_u64().is_some_and(|v| v >= 1) => {}
                Value::Object(obj)
                    if obj.len() == 1
                        && obj
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty()) => {}
                _ => return Err(err_msg),
            }
        }
    }
    Ok(())
}

/// Builds the bespoke Remote Control HTTP surface under `/__agent-shim/rc` (`createRcControlHandler`).
#[must_use]
pub fn create_rc_control_surface(deps: Arc<RcControlDeps>) -> PrePipelineSurface {
    let sessions_path = format!("{CONTROL_PATH_PREFIX}/sessions");
    let status_path = format!("{CONTROL_PATH_PREFIX}/status");
    let pending_path = format!("{CONTROL_PATH_PREFIX}/pending");
    let inject_path = format!("{CONTROL_PATH_PREFIX}/inject");
    let answer_path = format!("{CONTROL_PATH_PREFIX}/answer");

    let handle: PrePipelineHandler = Arc::new(move |req: Request<BoxBody>, _peer, _cancel| {
        let deps = Arc::clone(&deps);
        let sessions_path = sessions_path.clone();
        let status_path = status_path.clone();
        let pending_path = pending_path.clone();
        let inject_path = inject_path.clone();
        let answer_path = answer_path.clone();
        Box::pin(async move {
            let pathname = req.uri().path().to_owned();
            if pathname != CONTROL_PATH_PREFIX
                && !pathname.starts_with(&format!("{CONTROL_PATH_PREFIX}/"))
            {
                return None;
            }
            let authorized = bearer_token(req.headers())
                .is_some_and(|t| is_live_capability(t, &[deps.expected_token.as_str()]));
            if !authorized {
                return Some(control_error_response(
                    StatusCode::UNAUTHORIZED,
                    "the front door's control routes demand this generation's control token as a Bearer credential",
                ));
            }

            if pathname == sessions_path {
                if req.method() != Method::GET {
                    return Some(control_error_response(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "the session list is a GET",
                    ));
                }
                return Some(control_ok_response(&json!({ "sessions": deps.rc.list() })));
            }

            if pathname == status_path || pathname == pending_path {
                if req.method() != Method::GET {
                    return Some(control_error_response(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "the status and pending reads are GETs",
                    ));
                }
                let q = decode_query_object(req.uri().query());
                let session = q.get("session").and_then(Value::as_str);
                if let Some(sid) = session
                    && !deps
                        .rc
                        .status_of(Some(sid))
                        .iter()
                        .any(|entry| entry.get("id").and_then(Value::as_str) == Some(sid))
                {
                    return Some(control_error_response(
                        StatusCode::NOT_FOUND,
                        &rc_session_not_observed_message(sid),
                    ));
                }
                if pathname == status_path {
                    return Some(control_ok_response(&json!({
                        "statuses": deps.rc.status_of(session),
                    })));
                }
                return Some(control_ok_response(&json!({
                    "pending": deps.rc.pending_of(session),
                })));
            }

            if pathname == inject_path {
                if req.method() != Method::POST {
                    return Some(control_error_response(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "the inject operation is a POST",
                    ));
                }
                let map = match read_control_json_object(req.into_body(), "inject").await {
                    Ok(m) => m,
                    Err(resp) => return Some(resp),
                };
                let (Some(session), Some(text)) = (
                    body_nonempty_str(&map, "session"),
                    body_nonempty_str(&map, "text"),
                ) else {
                    return Some(control_error_response(
                        StatusCode::BAD_REQUEST,
                        "the inject body must be JSON naming a non-empty session id and text",
                    ));
                };
                return Some(match deps.rc.inject(session, text).await {
                    RcWriteResult::Ok { sequence_nums, .. } => control_ok_response(&json!({
                        "session": session,
                        "sequenceNums": sequence_nums,
                    })),
                    RcWriteResult::Err(err) => {
                        control_error_response(StatusCode::BAD_GATEWAY, &err.message)
                    }
                });
            }

            if pathname == answer_path {
                if req.method() != Method::POST {
                    return Some(control_error_response(
                        StatusCode::METHOD_NOT_ALLOWED,
                        "the answer operation is a POST",
                    ));
                }
                let map = match read_control_json_object(req.into_body(), "answer").await {
                    Ok(m) => m,
                    Err(resp) => return Some(resp),
                };
                let (Some(session), Some(request), Some(approve)) = (
                    body_nonempty_str(&map, "session"),
                    body_nonempty_str(&map, "request"),
                    map.get("approve").and_then(Value::as_bool),
                ) else {
                    return Some(control_error_response(
                        StatusCode::BAD_REQUEST,
                        "the answer body must be JSON naming a non-empty session id, request id, and an approve boolean",
                    ));
                };
                let text = map.get("text").and_then(Value::as_str);
                let choices = map.get("choices").cloned();
                if let Some(ref c) = choices {
                    if let Err(msg) = validate_answer_choices(c) {
                        return Some(control_error_response(StatusCode::BAD_REQUEST, msg));
                    }
                    if !approve {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "choices answer a question, so they come with approve: true; a denial dismisses the question",
                        ));
                    }
                }
                if approve && text.is_some_and(|t| !t.is_empty()) {
                    return Some(control_error_response(
                        StatusCode::BAD_REQUEST,
                        "an approval carries no text (the protocol's allow result has no message field); text is the denial message",
                    ));
                }
                let decision = RcAnswerDecision {
                    approve,
                    message: if approve {
                        None
                    } else {
                        text.map(str::to_owned)
                    },
                    choices,
                };
                return Some(match deps.rc.answer(session, request, decision).await {
                    RcWriteResult::Ok { sequence_nums, .. } => control_ok_response(&json!({
                        "session": session,
                        "request": request,
                        "sequenceNums": sequence_nums,
                    })),
                    RcWriteResult::Err(err) => {
                        control_error_response(StatusCode::BAD_GATEWAY, &err.message)
                    }
                });
            }

            let Some(sub) = pathname.strip_prefix(&format!("{CONTROL_PATH_PREFIX}/")) else {
                return Some(control_error_response(
                    StatusCode::NOT_FOUND,
                    &format!("no such control route: {pathname}"),
                ));
            };
            let is_known_write = matches!(
                sub,
                "interrupt"
                    | "set-model"
                    | "set-permission-mode"
                    | "end-session"
                    | "get-usage"
                    | "get-context-usage"
                    | "read-file"
                    | "file-suggestions"
                    | "keep-alive"
                    | "mcp-status"
                    | "mcp-reconnect"
                    | "mcp-authenticate"
                    | "mcp-oauth-callback-url"
                    | "teleport"
            );
            if !is_known_write {
                return Some(control_error_response(
                    StatusCode::NOT_FOUND,
                    &format!("no such control route: {pathname}"),
                ));
            }
            if req.method() != Method::POST {
                return Some(control_error_response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    &format!("the {sub} operation is a POST"),
                ));
            }
            let map = match read_control_json_object(req.into_body(), sub).await {
                Ok(m) => m,
                Err(resp) => return Some(resp),
            };
            let (session, res) = match sub {
                "interrupt" => {
                    let Some(s) = body_nonempty_str(&map, "session") else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the interrupt body must be JSON naming a non-empty session id",
                        ));
                    };
                    (s, deps.rc.interrupt(s).await)
                }
                "set-model" => {
                    let (Some(s), Some(m)) = (
                        body_nonempty_str(&map, "session"),
                        body_nonempty_str(&map, "model"),
                    ) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the set-model body must be JSON naming a non-empty session id and model id",
                        ));
                    };
                    (s, deps.rc.set_model(s, m).await)
                }
                "set-permission-mode" => {
                    let s = body_nonempty_str(&map, "session");
                    let m = map
                        .get("mode")
                        .and_then(Value::as_str)
                        .filter(|mode| RC_PERMISSION_MODES.contains(mode));
                    let (Some(s), Some(m)) = (s, m) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            &format!(
                                "the set-permission-mode body must be JSON naming a non-empty session id and a mode the SDK's own type permits ({})",
                                RC_PERMISSION_MODES.join(", ")
                            ),
                        ));
                    };
                    (s, deps.rc.set_permission_mode(s, m).await)
                }
                "end-session" => {
                    let s = body_nonempty_str(&map, "session");
                    let reason = if map.contains_key("reason") {
                        body_nonempty_str(&map, "reason").map(Some)
                    } else {
                        Some(None)
                    };
                    let (Some(s), Some(reason)) = (s, reason) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the end-session body must be JSON naming a non-empty session id, and a reason only as a non-empty string or absent",
                        ));
                    };
                    (s, deps.rc.end_session(s, reason).await)
                }
                "get-usage" => {
                    let s = body_nonempty_str(&map, "session");
                    let skip = if map.contains_key("skipBehaviors") {
                        map.get("skipBehaviors").and_then(Value::as_bool).map(Some)
                    } else {
                        Some(None)
                    };
                    let (Some(s), Some(skip)) = (s, skip) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the get-usage body must be JSON naming a non-empty session id, and skipBehaviors only as a boolean or absent",
                        ));
                    };
                    (s, deps.rc.get_usage(s, skip).await)
                }
                "get-context-usage" => {
                    let s = body_nonempty_str(&map, "session");
                    let detail = if map.contains_key("detail") {
                        map.get("detail")
                            .and_then(Value::as_str)
                            .filter(|d| RC_CONTEXT_USAGE_DETAILS.contains(d))
                            .map(Some)
                    } else {
                        Some(None)
                    };
                    let (Some(s), Some(detail)) = (s, detail) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            &format!(
                                "the get-context-usage body must be JSON naming a non-empty session id, and a detail level the SDK's own type permits ({}) or none",
                                RC_CONTEXT_USAGE_DETAILS.join(", ")
                            ),
                        ));
                    };
                    (s, deps.rc.get_context_usage(s, detail).await)
                }
                "read-file" => {
                    let s = body_nonempty_str(&map, "session");
                    let p = body_nonempty_str(&map, "path");
                    let max_bytes = if map.contains_key("maxBytes") {
                        body_pos_u64(&map, "maxBytes").map(Some)
                    } else {
                        Some(None)
                    };
                    let encoding = if map.contains_key("encoding") {
                        map.get("encoding")
                            .and_then(Value::as_str)
                            .filter(|e| RC_READ_FILE_ENCODINGS.contains(e))
                            .map(Some)
                    } else {
                        Some(None)
                    };
                    let (Some(s), Some(p), Some(max_bytes), Some(encoding)) =
                        (s, p, max_bytes, encoding)
                    else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            &format!(
                                "the read-file body must be JSON naming a non-empty session id and path, maxBytes only as a positive whole number or absent, and an encoding the SDK's own type permits ({}) or none",
                                RC_READ_FILE_ENCODINGS.join(", ")
                            ),
                        ));
                    };
                    (
                        s,
                        deps.rc
                            .read_file(
                                s,
                                p,
                                RcReadFileOptions {
                                    max_bytes,
                                    encoding: encoding.map(str::to_owned),
                                },
                            )
                            .await,
                    )
                }
                "file-suggestions" => {
                    let (Some(s), Some(q)) = (
                        body_nonempty_str(&map, "session"),
                        map.get("query").and_then(Value::as_str),
                    ) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the file-suggestions body must be JSON naming a non-empty session id and a query string, which may be empty",
                        ));
                    };
                    (s, deps.rc.file_suggestions(s, q).await)
                }
                "keep-alive" => {
                    let Some(s) = body_nonempty_str(&map, "session") else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the keep-alive body must be JSON naming a non-empty session id",
                        ));
                    };
                    (s, deps.rc.keep_alive(s).await)
                }
                "mcp-status" => {
                    let Some(s) = body_nonempty_str(&map, "session") else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the mcp-status body must be JSON naming a non-empty session id",
                        ));
                    };
                    (s, deps.rc.mcp_status(s).await)
                }
                "mcp-reconnect" => {
                    let (Some(s), Some(srv)) = (
                        body_nonempty_str(&map, "session"),
                        body_nonempty_str(&map, "serverName"),
                    ) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the mcp-reconnect body must be JSON naming a non-empty session id and server name",
                        ));
                    };
                    (s, deps.rc.mcp_reconnect(s, srv).await)
                }
                "mcp-authenticate" => {
                    let (Some(s), Some(srv), Some(uri)) = (
                        body_nonempty_str(&map, "session"),
                        body_nonempty_str(&map, "serverName"),
                        body_nonempty_str(&map, "redirectUri"),
                    ) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the mcp-authenticate body must be JSON naming a non-empty session id, server name, and redirect URI",
                        ));
                    };
                    (s, deps.rc.mcp_authenticate(s, srv, uri).await)
                }
                "mcp-oauth-callback-url" => {
                    let (Some(s), Some(srv), Some(cb)) = (
                        body_nonempty_str(&map, "session"),
                        body_nonempty_str(&map, "serverName"),
                        body_nonempty_str(&map, "callbackUrl"),
                    ) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the mcp-oauth-callback-url body must be JSON naming a non-empty session id, server name, and callback URL",
                        ));
                    };
                    (s, deps.rc.mcp_oauth_callback_url(s, srv, cb).await)
                }
                "teleport" => {
                    let (Some(s), Some(m)) = (
                        body_nonempty_str(&map, "session"),
                        body_nonempty_str(&map, "marker"),
                    ) else {
                        return Some(control_error_response(
                            StatusCode::BAD_REQUEST,
                            "the teleport body must be JSON naming a non-empty session id and marker",
                        ));
                    };
                    (s, deps.rc.teleport(s, m).await)
                }
                _ => unreachable!(),
            };
            Some(match res {
                RcWriteResult::Ok {
                    sequence_nums,
                    request_id,
                } => {
                    let mut body = Map::new();
                    body.insert("session".to_owned(), Value::String(session.to_owned()));
                    if let Some(req_id) = request_id {
                        body.insert("request".to_owned(), Value::String(req_id));
                    }
                    body.insert("sequenceNums".to_owned(), json!(sequence_nums));
                    control_ok_response(&Value::Object(body))
                }
                RcWriteResult::Err(err) => {
                    control_error_response(StatusCode::BAD_GATEWAY, &err.message)
                }
            })
        })
    });
    PrePipelineSurface {
        path_prefix: CONTROL_PATH_PREFIX.to_owned(),
        handle,
    }
}
