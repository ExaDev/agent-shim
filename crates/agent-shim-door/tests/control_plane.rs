use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use agent_shim_core::agents::live_tasks::LiveTask;
use agent_shim_core::agents::read::{SessionAgentTree, SessionSummary};
use agent_shim_core::agents::sessions::SessionView;
use agent_shim_core::check_report::{AmbientCredentialGuardResult, CheckReport, CredentialReport};
use agent_shim_core::doctor::report::DoctorReport;
use agent_shim_core::door_api_shapes::RC_SESSION_COMMAND_MAX_WAIT_MS;
use agent_shim_core::families::family_key_of;
use agent_shim_core::identity_rename::journal::name_rename_record_file;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::decide::EntryFacts;
use agent_shim_core::resolve::pipeline::{ResolveDecisionsInput, resolve_decisions};
use agent_shim_core::resolve::walk::CascadeInput;
use agent_shim_core::usage::windows::UsageSnapshot;
use agent_shim_door::control_api::{
    AgentTreeSessionItem, BoxFuture, ConfigKeychainError, DOOR_API_PROCEDURES, DoorApiDeps,
    DoorApiError, DoorKeychainPort, NoopDoorKeychainPort, RcAnswerDecision, RcCommandResult,
    RcControlDeps, RcFailure, RcLifecycleResult, RcReadFileOptions, RcRuntimePort,
    RcSessionCommandOptions, RcTitleResult, RcWriteResult, UpdateCheckError,
    create_door_api_surface, create_rc_control_surface,
};
use agent_shim_door::door_client::{DoorClient, DoorSseEvent, FrontDoorClientError};
use agent_shim_door::events::{
    DoorEventHub, LAUNCH_EVENT_SOURCE, RcEventFanout, RcSessionEndReason, RcSessionEventLog,
    RcSessionTransition, RcStreamEvent, rc_fanout_on_door_hub,
};
use agent_shim_door::headroom_routing::RealHeadroomSocketTrust;
use agent_shim_door::listeners::build_frontdoor_http_handler;
use agent_shim_door::rc_client_page::{RC_CLIENT_PAGE_HTML, RC_CLIENT_PATH, create_rc_client_page};
use agent_shim_door::state::{
    FRONT_DOOR_PROTOCOL, FrontDoorSession, FrontDoorState, RealDoorFs, write_front_door_session,
    write_front_door_state,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{
    BoxBody, HttpTarget, ListenSource, PooledHttpClient, empty_body, full_body,
};
use agent_shim_net::http_server::{HttpServerHandle, HttpServerHandler, start_http_server};
use agent_shim_net::x509::{CaMaterial, generate_ca, mint_leaf, now_unix_secs};
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};

const CONTROL_TOKEN: &str = "control-plane-integration-secret-token";
const GENERATION: &str = "gen_control_plane_test_1";
const SESSION_1: &str = "cse_test_session_1";
const SESSION_2: &str = "cse_test_session_2";
const MINTED_REQUEST: &str = "req_minted";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-shim-door-cp-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
struct MockRcState {
    injected: Vec<(String, String)>,
    answered: Vec<(String, String, RcAnswerDecision)>,
    /// The verb, its session and its other arguments, in the order they were asked for.
    commands: Vec<(String, String, Value)>,
}

struct MockRcRuntime {
    now: f64,
    /// A session that is listed and has filed nothing.
    quiet_session: Option<&'static str>,
    interrupt_fails: Option<RcFailure>,
    state: Mutex<MockRcState>,
}

impl MockRcRuntime {
    fn new() -> Self {
        Self {
            now: 1_776_000_000_000.0,
            quiet_session: None,
            interrupt_fails: None,
            state: Mutex::new(MockRcState::default()),
        }
    }

    fn record(&self, verb: &str, session_id: &str, arguments: &Value) {
        self.state.lock().expect("lock").commands.push((
            verb.to_owned(),
            session_id.to_owned(),
            arguments.clone(),
        ));
    }

    fn wrote(&self, verb: &str, session_id: &str, arguments: &Value) -> RcWriteResult {
        self.record(verb, session_id, arguments);
        RcWriteResult::Ok {
            sequence_nums: vec![44.0],
            request_id: Some(MINTED_REQUEST.to_owned()),
        }
    }

    fn commanded(&self, verb: &str, session_id: &str, arguments: &Value) -> RcCommandResult {
        self.record(verb, session_id, arguments);
        RcCommandResult::Ok(match verb {
            "goal_get" => json!({ "route": "self-hosted", "goal": null }),
            "goal_set" => {
                json!({ "route": "self-hosted", "condition": arguments[0], "superseded": null })
            }
            "goal_clear" => json!({ "route": "self-hosted", "cleared": null }),
            "turn" => json!({ "route": "supervised", "uuid": "turn-1" }),
            _ => json!({ "route": "supervised", "trigger": "plugin" }),
        })
    }
}

impl RcRuntimePort for MockRcRuntime {
    fn list(&self) -> Vec<Value> {
        std::iter::once(SESSION_1)
            .chain(self.quiet_session)
            .map(|id| {
                json!({
                    "id": id,
                    "createdAt": self.now - 10_000.0,
                    "lastSeenAt": self.now,
                })
            })
            .collect()
    }

    fn status_of(&self, session_id: Option<&str>) -> Vec<Value> {
        if let Some(id) = session_id
            && id != SESSION_1
        {
            return Vec::new();
        }
        vec![json!({
            "id": SESSION_1,
            "createdAt": self.now - 10_000.0,
            "lastSeenAt": self.now,
            "workerState": { "value": "running", "at": self.now },
            "pending": [{
                "sessionId": SESSION_1,
                "requestId": "req-1",
                "type": "AskUserQuestion",
                "summary": "Pick an option",
                "questions": [{
                    "question": "Continue?",
                    "options": [{ "label": "Yes" }, { "label": "No" }],
                }],
                "observedAt": self.now,
            }],
            "identity": "alpha",
            "model": "claude-sonnet-4-6",
            "cwd": "/tmp/work",
        })]
    }

    fn pending_of(&self, session_id: Option<&str>) -> Vec<Value> {
        if let Some(id) = session_id
            && id != SESSION_1
        {
            return Vec::new();
        }
        vec![json!({
            "sessionId": SESSION_1,
            "requestId": "req-1",
            "type": "AskUserQuestion",
            "summary": "Pick an option",
            "questions": [{
                "question": "Continue?",
                "options": [{ "label": "Yes" }, { "label": "No" }],
            }],
            "observedAt": self.now,
        })]
    }

    fn inject<'a>(&'a self, session_id: &'a str, text: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            self.state
                .lock()
                .expect("lock")
                .injected
                .push((session_id.to_owned(), text.to_owned()));
            RcWriteResult::Ok {
                sequence_nums: vec![42.0],
                request_id: Some("req-inject-1".to_owned()),
            }
        })
    }

    fn answer<'a>(
        &'a self,
        session_id: &'a str,
        request_id: &'a str,
        decision: RcAnswerDecision,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            self.state.lock().expect("lock").answered.push((
                session_id.to_owned(),
                request_id.to_owned(),
                decision,
            ));
            RcWriteResult::Ok {
                sequence_nums: vec![43.0],
                request_id: Some(request_id.to_owned()),
            }
        })
    }

    fn interrupt<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            if let Some(failure) = &self.interrupt_fails {
                return RcWriteResult::Err(failure.clone());
            }
            self.wrote("interrupt", session_id, &json!([]))
        })
    }

    fn set_model<'a>(
        &'a self,
        session_id: &'a str,
        model: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("set_model", session_id, &json!([model])) })
    }

    fn set_permission_mode<'a>(
        &'a self,
        session_id: &'a str,
        mode: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("set_permission_mode", session_id, &json!([mode])) })
    }

    fn end_session<'a>(
        &'a self,
        session_id: &'a str,
        reason: Option<&'a str>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("end_session", session_id, &json!([reason])) })
    }

    fn archive<'a>(
        &'a self,
        session_id: &'a str,
        _force: bool,
    ) -> BoxFuture<'a, RcLifecycleResult> {
        Box::pin(async move {
            if session_id != SESSION_1 {
                return RcLifecycleResult::Err(RcFailure::not_observed(session_id));
            }
            RcLifecycleResult::Ok {
                before: json!({ "kind": "unknown", "reason": "mock" }),
                after: json!({ "kind": "read", "status": "archived" }),
            }
        })
    }

    fn unarchive<'a>(
        &'a self,
        session_id: &'a str,
        _force: bool,
    ) -> BoxFuture<'a, RcLifecycleResult> {
        Box::pin(async move {
            if session_id != SESSION_1 {
                return RcLifecycleResult::Err(RcFailure::not_observed(session_id));
            }
            RcLifecycleResult::Ok {
                before: json!({ "kind": "read", "status": "archived" }),
                after: json!({ "kind": "read", "status": "active" }),
            }
        })
    }

    fn rename<'a>(&'a self, _session_id: &'a str, title: &'a str) -> BoxFuture<'a, RcTitleResult> {
        Box::pin(async move {
            RcTitleResult::Ok {
                title: title.to_owned(),
            }
        })
    }

    fn get_usage<'a>(
        &'a self,
        session_id: &'a str,
        skip_behaviors: Option<bool>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("get_usage", session_id, &json!([skip_behaviors])) })
    }

    fn get_context_usage<'a>(
        &'a self,
        session_id: &'a str,
        detail: Option<&'a str>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("get_context_usage", session_id, &json!([detail])) })
    }

    fn read_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        options: RcReadFileOptions,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            self.wrote(
                "read_file",
                session_id,
                &json!([path, options.max_bytes, options.encoding]),
            )
        })
    }

    fn file_suggestions<'a>(
        &'a self,
        session_id: &'a str,
        query: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("file_suggestions", session_id, &json!([query])) })
    }

    fn keep_alive<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("keep_alive", session_id, &json!([])) })
    }

    fn mcp_status<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("mcp_status", session_id, &json!([])) })
    }

    fn mcp_reconnect<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("mcp_reconnect", session_id, &json!([server_name])) })
    }

    fn mcp_authenticate<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
        redirect_uri: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            self.wrote(
                "mcp_authenticate",
                session_id,
                &json!([server_name, redirect_uri]),
            )
        })
    }

    fn mcp_oauth_callback_url<'a>(
        &'a self,
        session_id: &'a str,
        server_name: &'a str,
        callback_url: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            self.wrote(
                "mcp_oauth_callback_url",
                session_id,
                &json!([server_name, callback_url]),
            )
        })
    }

    fn teleport<'a>(
        &'a self,
        session_id: &'a str,
        marker: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move { self.wrote("teleport", session_id, &json!([marker])) })
    }

    fn goal_get<'a>(
        &'a self,
        session_id: &'a str,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move { self.commanded("goal_get", session_id, &json!([options.wait_ms])) })
    }

    fn goal_set<'a>(
        &'a self,
        session_id: &'a str,
        condition: &'a str,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move {
            self.commanded("goal_set", session_id, &json!([condition, options.wait_ms]))
        })
    }

    fn goal_clear<'a>(
        &'a self,
        session_id: &'a str,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move { self.commanded("goal_clear", session_id, &json!([options.wait_ms])) })
    }

    fn compact<'a>(
        &'a self,
        session_id: &'a str,
        instructions: Option<&'a str>,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move {
            self.commanded(
                "compact",
                session_id,
                &json!([instructions, options.wait_ms]),
            )
        })
    }

    fn turn<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move { self.commanded("turn", session_id, &json!([text, options.wait_ms])) })
    }

    fn routes_of<'a>(&'a self, session_ids: &'a [String]) -> BoxFuture<'a, HashMap<String, Value>> {
        Box::pin(async move {
            session_ids
                .iter()
                .map(|id| (id.clone(), json!({ "route": "self-hosted" })))
                .collect()
        })
    }

    fn server_state_of<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            json!({
                "kind": "unknown",
                "reason": "mock",
            })
        })
    }

    fn live_rate_limits(&self, session_id: Option<&str>) -> Vec<Value> {
        if let Some(sid) = session_id
            && sid != SESSION_1
        {
            return Vec::new();
        }
        vec![json!({
            "session": SESSION_1,
            "observedAt": self.now,
            "rateLimit": {
                "status": "allowed",
                "utilization": 0.25,
                "resetsAt": 1_776_018_000.0,
            }
        })]
    }

    fn latest_rate_limit(&self) -> Option<Value> {
        Some(json!({
            "session": SESSION_1,
            "observedAt": self.now,
            "rateLimit": {
                "status": "allowed",
                "utilization": 0.25,
                "resetsAt": 1_776_018_000.0,
            }
        }))
    }

    fn live_tasks(&self) -> Vec<LiveTask> {
        vec![LiveTask {
            task_id: "live-task-99".to_owned(),
            session_id: "sess-tree-1".to_owned(),
            run_id: Some("run-1".to_owned()),
            tool_use_id: None,
            task_type: Some("subagent".to_owned()),
            description: Some("live background step".to_owned()),
            subagent_type: Some("research".to_owned()),
            spawn_depth: Some(1),
            parent_task_id: None,
            backgrounded: Some(true),
            status: "running".to_owned(),
            output_file: Some("/tmp/proj/sess-tree-1/subagents/live-task-99.out".to_owned()),
            summary: None,
            last_tool_name: None,
            usage: None,
            observed_at: self.now,
        }]
    }
}

struct TestDoorHarness {
    _temp: TempDir,
    paths: LayoutPaths,
    ca: CaMaterial,
    port: u16,
    server: HttpServerHandle,
    client: DoorClient,
    raw_http: PooledHttpClient,
    events: DoorEventHub,
    fanout: RcEventFanout,
    session_events: RcSessionEventLog,
    rc: Arc<MockRcRuntime>,
    restart_calls: Arc<AtomicUsize>,
    refresh_calls: Arc<AtomicUsize>,
    codex_logout_calls: Arc<AtomicUsize>,
    fallback_hit: Arc<AtomicBool>,
}

impl TestDoorHarness {
    async fn start(label: &str, event_log_capacity: usize) -> Self {
        Self::start_with(label, event_log_capacity, |_| {}).await
    }

    /// A door over its usual dependencies, changed by `adjust` before it serves.
    async fn start_with(
        label: &str,
        event_log_capacity: usize,
        adjust: impl FnOnce(&mut DoorApiDeps),
    ) -> Self {
        let temp = TempDir::new(label);
        let paths = LayoutPaths::build(&temp.path.to_string_lossy());
        let fs = RealDoorFs;
        let now = now_unix_secs();
        let ca = generate_ca(now).expect("generate test CA");
        let leaf = mint_leaf(&ca, &["127.0.0.1", "localhost"], now).expect("mint test leaf");

        let events = DoorEventHub::new();
        let fanout = rc_fanout_on_door_hub(&RcEventFanout::new(), &events);
        let session_events =
            RcSessionEventLog::new(GENERATION.to_owned(), event_log_capacity).expect("session log");
        let rc = Arc::new(MockRcRuntime::new());
        let restart_calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let codex_logout_calls = Arc::new(AtomicUsize::new(0));
        let fallback_hit = Arc::new(AtomicBool::new(false));

        let sample_snap = UsageSnapshot::from_json(&json!({
            "identity": "alpha",
            "updatedAt": "2026-12-16T12:00:00Z",
            "providers": {
                "anthropic": {
                    "lastRequestAt": "2026-12-16T12:00:00Z",
                    "lastStatus": 200,
                    "rateLimit": {
                        "observedAt": "2026-12-16T12:00:00Z",
                        "source": "headers",
                        "unified": {
                            "status": "allowed",
                            "fiveHour": {
                                "utilization": 0.4,
                                "resetsAt": "2026-12-16T17:00:00Z",
                                "status": "allowed"
                            }
                        }
                    }
                }
            }
        }))
        .expect("valid sample snapshot");

        let mut deps = DoorApiDeps {
            version: "19.0.0".to_owned(),
            expected_token: CONTROL_TOKEN.to_owned(),
            paths: paths.clone(),
            fs: Arc::new(fs),
            door_pid: std::process::id(),
            now_ms: Arc::new(|| 1_776_000_000_000.0),
            is_running: Arc::new(|pid| pid == LIVE_PID),
            socket_trust: Arc::new(RealHeadroomSocketTrust),
            keychain: Arc::new(NoopDoorKeychainPort),
            rc: rc.clone(),
            fanout: fanout.clone(),
            session_events: session_events.clone(),
            events: events.clone(),
            restart_door: {
                let c = Arc::clone(&restart_calls);
                Arc::new(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                })
            },
            refresh_catalogues: {
                let c = Arc::clone(&refresh_calls);
                Arc::new(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                })
            },
            check_for_update: Arc::new(|| {
                Box::pin(async {
                    Ok(json!({
                        "current": "19.0.0",
                        "latest": "19.0.0",
                        "action": "current",
                    }))
                })
            }),

            reports: agent_shim_door::report_limits::ReportLimits::default(),
            check_report: Arc::new(|_path, _id| {
                Box::pin(async {
                    let facts = EntryFacts {
                        now_ms: 1_776_000_000_000.0,
                        home: "/tmp/home".to_owned(),
                        branch: None,
                        branch_detached: None,
                        env: Vec::new(),
                        entries: Vec::new(),
                    };
                    let empty_profile = |_: &str| None;
                    let cascade = CascadeInput {
                        global_config: None,
                        base_config_profile: None,
                        load_profile: &empty_profile,
                        levels: Vec::new(),
                        cli_override: None,
                    };
                    let defaults = json!({});
                    let resolved = resolve_decisions(&ResolveDecisionsInput {
                        facts: &facts,
                        claude_home: "/tmp/home/.claude",
                        cascade: &cascade,
                        defaults: &defaults,
                        overlay: None,
                    })
                    .expect("resolve mock check report");
                    Ok(CheckReport {
                        identity_name: None,
                        identity_source: "none".to_owned(),
                        borrowed_logins: Vec::new(),
                        pool_pick: None,
                        config_profile_name: None,
                        config_profile_source: "none".to_owned(),
                        resolved,
                        decision_lines: Vec::new(),
                        project_encoding_ambiguities: Vec::new(),
                        ambient_credential: AmbientCredentialGuardResult::Ok,
                        keychain: None,
                        settings_exposure: Vec::new(),
                        credential: CredentialReport {
                            applies: "stored-login",
                            provider: None,
                            identity: None,
                            identity_cached: None,
                        },
                        claude_version: None,
                        provider_reachability: None,
                        route_overrides: None,
                    })
                })
            }),
            doctor_report: Arc::new(|| {
                Box::pin(async {
                    Ok(DoctorReport {
                        findings: Vec::new(),
                        ok: true,
                    })
                })
            }),
            codex_status: Arc::new(|| {
                Ok(json!({
                    "signIn": { "state": "none" },
                    "codexProviders": ["codex-main"],
                }))
            }),
            codex_logout: {
                let c = Arc::clone(&codex_logout_calls);
                Arc::new(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async {
                        json!({
                            "hadGrant": true,
                            "revoked": true,
                        })
                    })
                })
            },
            resolve_launch: Arc::new(|_path, _argv, _env| {
                Box::pin(async {
                    Ok(json!({
                        "decision": {
                            "identity": "alpha",
                            "identityId": "id_alpha",
                            "identitySource": "active-identity-file",
                            "configDirEscapeHatch": false,
                            "configProfileSource": "none"
                        },
                        "flags": {
                            "skipPermissions": false,
                            "remoteControl": false,
                            "headroom": false,
                            "trackUsage": true,
                            "pause": false,
                            "explain": false,
                            "delayMs": 0,
                            "proxyBypass": []
                        },
                        "bin": "claude",
                        "args": [],
                        "routing": {
                            "frontDoor": true,
                            "headroom": false
                        },
                        "environment": [],
                        "warnings": []
                    }))
                })
            }),
            model_targets: Some(Arc::new(|| Ok(vec!["custom/glm-5.3".to_owned()]))),
            home: temp.path.to_string_lossy().into_owned(),
            pool_pick: Arc::new(|pool, dir| {
                if pool == "main" {
                    Ok(Some(json!({
                        "pool": pool,
                        "directory": dir,
                        "pick": "alpha",
                        "candidates": [],
                        "missing": [],
                    })))
                } else {
                    Ok(None)
                }
            }),
            session_list: Arc::new(|_id, _all| {
                Ok(vec![AgentTreeSessionItem {
                    summary: SessionSummary {
                        project: "proj-a".to_owned(),
                        session_id: "sess-tree-1".to_owned(),
                        superseded: false,
                        entry: "run".to_owned(),
                        agent_count: 1,
                        workflow_run_count: 0,
                        updated_at: Some("2026-12-16T12:00:00Z".to_owned()),
                        identities: vec!["alpha".to_owned()],
                    },
                    identities: vec!["alpha".to_owned()],
                }])
            }),
            session_show: Arc::new(|_session, _id| {
                Ok(SessionView {
                    identities: vec!["alpha".to_owned()],
                    tree: SessionAgentTree {
                        project: "proj-a".to_owned(),
                        session_id: "sess-tree-1".to_owned(),
                        superseded: false,
                        agents: Vec::new(),
                        tasks: Vec::new(),
                        workflow_runs: Vec::new(),
                        problems: Vec::new(),
                    },
                })
            }),
            usage_snapshots_override: Some(Arc::new(move || vec![sample_snap.clone()])),
            frontdoor_status_override: None,
        };
        adjust(&mut deps);
        let deps = Arc::new(deps);

        let rc_deps = Arc::new(RcControlDeps {
            expected_token: CONTROL_TOKEN.to_owned(),
            rc: rc.clone(),
        });

        let fallback_flag = Arc::clone(&fallback_hit);
        let fallback: HttpServerHandler = Arc::new(move |_req, _peer, _cancel| {
            fallback_flag.store(true, Ordering::SeqCst);
            Box::pin(async {
                Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(full_body("pipeline fallback"))
                    .expect("resp")
            })
        });

        let surfaces = vec![
            create_door_api_surface(deps),
            create_rc_control_surface(rc_deps),
            create_rc_client_page(CONTROL_TOKEN.to_owned()),
        ];
        let handler = build_frontdoor_http_handler(surfaces, fallback);
        let server = start_http_server(ListenSource::PreferredPort(None), Some(&leaf), handler)
            .await
            .expect("start loopback HTTPS server");
        let port = server.port();

        let state = FrontDoorState {
            protocol: Some(FRONT_DOOR_PROTOCOL),
            supervisor_pid: Some(std::process::id()),
            port: Some(port),
            last_port: Some(port),
            connect_port: None,
            last_connect_port: None,
            direct_port: None,
            last_direct_port: None,
            last_error: None,
        };
        let state_path = Path::new(&paths.frontdoor_state_file);
        write_front_door_state(&RealDoorFs, state_path, &state).expect("write state");
        let ca_path = Path::new(&paths.frontdoor_ca_cert_file);
        if let Some(p) = ca_path.parent() {
            std::fs::create_dir_all(p).expect("ca parent");
        }
        std::fs::write(ca_path, &ca.cert_pem).expect("write ca");
        std::fs::write(&paths.frontdoor_control_token_file, CONTROL_TOKEN).expect("write token");

        let client = DoorClient::from_state(&RealDoorFs, &paths).expect("DoorClient::from_state");
        let dialer = DoorDialer::new(
            Arc::new(SourcePortRange::default_door_range()),
            Arc::new(DoorLookup::with_custom_resolver(|_| async {
                Ok(vec![Ipv4Addr::LOCALHOST])
            })),
        );
        let raw_http = PooledHttpClient::new(Arc::new(dialer));

        Self {
            _temp: temp,
            paths,
            ca,
            port,
            server,
            client,
            raw_http,
            events,
            fanout,
            session_events,
            rc,
            restart_calls,
            refresh_calls,
            codex_logout_calls,
            fallback_hit,
        }
    }

    fn target(&self) -> HttpTarget {
        HttpTarget {
            host: "127.0.0.1".to_owned(),
            port: self.port,
            tls: true,
            servername: None,
            extra_ca_pems: vec![self.ca.cert_pem.clone()],
            ca_only: true,
            reject_unauthorized: true,
        }
    }

    async fn send_raw(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Bytes>,
        extra_headers: &[(&str, &str)],
    ) -> Response<BoxBody> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        for &(k, v) in extra_headers {
            builder = builder.header(k, v);
        }
        let req_body = if let Some(b) = body {
            builder = builder
                .header(CONTENT_TYPE, "application/json")
                .header(CONTENT_LENGTH, b.len().to_string());
            full_body(b)
        } else {
            empty_body()
        };
        let req = builder.body(req_body).expect("build raw req");
        self.raw_http
            .send(&self.target(), req)
            .await
            .expect("send raw https req")
    }

    async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        let val: Value = serde_json::from_slice(&bytes).expect("parse json body");
        (status, val)
    }

    async fn close(self) {
        let TestDoorHarness {
            client,
            raw_http,
            server,
            ..
        } = self;
        drop(client);
        drop(raw_http);
        if tokio::time::timeout(Duration::from_secs(1), server.drain())
            .await
            .is_err()
        {
            server.close().await;
        }
    }
}

fn assert_no_empty_object_schema(val: &Value, pointer: &str) {
    match val {
        Value::Object(map) => {
            if pointer.ends_with("/schema") && map.is_empty() {
                panic!("empty OpenAPI schema object `{}` at {pointer}", val);
            }
            for (k, v) in map {
                if k == "additionalProperties" {
                    continue;
                }
                let next = format!("{pointer}/{k}");
                assert_no_empty_object_schema(v, &next);
            }
        }
        Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                assert_no_empty_object_schema(v, &format!("{pointer}/{i}"));
            }
        }
        _ => {}
    }
}

async fn next_rest_sse_event(body: &mut BoxBody, buf: &mut Vec<u8>) -> DoorSseEvent {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
                let raw: Vec<u8> = buf.drain(..pos + 2).collect();
                let text = String::from_utf8_lossy(&raw[..pos]);
                let mut id = None;
                let mut event = None;
                let mut data_lines = Vec::new();
                for line in text.split('\n') {
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    if line.is_empty() || line.starts_with(':') {
                        continue;
                    }
                    if let Some(r) = line.strip_prefix("id:") {
                        id = Some(r.strip_prefix(' ').unwrap_or(r).to_owned());
                    } else if let Some(r) = line.strip_prefix("event:") {
                        event = Some(r.strip_prefix(' ').unwrap_or(r).to_owned());
                    } else if let Some(r) = line.strip_prefix("data:") {
                        data_lines.push(r.strip_prefix(' ').unwrap_or(r).to_owned());
                    }
                }
                if !data_lines.is_empty() {
                    let parsed: Value =
                        serde_json::from_str(&data_lines.join("\n")).expect("valid SSE json");
                    return DoorSseEvent {
                        id,
                        event,
                        data: parsed,
                    };
                }
            }
            let frame = body
                .frame()
                .await
                .expect("stream not closed before event")
                .expect("stream frame ok");
            if let Some(data) = frame.data_ref() {
                buf.extend_from_slice(data);
            }
        }
    })
    .await
    .expect("timed out waiting for REST SSE event")
}

#[tokio::test]
async fn openapi_document_matches_all_69_routes_schemas_tags_and_extensions() {
    let h = TestDoorHarness::start("openapi", 64).await;
    let doc = h.client.fetch_openapi().await.expect("fetch openapi.json");

    assert_eq!(doc.get("openapi").and_then(Value::as_str), Some("3.2.0"));
    assert_eq!(
        doc.get("info")
            .and_then(|i| i.get("title"))
            .and_then(Value::as_str),
        Some("agent-shim front door API")
    );
    assert_eq!(
        doc.get("info")
            .and_then(|i| i.get("version"))
            .and_then(Value::as_str),
        Some("19.0.0")
    );

    let paths = doc
        .get("paths")
        .and_then(Value::as_object)
        .expect("paths object");
    assert_eq!(DOOR_API_PROCEDURES.len(), 69);
    assert_eq!(paths.len(), 69);

    let mut op_ids = BTreeSet::new();
    let mut mcp_names = BTreeSet::new();
    let mut read_only_paths = BTreeSet::new();
    let mut sse_paths = BTreeSet::new();

    for spec in DOOR_API_PROCEDURES {
        let entry = paths
            .get(spec.rest_path)
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("missing OpenAPI path {}", spec.rest_path));
        let op = entry
            .get(spec.rest_method.as_str())
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("missing method on {}", spec.rest_path));
        let op_id = op
            .get("operationId")
            .and_then(Value::as_str)
            .expect("operationId");
        assert!(
            op_id.contains('.'),
            "expected dot-separated operationId: {op_id}"
        );
        assert!(
            op_ids.insert(op_id.to_owned()),
            "duplicate operationId: {op_id}"
        );
        let mcp = op_id.replace('.', "_");
        assert!(mcp_names.insert(mcp), "duplicate MCP name for {op_id}");

        let tags: Vec<&str> = op
            .get("tags")
            .and_then(Value::as_array)
            .expect("tags array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        match op_id {
            "rc.goalSet" | "rc.compactWithInstructions" | "rc.turn" => {
                assert_eq!(tags, vec!["remote-control-directives"]);
            }
            id if id.starts_with("rc.") || id.starts_with("rcSessions.") => {
                assert_eq!(tags, vec!["remote-control"]);
            }
            id if id.starts_with("agentTrees.") => {
                assert_eq!(tags, vec!["agent-trees"]);
            }
            _ => {}
        }

        if op.get("x-agent-shim-read-only").and_then(Value::as_bool) == Some(true) {
            read_only_paths.insert(spec.rest_path);
        }

        let content = op
            .get("responses")
            .and_then(|r| r.get("200"))
            .and_then(|r| r.get("content"))
            .and_then(Value::as_object)
            .expect("200 content");
        if content.contains_key("text/event-stream") {
            sse_paths.insert(spec.rest_path);
        }

        if spec.rest_method.as_str() == "get" && spec.input_shape.is_some() {
            let params = op
                .get("parameters")
                .and_then(Value::as_array)
                .unwrap_or_else(|| panic!("expected query parameters on GET {}", spec.rest_path));
            assert!(!params.is_empty());
            for p in params {
                assert_eq!(p.get("in").and_then(Value::as_str), Some("query"));
            }
        }
    }

    let expected_read_only: BTreeSet<&str> = [
        "/rest/agent-trees/list",
        "/rest/agent-trees/show",
        "/rest/launch/resolve",
        "/rest/rc/session-events/page",
    ]
    .into_iter()
    .collect();
    assert_eq!(read_only_paths, expected_read_only);

    let expected_sse: BTreeSet<&str> =
        ["/rest/events", "/rest/rc/events", "/rest/rc/session-events"]
            .into_iter()
            .collect();
    assert_eq!(sse_paths, expected_sse);

    assert_no_empty_object_schema(&doc, "");

    h.close().await;
}

#[tokio::test]
async fn tls_pinning_auth_404_and_rpc_vs_rest_error_envelopes() {
    let h = TestDoorHarness::start("auth", 64).await;

    // Pinned client succeeds.
    let status = h
        .client
        .call_rpc("frontdoor/status", None)
        .await
        .expect("frontdoor/status");
    assert_eq!(
        status
            .get("state")
            .and_then(|s| s.get("port"))
            .and_then(Value::as_u64),
        Some(u64::from(h.port))
    );

    // Foreign CA fails TLS verification.
    let foreign_ca = generate_ca(now_unix_secs()).expect("foreign ca");
    let untrusted = DoorClient::new(h.port, foreign_ca.cert_pem, CONTROL_TOKEN.to_owned());
    let err = untrusted
        .fetch_openapi()
        .await
        .expect_err("foreign CA must reject door cert");
    assert!(matches!(err, FrontDoorClientError::Transport(_)));

    // Missing / wrong bearer token returns 401 across all mounts.
    for (method, path) in [
        (Method::GET, "/__agent-shim/orpc/openapi.json"),
        (Method::POST, "/__agent-shim/orpc/frontdoor/status"),
        (Method::GET, "/__agent-shim/orpc/rest/frontdoor/status"),
        (Method::GET, "/__agent-shim/rc/sessions"),
        (Method::GET, RC_CLIENT_PATH),
    ] {
        let resp_missing = h.send_raw(method.clone(), path, None, None, &[]).await;
        assert_eq!(
            resp_missing.status(),
            StatusCode::UNAUTHORIZED,
            "missing tok on {path}"
        );
        let resp_wrong = h
            .send_raw(method, path, Some("wrong-token"), None, &[])
            .await;
        assert_eq!(
            resp_wrong.status(),
            StatusCode::UNAUTHORIZED,
            "wrong tok on {path}"
        );
    }

    // Verify RPC vs REST error wire envelopes match @orpc/server RPCHandler vs OpenAPIHandler.
    let rpc_err_resp = h
        .send_raw(
            Method::POST,
            "/__agent-shim/orpc/pool/pick",
            Some("wrong-token"),
            Some(Bytes::from(
                json!({ "json": { "pool": "main", "path": "/tmp" } }).to_string(),
            )),
            &[],
        )
        .await;
    let (st, rpc_err_json) = TestDoorHarness::read_json(rpc_err_resp).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(
        rpc_err_json
            .get("json")
            .and_then(|j| j.get("message"))
            .is_some(),
        "RPC error must wrap payload under json: {rpc_err_json}"
    );

    let rest_err_resp = h
        .send_raw(
            Method::GET,
            "/__agent-shim/orpc/rest/pool/pick?pool=missing&path=%2Ftmp",
            Some(CONTROL_TOKEN),
            None,
            &[],
        )
        .await;
    let (st, rest_err_json) = TestDoorHarness::read_json(rest_err_resp).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert!(rest_err_json.get("json").is_none());
    assert_eq!(
        rest_err_json.get("code").and_then(Value::as_str),
        Some("NOT_FOUND")
    );

    // What a body holds is read as the typed API reads it: an RPC envelope without `json`, and a REST request without a body, carry no input.
    let malformed = "Malformed request. Ensure the request body is properly formatted and the 'Content-Type' header is set correctly.";
    let refused = "Input validation failed";
    let none = "Invalid input: expected object, received undefined";
    let null = "Invalid input: expected object, received null";
    for (path, body, message, issue) in [
        ("rc/send", None, refused, Some(none)),
        ("rc/send", Some("{}"), refused, Some(none)),
        ("rc/send", Some("5"), refused, Some(none)),
        ("rc/send", Some(r#"{"json":null}"#), refused, Some(null)),
        ("rc/send", Some("null"), malformed, None),
        ("rc/send", Some("{bad"), malformed, None),
        ("rc/send", Some(" "), malformed, None),
        ("rest/rc/send", None, refused, Some(none)),
        ("rest/rc/send", Some("null"), refused, Some(null)),
        ("rest/rc/send", Some("{bad"), malformed, None),
    ] {
        let response = h
            .send_raw(
                Method::POST,
                &format!("/__agent-shim/orpc/{path}"),
                Some(CONTROL_TOKEN),
                body.map(Bytes::from),
                &[],
            )
            .await;
        let (status, reply) = TestDoorHarness::read_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body:?}");
        let error = reply.get("json").unwrap_or(&reply);
        assert_eq!(error["message"], message, "{path} {body:?}");
        assert_eq!(
            error["data"]["issues"][0]["message"].as_str(),
            issue,
            "{path} {body:?}"
        );
    }

    // DoorClient cleanly decodes wrapped RPC error into FrontDoorClientError::Rpc.
    let rpc_pick_err = h
        .client
        .call_rpc(
            "pool/pick",
            Some(&json!({ "pool": "missing", "path": "/tmp" })),
        )
        .await
        .expect_err("unknown pool");
    assert!(matches!(
        rpc_pick_err,
        FrontDoorClientError::Rpc {
            status: 404,
            ref code,
            ..
        } if code == "NOT_FOUND"
    ));

    // Unmatched path returns 404 JSON "no such API procedure".
    let unmatched = h
        .send_raw(
            Method::POST,
            "/__agent-shim/orpc/no/such/proc",
            Some(CONTROL_TOKEN),
            None,
            &[],
        )
        .await;
    let (st, body) = TestDoorHarness::read_json(unmatched).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert!(
        body.get("error")
            .and_then(Value::as_str)
            .is_some_and(|m| m.contains("no such API procedure"))
    );
    assert!(!h.fallback_hit.load(Ordering::SeqCst));

    h.close().await;
}

/// The one process the harness reports as running, for a test that needs a lock or a launch held.
const LIVE_PID: u32 = 4_000_000;

#[tokio::test]
async fn identity_remove_refuses_while_a_launch_holds_the_resync_lock() {
    let h = TestDoorHarness::start("remove-resync", 64).await;
    h.client
        .call_rpc("config/identity/add", Some(&json!({ "name": "alpha" })))
        .await
        .expect("config.identity.add");
    let lock = Path::new(&h.paths.identities_dir).join(".alpha.lock");
    let record = json!({
        "identity": "alpha",
        "pid": LIVE_PID,
        "token": "held",
        "acquiredAtMs": 1_776_000_000_000_u64,
    });
    std::fs::write(&lock, format!("{record}\n")).expect("write resync lock");

    let refused = h
        .client
        .call_rpc(
            "config/identity/remove",
            Some(&json!({ "name": "alpha", "confirm": true })),
        )
        .await
        .expect_err("a held resync lock");

    assert!(matches!(
        refused,
        FrontDoorClientError::Rpc { status: 503, .. }
    ));
    assert!(
        Path::new(&h.paths.identities_dir)
            .join("alpha/identity.json")
            .is_file()
    );
    h.close().await;
}

#[tokio::test]
async fn identity_remove_refuses_while_a_launch_record_cannot_be_read() {
    let h = TestDoorHarness::start("remove-launches", 64).await;
    h.client
        .call_rpc("config/identity/add", Some(&json!({ "name": "alpha" })))
        .await
        .expect("config.identity.add");
    // A record nothing can read: whose launch it is cannot be told, so it may be this identity's.
    let record = Path::new(&h.paths.launches_dir).join(format!("{LIVE_PID}.held.json"));
    std::fs::create_dir_all(&record).expect("an unreadable record");
    let remove = json!({ "name": "alpha", "confirm": true });
    let refused = h
        .client
        .call_rpc("config/identity/remove", Some(&remove))
        .await
        .expect_err("a launch record that cannot be read");
    assert!(refused.to_string().contains("directory"), "{refused}");
    let stored = Path::new(&h.paths.identities_dir).join("alpha/identity.json");
    assert!(stored.is_file());

    std::fs::remove_dir(&record).expect("remove the record");
    h.client
        .call_rpc("config/identity/remove", Some(&remove))
        .await
        .expect("no launch is recorded");
    assert!(!stored.exists());
    h.close().await;
}

/// A Keychain that notes whether the identity names lock was held when an entry was deleted from it.
struct LockWatchingKeychain {
    lock: PathBuf,
    held: Arc<Mutex<Vec<(String, bool)>>>,
}

impl DoorKeychainPort for LockWatchingKeychain {
    fn is_darwin(&self) -> bool {
        true
    }
    fn delete_cache<'a>(
        &'a self,
        owner: &'a str,
        _name: &'a str,
    ) -> BoxFuture<'a, Result<(), ConfigKeychainError>> {
        let held = (owner.to_owned(), self.lock.exists());
        self.held.lock().unwrap().push(held);
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn a_removed_identitys_id_is_free_only_once_its_keychain_entry_is_gone() {
    let held = Arc::new(Mutex::new(Vec::new()));
    let h = TestDoorHarness::start_with("remove-keychain", 64, |deps| {
        deps.keychain = Arc::new(LockWatchingKeychain {
            lock: Path::new(&deps.paths.root).join(".identity-names.lock"),
            held: Arc::clone(&held),
        });
    })
    .await;
    for (call, input) in [
        ("identity/add", json!({ "name": "alpha" })),
        (
            "identity/remove",
            json!({ "name": "alpha", "confirm": true }),
        ),
    ] {
        let path = format!("config/{call}");
        h.client.call_rpc(&path, Some(&input)).await.expect(call);
    }
    assert_eq!(*held.lock().unwrap(), [("identity alpha".to_owned(), true)]);
    assert!(
        !Path::new(&h.paths.root)
            .join(".identity-names.lock")
            .exists()
    );
    h.close().await;
}

/// A Keychain holding a Claude Code login for `work`, and a cached credential for the id `cached`, that answers nothing while `silent`.
struct LeftoverKeychain {
    silent: Arc<AtomicBool>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl DoorKeychainPort for LeftoverKeychain {
    fn is_darwin(&self) -> bool {
        true
    }
    fn cache_holds<'a>(&'a self, owner: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        self.asked.lock().unwrap().push(owner.to_owned());
        Box::pin(async move { Ok(owner == "identity cached") })
    }
    fn require_no_login_conflict<'a>(
        &'a self,
        dir: &'a str,
        _name: &'a str,
        keep: bool,
    ) -> BoxFuture<'a, Result<(), ConfigKeychainError>> {
        let answer = if self.silent.load(Ordering::SeqCst) {
            Err(ConfigKeychainError::Lookup("no answer".to_owned()))
        } else if dir.ends_with("/work") && !keep {
            Err(ConfigKeychainError::Conflict("a login is left".to_owned()))
        } else {
            Ok(())
        };
        Box::pin(async { answer })
    }
}

#[tokio::test]
async fn an_identity_is_not_added_over_a_keychain_login_left_behind_unless_it_is_kept() {
    let (silent, asked) = (Arc::new(AtomicBool::new(true)), Arc::new(Mutex::default()));
    let h = TestDoorHarness::start_with("add-keychain", 64, |deps| {
        deps.keychain = Arc::new(LeftoverKeychain {
            silent: Arc::clone(&silent),
            asked: Arc::clone(&asked),
        });
    })
    .await;
    let add = async |input: Value| {
        let answer = h.client.call_rpc("config/identity/add", Some(&input)).await;
        answer.map_err(|error| format!("{error:?}"))
    };
    let work = Path::new(&h.paths.identities_dir).join("work");
    // A Keychain that could not be asked is no conflict: the same call works once it answers.
    let unasked = add(json!({ "name": "work" })).await.expect_err("no answer");
    assert!(unasked.contains("SERVICE_UNAVAILABLE"), "{unasked}");
    silent.store(false, Ordering::SeqCst);
    let refused = add(json!({ "name": "work" })).await.expect_err("a login");
    assert!(refused.contains("CONFLICT"), "{refused}");
    assert!(refused.contains("a login is left"), "{refused}");
    assert!(!work.exists());

    let kept = add(json!({ "name": "work", "keepKeychainLogin": true })).await;
    assert_eq!(kept.expect("created")["action"], "created");
    assert!(work.exists());
    assert_eq!(*asked.lock().unwrap(), ["identity work"; 3]);
    // An id a cached credential is stored under belongs to an identity removed before it.
    add(json!({ "name": "cached" })).await.expect("created");
    assert!(!Path::new(&h.paths.identities_dir).join("cached").exists());
    h.close().await;
}

#[tokio::test]
async fn a_change_that_names_an_identity_waits_its_turn_behind_the_names_lock() {
    let h = TestDoorHarness::start("add-names-lock", 64).await;
    let pool = json!({ "name": "both", "identities": ["beta", "gamma"] });
    for (procedure, input) in [
        ("config/identity/add", json!({ "name": "beta" })),
        ("config/identity/add", json!({ "name": "gamma" })),
        ("config/pool/add", pool),
    ] {
        let made = h.client.call_rpc(procedure, Some(&input)).await;
        made.expect(procedure);
    }
    let record = json!({
        "identity": "identity-names",
        "pid": LIVE_PID,
        "token": "held",
        "acquiredAtMs": 1_776_000_000_000_u64,
    });
    std::fs::write(
        Path::new(&h.paths.root).join(".identity-names.lock"),
        format!("{record}\n"),
    )
    .expect("write names lock");

    let lend = json!({ "surface": "web-search", "lender": "gamma" });
    for (procedure, input) in [
        ("config/identity/add", json!({ "name": "alpha" })),
        ("config/identity/use", json!({ "name": "beta" })),
        ("config/pool/use", json!({ "name": "both" })),
        (
            "config/identity/set",
            json!({ "name": "beta", "toolLogin": [lend] }),
        ),
        (
            "config/identity/set",
            json!({ "name": "beta", "clearToolLogin": ["web-search"] }),
        ),
    ] {
        let refused = h
            .client
            .call_rpc(procedure, Some(&input))
            .await
            .expect_err(procedure);
        assert!(
            matches!(refused, FrontDoorClientError::Rpc { status: 503, .. }),
            "{procedure}: {refused:?}"
        );
    }
    assert!(!Path::new(&h.paths.active_identity_file).exists());
    assert!(!Path::new(&h.paths.identities_dir).join("alpha").exists());
    h.close().await;
}

#[tokio::test]
async fn identity_add_and_remove_refuse_a_name_an_unfinished_rename_holds() {
    let h = TestDoorHarness::start("unfinished-rename", 64).await;
    h.client
        .call_rpc("config/identity/add", Some(&json!({ "name": "alpha" })))
        .await
        .expect("config.identity.add");
    let journal = name_rename_record_file(&h.paths, "alpha", "beta");
    std::fs::create_dir_all(&h.paths.identity_name_renames_dir).expect("create the records");
    let record = json!({
        "version": 1,
        "id": "alpha",
        "from": "alpha",
        "to": "beta",
        "startedAt": "2026-12-16T12:00:00.000Z",
    });
    std::fs::write(&journal, format!("{record}\n")).expect("write rename record");

    for (procedure, input) in [
        (
            "config/identity/remove",
            json!({ "name": "alpha", "confirm": true }),
        ),
        ("config/identity/add", json!({ "name": "beta" })),
    ] {
        let refused = h
            .client
            .call_rpc(procedure, Some(&input))
            .await
            .expect_err(procedure);
        assert!(matches!(
            refused,
            FrontDoorClientError::Rpc { status: 400, .. }
        ));
    }

    assert!(
        Path::new(&h.paths.identities_dir)
            .join("alpha/identity.json")
            .is_file()
    );
    assert!(!Path::new(&h.paths.identities_dir).join("beta").exists());
    h.close().await;
}

#[tokio::test]
async fn config_crud_and_security_guards_over_rpc_and_rest() {
    let h = TestDoorHarness::start("config", 64).await;

    // --- identity add / set (secret & command source guards) / use / remove ---
    let added = h
        .client
        .call_rpc("config/identity/add", Some(&json!({ "name": "alpha" })))
        .await
        .expect("config.identity.add");
    assert_eq!(added.get("action").and_then(Value::as_str), Some("created"));

    let cmd_err = h
        .client
        .call_rpc(
            "config/identity/set",
            Some(&json!({
                "name": "alpha",
                "credential": {
                    "sources": [{ "command": ["sh", "-c", "echo secret"] }]
                }
            })),
        )
        .await
        .expect_err("command source must be rejected");
    assert!(matches!(
        cmd_err,
        FrontDoorClientError::Rpc { status: 400, .. }
    ));

    let id_updated = h
        .client
        .call_rpc(
            "config/identity/set",
            Some(&json!({
                "name": "alpha",
                "label": "Alpha Account",
                "credential": {
                    "sources": [{ "literal": concat!("sk-", "ant-literal-top-secret-999") }],
                    "cache": { "ttl": "1h" }
                }
            })),
        )
        .await
        .expect("config.identity.set");
    let id_view_str = id_updated.to_string();
    assert!(!id_view_str.contains(concat!("sk-", "ant-literal-top-secret-999")));
    assert_eq!(
        id_updated
            .get("value")
            .and_then(|v| v.get("label"))
            .and_then(Value::as_str),
        Some("Alpha Account")
    );

    let (rest_st, rest_use) = h
        .client
        .call_rest(
            Method::POST,
            "/rest/config/identity/use",
            Some(&json!({ "name": "alpha" })),
        )
        .await
        .expect("REST config.identity.use");
    assert_eq!(rest_st, StatusCode::OK);
    assert_eq!(
        rest_use.get("action").and_then(Value::as_str),
        Some("selected")
    );
    assert!(
        !std::fs::read_to_string(&h.paths.active_identity_file)
            .expect("read active-identity")
            .trim()
            .is_empty()
    );

    // --- profile add / set (extra.* rejection) / use / remove ---
    h.client
        .call_rpc("config/profile/add", Some(&json!({ "name": "work" })))
        .await
        .expect("config.profile.add");

    let extra_err = h
        .client
        .call_rpc(
            "config/profile/set",
            Some(&json!({
                "name": "work",
                "launch": {
                    "statusline": {
                        "set": {
                            "extra.command": ["sh", "-c", "id"]
                        }
                    }
                }
            })),
        )
        .await
        .expect_err("extra.* statusline segment must be rejected");
    assert!(matches!(
        extra_err,
        FrontDoorClientError::Rpc { status: 400, .. }
    ));

    let prof_updated = h
        .client
        .call_rpc(
            "config/profile/set",
            Some(&json!({
                "name": "work",
                "description": "Work defaults",
                "launch": { "headroom": true }
            })),
        )
        .await
        .expect("config.profile.set");
    assert_eq!(
        prof_updated.get("action").and_then(Value::as_str),
        Some("updated")
    );

    h.client
        .call_rpc("config/profile/use", Some(&json!({ "name": "work" })))
        .await
        .expect("config.profile.use");

    // --- pool add / set / use / remove ---
    h.client
        .call_rpc(
            "config/pool/add",
            Some(&json!({
                "name": "team",
                "identities": ["alpha"],
                "preference": "score"
            })),
        )
        .await
        .expect("config.pool.add");
    h.client
        .call_rpc(
            "config/pool/set",
            Some(&json!({
                "name": "team",
                "resumeOnLimit": true,
                "compactBeforeLimit": true,
                "compactAtUtilisation": 85
            })),
        )
        .await
        .expect("config.pool.set");
    h.client
        .call_rpc("config/pool/use", Some(&json!({ "name": "team" })))
        .await
        .expect("config.pool.use");

    // --- provider add / set (baseUrl guard + userinfo redaction) / remove ---
    let prov_added = h
        .client
        .call_rpc(
            "config/provider/add",
            Some(&json!({
                "name": "custom",
                "displayName": "Custom Provider",
                "baseUrl": "https://user:secretpass@api.example.test/v1",
                "credential": {
                    "sources": [{ "literal": "prov-secret-abc-123" }]
                }
            })),
        )
        .await
        .expect("config.provider.add");
    let prov_str = prov_added.to_string();
    assert!(!prov_str.contains("prov-secret-abc-123"));
    assert!(!prov_str.contains("secretpass"));

    let base_url_err = h
        .client
        .call_rpc(
            "config/provider/set",
            Some(&json!({
                "name": "custom",
                "baseUrl": "https://other.example.test/v1"
            })),
        )
        .await
        .expect_err("changing baseUrl without credential block must fail 400");
    assert!(matches!(
        base_url_err,
        FrontDoorClientError::Rpc { status: 400, .. }
    ));

    h.client
        .call_rpc(
            "config/provider/set",
            Some(&json!({
                "name": "custom",
                "baseUrl": "https://other.example.test/v1",
                "credential": {
                    "sources": [{ "env": "CUSTOM_PROVIDER_KEY" }]
                }
            })),
        )
        .await
        .expect("config.provider.set with sources succeeds");

    // --- rule add / set / remove ---
    let repo_dir = h._temp.path.join("repo");
    std::fs::create_dir_all(&repo_dir).expect("repo dir");
    let rule_path = repo_dir.to_string_lossy().into_owned();
    h.client
        .call_rpc(
            "config/rule/add",
            Some(&json!({
                "path": rule_path,
                "configProfile": "work",
                "identity": "alpha"
            })),
        )
        .await
        .expect("config.rule.add");
    h.client
        .call_rpc(
            "config/rule/set",
            Some(&json!({
                "path": rule_path,
                "identity": "pool:team"
            })),
        )
        .await
        .expect("config.rule.set");

    // --- route set / remove (model case folding) ---
    let route_set = h
        .client
        .call_rpc(
            "config/route/set",
            Some(&json!({
                "scope": { "kind": "global" },
                "model": "CLAUDE-SONNET-4-6",
                "target": "custom/model-a"
            })),
        )
        .await
        .expect("config.route.set");
    assert_eq!(
        route_set.get("name").and_then(Value::as_str),
        Some("claude-sonnet-4-6")
    );

    // confirm: false guard across removals, followed by confirm: true cleanups.
    for (proc_path, extra_fields) in [
        (
            "config/identity/remove",
            json!({ "name": "alpha", "confirm": false }),
        ),
        (
            "config/profile/remove",
            json!({ "name": "work", "confirm": false }),
        ),
        (
            "config/pool/remove",
            json!({ "name": "team", "confirm": false }),
        ),
        (
            "config/provider/remove",
            json!({ "name": "custom", "confirm": false }),
        ),
        (
            "config/rule/remove",
            json!({ "path": rule_path, "confirm": false }),
        ),
        (
            "config/route/remove",
            json!({ "scope": { "kind": "global" }, "model": "CLAUDE-SONNET-4-6", "confirm": false }),
        ),
    ] {
        let err = h
            .client
            .call_rpc(proc_path, Some(&extra_fields))
            .await
            .expect_err("confirm: false must refuse 400");
        assert!(
            matches!(err, FrontDoorClientError::Rpc { status: 400, .. }),
            "expected 400 for {proc_path}, got {err:?}"
        );
    }

    h.client
        .call_rpc(
            "config/route/remove",
            Some(&json!({ "scope": { "kind": "global" }, "model": "claude-sonnet-4-6", "confirm": true })),
        )
        .await
        .expect("config.route.remove");
    h.client
        .call_rpc(
            "config/rule/remove",
            Some(&json!({ "path": rule_path, "confirm": true })),
        )
        .await
        .expect("config.rule.remove");
    h.client
        .call_rpc(
            "config/pool/remove",
            Some(&json!({ "name": "team", "confirm": true })),
        )
        .await
        .expect("config.pool.remove");
    h.client
        .call_rpc(
            "config/provider/remove",
            Some(&json!({ "name": "custom", "confirm": true })),
        )
        .await
        .expect("config.provider.remove");
    h.client
        .call_rpc(
            "config/profile/remove",
            Some(&json!({ "name": "work", "confirm": true })),
        )
        .await
        .expect("config.profile.remove");
    h.client
        .call_rpc(
            "config/identity/remove",
            Some(&json!({ "name": "alpha", "confirm": true })),
        )
        .await
        .expect("config.identity.remove");

    h.close().await;
}

/// The door's refusal of one call: its status and its message.
async fn refusal(h: &TestDoorHarness, procedure: &str, input: Option<&Value>) -> (u16, String) {
    match h.client.call_rpc(procedure, input).await {
        Err(FrontDoorClientError::Rpc {
            status, message, ..
        }) => (status, message),
        other => panic!("{procedure}: {other:?}"),
    }
}

#[tokio::test]
async fn every_procedure_refuses_a_caller_without_the_control_token_and_does_nothing() {
    let h = TestDoorHarness::start("token", 64).await;
    for spec in DOOR_API_PROCEDURES {
        for token in [None, Some("another-doors-token")] {
            let uri = format!("/__agent-shim/orpc/{}", spec.rpc_path);
            let body = Some(Bytes::from_static(b"{}"));
            let answer = h.send_raw(Method::POST, &uri, token, body, &[]).await;
            assert_eq!(
                answer.status(),
                StatusCode::UNAUTHORIZED,
                "{}",
                spec.rpc_path
            );
        }
    }
    for calls in [&h.restart_calls, &h.refresh_calls, &h.codex_logout_calls] {
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    h.close().await;
}

#[tokio::test]
async fn a_control_read_that_cannot_be_answered_says_why_and_whose_fault_it_is() {
    let updates = Arc::new(Mutex::new(vec![
        UpdateCheckError::Download("no release could be read".to_owned()),
        UpdateCheckError::Conflict("an update is running".to_owned()),
        UpdateCheckError::Channel("another channel updates this".to_owned()),
    ]));
    let h = TestDoorHarness::start_with("refused-reads", 64, |deps| {
        deps.check_report = Arc::new(|_, _| Box::pin(async { Err("no check".to_owned()) }));
        deps.doctor_report = Arc::new(|| Box::pin(async { Err("no doctor".to_owned()) }));
        let pool_pick = Arc::clone(&deps.pool_pick);
        deps.pool_pick = Arc::new(move |pool, path| match pool {
            "unreadable" => Err("no usage".to_owned()),
            _ => pool_pick(pool, path),
        });
        let refuse = |what: &'static str| DoorApiError::bad_request(what);
        deps.resolve_launch = Arc::new(move |path, argv, env| {
            assert!(
                argv.is_empty() && env.is_empty(),
                "nothing the caller did not say"
            );
            let fault = match path.as_str() {
                "/refused" => refuse("no such identity"),
                _ => DoorApiError::internal_error("Internal server error"),
            };
            Box::pin(async move { Err(fault) })
        });
        deps.session_show = Arc::new(move |_, _| Err(refuse("no such session")));
        deps.check_for_update = Arc::new(move || {
            let refusal = updates.lock().unwrap().pop().unwrap();
            Box::pin(async move { Err(refusal) })
        });
    })
    .await;

    let relative = "path must be absolute";
    let unlisted = "00000000-not-observed";
    for (procedure, input, status, reason) in [
        (
            "usage/effectiveWindow",
            json!({ "identity": "beta" }),
            404,
            "identity beta has no usage snapshot yet",
        ),
        ("usage/live", json!({ "session": unlisted }), 404, unlisted),
        ("check/run", json!({ "path": "/work" }), 500, "no check"),
        ("check/run", json!({ "path": "work" }), 400, relative),
        (
            "pool/pick",
            json!({ "pool": "main", "path": "work" }),
            400,
            relative,
        ),
        (
            "pool/pick",
            json!({ "pool": "unreadable", "path": "/work" }),
            500,
            "no usage",
        ),
        (
            "pool/pick",
            json!({ "pool": "gone", "path": "/work" }),
            404,
            "no pools are configured, so none is named gone",
        ),
        ("launch/resolve", json!({ "path": "work" }), 400, relative),
        (
            "launch/resolve",
            json!({ "path": "/refused" }),
            400,
            "no such identity",
        ),
        (
            "launch/resolve",
            json!({ "path": "/broken" }),
            500,
            "Internal server error",
        ),
        (
            "agentTrees/show",
            json!({ "session": "gone" }),
            400,
            "no such session",
        ),
    ] {
        let (got, message) = refusal(&h, procedure, Some(&input)).await;
        let input = input.to_string();
        // A refused input carries its reason in the refusal's data.
        let told = message.contains(reason) || (status == 400 && reason == relative);
        assert!(
            got == status && told,
            "{procedure} {input}: {got} {message}"
        );
    }
    for (procedure, status, reason) in [
        ("doctor/run", 500, "no doctor"),
        ("update/check", 412, "another channel updates this"),
        ("update/check", 409, "an update is running"),
        ("update/check", 502, "no release could be read"),
    ] {
        let refused = refusal(&h, procedure, None).await;
        assert_eq!(refused, (status, reason.to_owned()), "{procedure}");
    }

    let pools = json!({ "beta": { "identities": ["alpha"] }, "main": { "identities": ["alpha"] } });
    let config = json!({ "pools": pools }).to_string();
    std::fs::write(&h.paths.global_config_file, config).expect("write the pools");
    let input = json!({ "pool": "gone", "path": "/work" });
    let (status, message) = refusal(&h, "pool/pick", Some(&input)).await;
    let named = "no pool is named gone; the live pools are \"beta\", \"main\"";
    assert_eq!((status, message.as_str()), (404, named));

    let input = json!({ "identity": "alpha", "provider": "custom" });
    let windows = h
        .client
        .call_rpc("usage/effectiveWindow", Some(&input))
        .await;
    let none_observed = json!({ "identity": "alpha", "provider": "custom" });
    assert_eq!(windows.expect("no windows is an answer"), none_observed);
    h.close().await;
}

#[tokio::test]
async fn control_api_reads_mutations_errors_and_after_response_restart() {
    let h = TestDoorHarness::start("control", 64).await;

    let usage_list = h
        .client
        .call_rpc("usage/list", None)
        .await
        .expect("usage.list");
    assert_eq!(
        usage_list
            .get("snapshots")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );

    let resets = h
        .client
        .call_rpc("usage/resets", None)
        .await
        .expect("usage.resets");
    assert!(resets.get("resets").is_some());

    let eff = h
        .client
        .call_rpc(
            "usage/effectiveWindow",
            Some(&json!({ "identity": "alpha" })),
        )
        .await
        .expect("usage.effectiveWindow");
    assert_eq!(eff.get("identity").and_then(Value::as_str), Some("alpha"));

    let live = h
        .client
        .call_rpc("usage/live", Some(&json!({})))
        .await
        .expect("usage.live");
    assert_eq!(
        live.get("sessions").and_then(Value::as_array).map(Vec::len),
        Some(1)
    );

    let fd_sessions = h
        .client
        .call_rpc("frontdoor/sessions", None)
        .await
        .expect("frontdoor.sessions");
    assert!(fd_sessions.get("sessions").is_some());

    let refreshed = h
        .client
        .call_rpc("frontdoor/refreshCatalogues", None)
        .await
        .expect("frontdoor.refreshCatalogues");
    assert_eq!(
        refreshed.get("requested").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(h.refresh_calls.load(Ordering::SeqCst), 1);

    let chk = h
        .client
        .call_rpc("check/run", Some(&json!({ "path": "/tmp/work" })))
        .await
        .expect("check.run");
    assert_eq!(
        chk.get("ambientCredential")
            .and_then(|a| a.get("ok"))
            .and_then(Value::as_bool),
        Some(true)
    );

    let doc_report = h
        .client
        .call_rpc("doctor/run", None)
        .await
        .expect("doctor.run");
    assert_eq!(doc_report.get("ok").and_then(Value::as_bool), Some(true));

    let picked = h
        .client
        .call_rpc(
            "pool/pick",
            Some(&json!({ "pool": "main", "path": "/tmp/work" })),
        )
        .await
        .expect("pool.pick");
    assert_eq!(picked.get("pick").and_then(Value::as_str), Some("alpha"));

    let upd = h
        .client
        .call_rpc("update/check", None)
        .await
        .expect("update.check");
    assert_eq!(upd.get("action").and_then(Value::as_str), Some("current"));

    let codex_st = h
        .client
        .call_rpc("codex/status", None)
        .await
        .expect("codex.status");
    assert_eq!(
        codex_st
            .get("codexProviders")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );

    let codex_out = h
        .client
        .call_rpc("codex/logout", None)
        .await
        .expect("codex.logout");
    assert_eq!(
        codex_out.get("revoked").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(h.codex_logout_calls.load(Ordering::SeqCst), 1);

    let launch_res = h
        .client
        .call_rpc("launch/resolve", Some(&json!({ "path": "/tmp/work" })))
        .await
        .expect("launch.resolve");
    assert_eq!(
        launch_res.get("bin").and_then(Value::as_str),
        Some("claude")
    );

    let trees_list = h
        .client
        .call_rpc("agentTrees/list", Some(&json!({})))
        .await
        .expect("agentTrees.list");
    assert_eq!(trees_list.as_array().map(Vec::len), Some(1));

    let tree_show = h
        .client
        .call_rpc(
            "agentTrees/show",
            Some(&json!({ "session": "sess-tree-1" })),
        )
        .await
        .expect("agentTrees.show");
    assert_eq!(
        tree_show
            .get("liveOnly")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );

    // AfterResponse restart callback runs after response delivery finishes.
    assert_eq!(h.restart_calls.load(Ordering::SeqCst), 0);
    let restart_out = h
        .client
        .call_rpc("frontdoor/restart", None)
        .await
        .expect("frontdoor.restart");
    assert_eq!(
        restart_out.get("action").and_then(Value::as_str),
        Some("restarting")
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while h.restart_calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("afterResponse restart hook must fire after response body");

    h.close().await;
}

#[tokio::test]
async fn dual_sse_streams_last_event_id_and_410_gone() {
    let h = TestDoorHarness::start("sse", 3).await;

    // 1. Unknown source fails pre-stream with 404 NOT_FOUND.
    let unknown_src = h
        .client
        .subscribe_rpc_sse(
            "events/subscribe",
            Some(&json!({ "sources": ["bogus"] })),
            None,
        )
        .await
        .err()
        .expect("unknown source must error");
    assert!(matches!(
        unknown_src,
        FrontDoorClientError::Rpc {
            status: 404,
            ref code,
            ..
        } if code == "NOT_FOUND"
    ));

    // 2. events.subscribe over RPC (filtered to "rc") + REST (unfiltered).
    let mut rpc_events = h
        .client
        .subscribe_rpc_sse(
            "events/subscribe",
            Some(&json!({ "sources": ["rc"] })),
            None,
        )
        .await
        .expect("rpc events/subscribe");
    let mut rest_events_resp = h
        .send_raw(
            Method::GET,
            "/__agent-shim/orpc/rest/events",
            Some(CONTROL_TOKEN),
            None,
            &[],
        )
        .await;
    assert_eq!(rest_events_resp.status(), StatusCode::OK);
    let mut rest_buf = Vec::new();

    // Non-rc event goes to REST unfiltered stream, filtered out of RPC "rc" stream.
    let launch_pub = h.events.publisher(LAUNCH_EVENT_SOURCE);
    launch_pub.publish(json!({ "pid": 123 }));
    h.fanout.publish(&RcStreamEvent {
        session: SESSION_1.to_owned(),
        envelope: json!({
            "event_type": "assistant",
            "sequence_num": 1,
            "source": "worker",
        }),
    });

    let ev_rpc = tokio::time::timeout(Duration::from_secs(3), rpc_events.next_event())
        .await
        .expect("rpc event timeout")
        .expect("rpc event ok")
        .expect("rpc event some");
    assert_eq!(
        ev_rpc.data.get("source").and_then(Value::as_str),
        Some("rc")
    );
    assert_eq!(ev_rpc.event.as_deref(), Some("message"));

    let rest_first = next_rest_sse_event(rest_events_resp.body_mut(), &mut rest_buf).await;
    assert_eq!(
        rest_first.data.get("source").and_then(Value::as_str),
        Some("launch")
    );
    let rest_second = next_rest_sse_event(rest_events_resp.body_mut(), &mut rest_buf).await;
    assert_eq!(
        rest_second.data.get("source").and_then(Value::as_str),
        Some("rc")
    );

    // 3. rc.subscribe filtered to SESSION_1 drops SESSION_2 events and receives SESSION_1.
    let mut rc_sub = h
        .client
        .subscribe_rpc_sse("rc/subscribe", Some(&json!({ "session": SESSION_1 })), None)
        .await
        .expect("rc/subscribe");
    h.fanout.publish(&RcStreamEvent {
        session: SESSION_2.to_owned(),
        envelope: json!({ "event_type": "assistant", "sequence_num": 10 }),
    });
    h.fanout.publish(&RcStreamEvent {
        session: SESSION_1.to_owned(),
        envelope: json!({ "event_type": "assistant", "sequence_num": 11 }),
    });
    let rc_ev = tokio::time::timeout(Duration::from_secs(3), rc_sub.next_event())
        .await
        .expect("rc.subscribe timeout")
        .expect("rc.subscribe ok")
        .expect("rc.subscribe some");
    assert_eq!(rc_ev.id.as_deref(), Some("11"));
    assert_eq!(
        rc_ev.data.get("session").and_then(Value::as_str),
        Some(SESSION_1)
    );

    // 4. rcSessions.eventsPage, Last-Event-ID precedence over since, live append, and 410 GONE.
    let before = h.session_events.head();
    h.session_events.append(RcSessionTransition::WorkerState {
        session: SESSION_1.to_owned(),
        state: "running".to_owned(),
        previous: None,
        at: 100.0,
    });
    h.session_events.append(RcSessionTransition::WorkerState {
        session: SESSION_1.to_owned(),
        state: "idle".to_owned(),
        previous: Some("running".to_owned()),
        at: 101.0,
    });

    let page = h
        .client
        .call_rpc("rcSessions/eventsPage", Some(&json!({ "since": before })))
        .await
        .expect("rcSessions.eventsPage");
    let evs = page
        .get("events")
        .and_then(Value::as_array)
        .expect("events array");
    assert_eq!(evs.len(), 2);
    let c1 = evs[0]
        .get("cursor")
        .and_then(Value::as_str)
        .expect("c1")
        .to_owned();
    let c2 = evs[1]
        .get("cursor")
        .and_then(Value::as_str)
        .expect("c2")
        .to_owned();

    // Header Last-Event-ID wins over stale ?since=before, replaying only event 2.
    let mut sess_rest = h
        .send_raw(
            Method::GET,
            &format!("/__agent-shim/orpc/rest/rc/session-events?since={before}"),
            Some(CONTROL_TOKEN),
            None,
            &[("last-event-id", &c1)],
        )
        .await;
    assert_eq!(sess_rest.status(), StatusCode::OK);
    let mut sess_buf = Vec::new();
    let replayed = next_rest_sse_event(sess_rest.body_mut(), &mut sess_buf).await;
    assert_eq!(replayed.id.as_deref(), Some(c2.as_str()));

    // Overflow ring buffer (capacity 3): appending 2 more evicts c1 & c2.
    h.session_events.append(RcSessionTransition::SessionEnded {
        session: SESSION_1.to_owned(),
        reason: RcSessionEndReason::Archived,
        at: 102.0,
    });
    h.session_events.append(RcSessionTransition::SessionEnded {
        session: SESSION_2.to_owned(),
        reason: RcSessionEndReason::Expired,
        at: 103.0,
    });

    let expired_err = h
        .client
        .subscribe_rpc_sse(
            "rcSessions/events",
            Some(&json!({ "since": format!("{GENERATION}.0") })),
            None,
        )
        .await
        .err()
        .expect("evicted cursor must fail with 410 GONE");
    assert!(matches!(
        expired_err,
        FrontDoorClientError::Rpc {
            ref code,
            status: 410,
            ref message,
            ref data,
        } if code == "GONE"
            && message.contains("cursor expired, resync from status")
            && data.as_ref() == Some(&json!({ "head": h.session_events.head() }))
    ));

    drop(rpc_events);
    drop(rest_events_resp);
    drop(rc_sub);
    drop(sess_rest);
    h.close().await;
}

#[tokio::test]
async fn bespoke_rc_control_routes_and_rc_client_page() {
    let h = TestDoorHarness::start("bespoke", 64).await;

    // GET /__agent-shim/rc/sessions, /status, /pending
    let (st, sessions) = h
        .client
        .call_rc_control(Method::GET, "/sessions", None)
        .await
        .expect("rc sessions");
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        sessions
            .get("sessions")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );

    let (st, missing_status) = h
        .client
        .call_rc_control(Method::GET, "/status?session=unknown", None)
        .await
        .expect("rc status unknown");
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert!(missing_status.get("error").is_some());

    let (st, pending) = h
        .client
        .call_rc_control(Method::GET, &format!("/pending?session={SESSION_1}"), None)
        .await
        .expect("rc pending");
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        pending
            .get("pending")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );

    // POST /__agent-shim/rc/inject & /answer validation + execution
    let (st, _) = h
        .client
        .call_rc_control(
            Method::POST,
            "/inject",
            Some(&json!({ "session": SESSION_1 })),
        )
        .await
        .expect("rc inject missing text");
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, inj) = h
        .client
        .call_rc_control(
            Method::POST,
            "/inject",
            Some(&json!({ "session": SESSION_1, "text": "hello worker" })),
        )
        .await
        .expect("rc inject");
    assert_eq!(st, StatusCode::OK);
    assert_eq!(inj.get("session").and_then(Value::as_str), Some(SESSION_1));

    let (st, _) = h
        .client
        .call_rc_control(
            Method::POST,
            "/answer",
            Some(&json!({
                "session": SESSION_1,
                "request": "req-1",
                "approve": true,
                "choices": "not-an-object"
            })),
        )
        .await
        .expect("rc answer bad choices");
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, ans) = h
        .client
        .call_rc_control(
            Method::POST,
            "/answer",
            Some(&json!({
                "session": SESSION_1,
                "request": "req-1",
                "approve": true,
                "choices": [["Yes"]]
            })),
        )
        .await
        .expect("rc answer");
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ans.get("request").and_then(Value::as_str), Some("req-1"));

    // POST /__agent-shim/rc/interrupt
    let (st, _) = h
        .client
        .call_rc_control(
            Method::POST,
            "/interrupt",
            Some(&json!({ "session": SESSION_1 })),
        )
        .await
        .expect("rc interrupt");
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h.rc.state.lock().expect("lock").injected.len(), 1);
    assert_eq!(h.rc.state.lock().expect("lock").answered.len(), 1);
    assert_eq!(h.rc.state.lock().expect("lock").commands.len(), 1);

    // GET /__agent-shim/client over real HTTPS with Bearer, ?token=, 401, and 405.
    let ok_bearer = h
        .send_raw(Method::GET, RC_CLIENT_PATH, Some(CONTROL_TOKEN), None, &[])
        .await;
    assert_eq!(ok_bearer.status(), StatusCode::OK);
    assert!(
        ok_bearer
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|csp| csp.contains("default-src 'none'"))
    );
    let html_bytes = ok_bearer
        .into_body()
        .collect()
        .await
        .expect("collect html")
        .to_bytes();
    let html_text = String::from_utf8(html_bytes.to_vec()).expect("utf8 html");
    assert_eq!(html_text, RC_CLIENT_PAGE_HTML);
    assert!(html_text.contains("var API_PREFIX = '/__agent-shim/orpc';"));
    assert!(!html_text.contains(CONTROL_TOKEN));

    let ok_query = h
        .send_raw(
            Method::GET,
            &format!("{RC_CLIENT_PATH}?token={CONTROL_TOKEN}"),
            None,
            None,
            &[],
        )
        .await;
    assert_eq!(ok_query.status(), StatusCode::OK);

    let bad_method = h
        .send_raw(Method::POST, RC_CLIENT_PATH, Some(CONTROL_TOKEN), None, &[])
        .await;
    assert_eq!(bad_method.status(), StatusCode::METHOD_NOT_ALLOWED);

    h.close().await;
}

/// Runs a read that finishes only once the event loop has turned, as a slow read of the process table would hold it up, and says whether it did.
fn waits_for_the_event_loop(turned: &Arc<(Mutex<bool>, Condvar)>) -> bool {
    let (seen, told) = &**turned;
    let (seen, _) = told
        .wait_timeout_while(seen.lock().unwrap(), Duration::from_secs(5), |seen| !*seen)
        .unwrap();
    *seen
}

#[tokio::test(flavor = "current_thread")]
async fn status_reads_leave_the_event_loop_free_and_tell_live_processes_from_gone_ones() {
    const GONE_PID: u32 = LIVE_PID + 1;
    let turned = Arc::new((Mutex::new(false), Condvar::new()));
    let blocked = Arc::new(AtomicBool::new(false));
    let h = TestDoorHarness::start_with("status-reads", 8, |deps| {
        for (pid, token) in [(LIVE_PID, "live"), (GONE_PID, "gone")] {
            write_front_door_session(
                &RealDoorFs,
                Path::new(&deps.paths.frontdoor_sessions_dir),
                &FrontDoorSession {
                    pid,
                    started_at: 0,
                    token: token.to_owned(),
                    supervisor_pid: None,
                    session_id: None,
                    identity: None,
                    models: None,
                    config_dir: None,
                    claude_version: None,
                },
            )
            .unwrap();
        }
        let held = {
            let (turned, blocked) = (Arc::clone(&turned), Arc::clone(&blocked));
            move || {
                if !waits_for_the_event_loop(&turned) {
                    blocked.store(true, Ordering::SeqCst);
                }
            }
        };
        let codex_held = held.clone();
        deps.is_running = Arc::new(move |pid| {
            held();
            pid == LIVE_PID
        });
        deps.codex_status = Arc::new(move || {
            codex_held();
            Ok(json!({ "signIn": { "state": "none" }, "codexProviders": [] }))
        });
    })
    .await;
    for method in ["frontdoor/status", "frontdoor/sessions", "codex/status"] {
        *turned.0.lock().unwrap() = false;
        let turning = Arc::clone(&turned);
        // One thread runs everything here, so this runs while the read waits only if the read is on another.
        let turn = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            *turning.0.lock().unwrap() = true;
            turning.1.notify_all();
        };
        let (answer, ()) = tokio::join!(h.client.call_rpc(method, None), turn);
        let answer = answer.unwrap_or_else(|error| panic!("{method}: {error:?}"));
        assert!(
            !blocked.load(Ordering::SeqCst),
            "{method} held the event loop"
        );
        if method != "codex/status" {
            let alive: BTreeMap<u64, bool> = answer["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|session| (session["pid"].as_u64().unwrap(), session["alive"] == true))
                .collect();
            assert_eq!(
                alive,
                BTreeMap::from([(u64::from(LIVE_PID), true), (u64::from(GONE_PID), false)]),
                "{method}"
            );
        }
    }
}

/// Calls `config/<name>` and holds its answer to `expected`: the value it reports, or the status it refuses with.
async fn config(h: &TestDoorHarness, name: &str, input: Value, expected: Result<Value, u16>) {
    let path = format!("config/{name}");
    let called = h.client.call_rpc(&path, Some(&input));
    match (called.await, expected) {
        (Ok(answer), Ok(value)) => assert_eq!(answer["value"], value, "{name} {input}"),
        (Err(FrontDoorClientError::Rpc { status, .. }), Err(refusal)) => {
            assert_eq!(status, refusal, "{name} {input}");
        }
        (answer, expected) => panic!("{name} {input}: {answer:?}, not {expected:?}"),
    }
}

/// Calls `config/<name>` and holds its whole answer to `expected`.
async fn config_answers(h: &TestDoorHarness, name: &str, input: Value, expected: Value) {
    let path = format!("config/{name}");
    let called = h.client.call_rpc(&path, Some(&input));
    assert_eq!(called.await.unwrap(), expected, "{name} {input}");
}

const BAD_REQUEST: Result<Value, u16> = Err(400);
const NOT_FOUND: Result<Value, u16> = Err(404);
const CONFLICT: Result<Value, u16> = Err(409);

#[tokio::test]
async fn an_identity_is_changed_a_field_at_a_time_and_refused_what_does_not_exist() {
    let h = TestDoorHarness::start("config-identity", 8).await;
    let plain = || json!({"name": "work", "allowAmbientCredential": false});
    let with = |field: &str, value: Value| {
        let mut identity = plain();
        identity[field] = value;
        Ok(identity)
    };
    let set = async |field: &str, value: Value, expected| {
        let input = json!({"name": "work", field: value});
        config(&h, "identity/set", input, expected).await;
    };
    config(&h, "identity/add", json!({"name": "work"}), Ok(plain())).await;
    config(&h, "identity/add", json!({"name": "work"}), CONFLICT).await;
    config(&h, "identity/set", json!({"name": "work"}), BAD_REQUEST).await;
    let ghost = json!({"name": "ghost", "label": "Example"});
    config(&h, "identity/set", ghost, NOT_FOUND).await;
    config(&h, "identity/use", json!({"name": "ghost"}), NOT_FOUND).await;

    set("provider", json!("z"), NOT_FOUND).await;
    set("defaultConfigProfile", json!("client"), NOT_FOUND).await;
    let provider = json!({"name": "z", "displayName": "Z", "baseUrl": "https://example.com/v", "credential": {"sources": [{"env": "Z"}]}});
    h.client
        .call_rpc("config/provider/add", Some(&provider))
        .await
        .unwrap();
    h.client
        .call_rpc("config/profile/add", Some(&json!({"name": "client"})))
        .await
        .unwrap();
    let anchors = json!([{"days": ["mon", "fri"], "time": "06:00", "timeZone": "Europe/London"}]);
    for (field, value) in [
        ("provider", json!("z")),
        ("defaultConfigProfile", json!("client")),
        ("label", json!("Example Org")),
        ("anchors", anchors),
    ] {
        set(field, value.clone(), with(field, value)).await;
        set(field, json!(false), Ok(plain())).await;
    }
    set("label", json!("Example\nOrg"), BAD_REQUEST).await;
    set("label", json!("  "), BAD_REQUEST).await;
    let day_only = json!([{"days": ["mon"], "time": "6am"}]);
    set("anchors", day_only, BAD_REQUEST).await;

    let sources = json!([{"env": "WORK_TOKEN"}, {"literal": "placeholder"}]);
    let shown = json!([{"kind": "env", "variable": "WORK_TOKEN"}, {"kind": "literal"}]);
    let credential = json!({"sources": sources, "target": "oauthToken", "cache": {"ttl": "12h"}});
    let reported = json!({"target": "oauthToken", "sources": shown, "cache": {"ttl": "12h"}});
    set("credential", credential, with("credential", reported)).await;
    let retargeted = json!({"target": "bearer", "sources": shown});
    let retarget = json!({"target": "bearer", "cache": false});
    set("credential", retarget, with("credential", retargeted)).await;
    set("credential", json!(false), Ok(plain())).await;
}

#[tokio::test]
async fn a_profiles_launch_settings_are_merged_and_held_to_what_they_allow() {
    let h = TestDoorHarness::start("config-profile", 8).await;
    let set = async |change: Value, expected| {
        let mut input = change;
        input["name"] = json!("client");
        config(&h, "profile/set", input, expected).await;
    };
    let client = json!({"name": "client", "description": "Client work"});
    let described = json!({"description": "Client work"});
    config(&h, "profile/add", client.clone(), Ok(described)).await;
    config(&h, "profile/add", client, CONFLICT).await;
    config(&h, "profile/add", json!({"name": "base"}), Ok(json!({}))).await;
    config(&h, "profile/use", json!({"name": "ghost"}), NOT_FOUND).await;
    let ghost = json!({"name": "ghost", "description": "x"});
    config(&h, "profile/set", ghost, NOT_FOUND).await;
    set(json!({}), BAD_REQUEST).await;
    set(json!({"category": {"secret": true}}), BAD_REQUEST).await;

    let launch = json!({"headroom": true, "provider": "z", "claudeVersion": "2.1.220"});
    let whole = |launch: &Value| {
        Ok(
            json!({"description": "Client work", "extends": ["base"], "categories": {"history": false}, "launch": launch}),
        )
    };
    let change = json!({"extends": ["base"], "category": {"history": false}, "launch": launch});
    set(change, whole(&launch)).await;
    let with = |field: &str, value: Value| {
        let mut launch = launch.clone();
        launch[field] = value;
        whole(&launch)
    };
    let hosts = json!(["mcp.example.com"]);
    let bypass = |value: Value| json!({"launch": {"proxyBypass": value}});
    set(bypass(hosts.clone()), with("proxyBypass", hosts)).await;
    set(bypass(json!(["api.anthropic.com"])), BAD_REQUEST).await;
    set(bypass(json!(false)), whole(&launch)).await;

    let style = |change: Value| json!({"launch": {"statusline": change}});
    let styled = json!({"layout": {"header": ["model"]}, "bar": {"width": 6}});
    let change = json!({"set": {"layout.header": ["model"], "bar.width": 6}});
    set(style(change), with("statusline", styled)).await;
    let merged = json!({"layout": {"header": ["model"]}, "bands": {"warnAt": 50}});
    let change = json!({"set": {"bands.warnAt": 50}, "unset": ["bar.width"]});
    set(style(change), with("statusline", merged.clone())).await;
    for refused in [
        json!({"bar.width": 0}),
        json!({"bar.colour": 1}),
        json!({"extra.command": ["git", "describe"]}),
        json!({"layout.header": ["model", "extra"], "extra": {"command": ["git"]}}),
    ] {
        set(style(json!({ "set": refused })), BAD_REQUEST).await;
    }
    let change = json!({"unset": ["extra.command"]});
    set(style(change), with("statusline", merged)).await;
    let change = json!({"unset": ["layout.header", "bands.warnAt"]});
    set(style(change), whole(&launch)).await;

    let cleared = json!({"categories": {"history": false}, "launch": {"headroom": true, "claudeVersion": "2.1.220"}});
    let change = json!({"extends": false, "description": false, "launch": {"provider": false}});
    set(change, Ok(cleared)).await;
}

#[tokio::test]
async fn a_pool_holds_only_identities_that_exist_and_settings_that_agree() {
    let h = TestDoorHarness::start("config-pool", 8).await;
    for name in ["work", "personal"] {
        let identity = json!({ "name": name });
        let added = h.client.call_rpc("config/identity/add", Some(&identity));
        added.await.unwrap();
    }
    let subs = |change: Value| {
        let mut input = change;
        input["name"] = json!("subs");
        input
    };
    let (work, both) = (json!(["work"]), json!(["work", "personal"]));
    for (call, change, expected) in [
        ("add", json!({"identities": ["work", "ghost"]}), NOT_FOUND),
        (
            "add",
            json!({"identities": work, "compactBeforeLimit": true}),
            BAD_REQUEST,
        ),
        (
            "add",
            json!({"identities": both, "preference": "listed"}),
            Ok(json!({"identities": both, "preference": "listed"})),
        ),
        ("add", json!({"identities": work}), CONFLICT),
        ("set", json!({}), BAD_REQUEST),
        (
            "set",
            json!({"resumeOnLimit": true}),
            Ok(json!({"identities": both, "preference": "listed", "resumeOnLimit": true})),
        ),
        (
            "set",
            json!({"identities": ["personal", "work"], "preference": false}),
            Ok(json!({"identities": ["personal", "work"], "resumeOnLimit": true})),
        ),
        (
            "set",
            json!({"identities": work, "compactBeforeLimit": true, "compactAtUtilisation": 85}),
            Ok(
                json!({"identities": work, "resumeOnLimit": true, "compactBeforeLimit": true, "compactAtUtilisation": 85}),
            ),
        ),
        (
            "set",
            json!({"preference": "listed"}),
            Ok(
                json!({"identities": work, "preference": "listed", "resumeOnLimit": true, "compactBeforeLimit": true, "compactAtUtilisation": 85}),
            ),
        ),
        ("set", json!({"resumeOnLimit": false}), BAD_REQUEST),
        (
            "set",
            json!({"preference": false, "compactAtUtilisation": false}),
            Ok(json!({"identities": work, "resumeOnLimit": true, "compactBeforeLimit": true})),
        ),
        (
            "set",
            json!({"resumeOnLimit": false, "compactBeforeLimit": false}),
            Ok(json!({"identities": work})),
        ),
    ] {
        config(&h, &format!("pool/{call}"), subs(change), expected).await;
    }
    config(&h, "pool/use", json!({"name": "ghost"}), NOT_FOUND).await;
}

#[tokio::test]
async fn a_providers_address_moves_only_with_a_credential_named_for_it() {
    let h = TestDoorHarness::start("config-provider", 8).await;
    let base = "https://api.example.com/anthropic";
    let shown = json!({"target": "apiKey", "sources": [{"kind": "env", "variable": "Z"}]});
    let value = |base: &str, credential: &Value| {
        Ok(
            json!({"name": "z", "kind": "http", "displayName": "Z", "baseUrl": base, "credential": credential}),
        )
    };
    let add = |change: Value| {
        let mut input = json!({"name": "z", "displayName": "Z", "baseUrl": base, "credential": {"sources": [{"env": "Z"}], "target": "apiKey"}});
        let input_fields = input.as_object_mut().unwrap();
        input_fields.extend(change.as_object().unwrap().clone());
        input
    };
    let command = json!({"credential": {"sources": [{"command": ["sh", "-c", "echo token"]}]}});
    config(&h, "provider/add", add(command), BAD_REQUEST).await;
    let env = json!({"env": {"NODE_OPTIONS": "--require /tmp/x.js"}});
    config(&h, "provider/add", add(env), BAD_REQUEST).await;
    let codex = json!({"name": "bad", "kind": "codex"});
    config(&h, "provider/add", add(codex), BAD_REQUEST).await;

    // The address is stored whole and reported without what may be secret in it.
    let secret = json!({"baseUrl": "https://user:hunter2@api.example.com/anthropic?key=abc"});
    config(&h, "provider/add", add(secret), value(base, &shown)).await;
    config(&h, "provider/add", add(json!({})), CONFLICT).await;
    let set = async |change: Value, expected| {
        let mut input = change;
        input["name"] = json!("z");
        config(&h, "provider/set", input, expected).await;
    };
    set(json!({}), BAD_REQUEST).await;
    let moved = "https://elsewhere.example.com";
    set(json!({ "baseUrl": moved }), BAD_REQUEST).await;
    let named = json!({"baseUrl": moved, "credential": {"sources": [{"op": "op://vault/z/credential"}], "cache": {"ttl": "1h"}}});
    let op = json!({"target": "apiKey", "sources": [{"kind": "op", "reference": "op://vault/z/credential"}], "cache": {"ttl": "1h"}});
    set(named, value(moved, &op)).await;
    let same = json!({"baseUrl": moved, "displayName": "Z"});
    set(same, value(moved, &op)).await;
    for (input, expected) in [
        (json!({"name": "ghost", "confirm": true}), NOT_FOUND),
        (json!({"name": "z", "confirm": false}), BAD_REQUEST),
    ] {
        config(&h, "provider/remove", input, expected).await;
    }
}

#[tokio::test]
async fn a_rule_names_what_exists_and_a_route_goes_where_it_can() {
    let h = TestDoorHarness::start("config-rule", 8).await;
    for (call, input) in [
        ("profile/add", json!({"name": "client"})),
        ("identity/add", json!({"name": "work"})),
        (
            "provider/add",
            json!({"name": "z", "displayName": "Z", "baseUrl": "https://example.com", "credential": {"sources": [{"env": "Z"}]}}),
        ),
    ] {
        let path = format!("config/{call}");
        h.client.call_rpc(&path, Some(&input)).await.unwrap();
    }
    let acme = |change: Value| {
        let mut input = change;
        input["path"] = json!("/work/acme");
        input
    };
    let profiled = acme(json!({"configProfile": "client"}));
    let both = acme(json!({"configProfile": "client", "identity": "work"}));
    for (call, input, expected) in [
        ("rule/add", acme(json!({"identity": "ghost"})), NOT_FOUND),
        (
            "rule/add",
            acme(json!({"configProfile": "ghost"})),
            NOT_FOUND,
        ),
        ("rule/add", acme(json!({})), BAD_REQUEST),
        ("rule/add", profiled.clone(), Ok(profiled)),
        ("rule/add", acme(json!({"identity": "work"})), CONFLICT),
        ("rule/set", acme(json!({"identity": "work"})), Ok(both)),
        ("rule/set", acme(json!({})), BAD_REQUEST),
        (
            "rule/set",
            json!({"path": "/nowhere", "identity": "work"}),
            NOT_FOUND,
        ),
    ] {
        config(&h, call, input, expected).await;
    }

    let global = json!({"kind": "global"});
    let route = |scope: &Value, model: &str, target: &str| json!({"scope": scope, "model": model, "target": target});
    let family = format!("auto/family:{}", family_key_of("glm-5.3"));
    for (scope, model, target, shown) in [
        (&global, "opus", "z/glm-5.3", "global"),
        (
            &json!({"kind": "session", "name": "abc"}),
            "HAIKU",
            "z/air",
            "session:abc",
        ),
        (&global, "sonnet", family.as_str(), "global"),
    ] {
        let stored = json!({"scope": shown, "model": model.to_lowercase(), "target": target});
        let input = route(scope, model, target);
        config(&h, "route/set", input, Ok(stored)).await;
    }
    let ghost = json!({"kind": "identity", "name": "ghost"});
    for refused in [
        route(&global, "opus", "nowhere/glm"),
        route(&ghost, "opus", "z/glm"),
        // Provider `z` is defined and has no default model, so the door can route nothing there by its name alone.
        route(&global, "opus", "auto/z"),
        route(&global, "opus", "auto/family:unknown"),
        route(&global, "z/opus", "z/glm"),
    ] {
        config(&h, "route/set", refused, BAD_REQUEST).await;
    }
    let remove = |model: &str| json!({"scope": global, "model": model, "confirm": true});
    let removed = |keys: Value| json!({"action": "removed", "kind": "route", "name": "opus", "removed": keys});
    config_answers(&h, "route/remove", remove("opus"), removed(json!(["opus"]))).await;
    config(&h, "route/remove", remove("opus"), BAD_REQUEST).await;
    // One removal takes each spelling a hand edit gave the name.
    let edited = json!({"schemaVersion": 1, "global": {"Opus": "z/glm-5.3", "opus": "z/air"}});
    std::fs::write(&h.paths.route_overrides_file, edited.to_string()).unwrap();
    let both = removed(json!(["Opus", "opus"]));
    config_answers(&h, "route/remove", remove("OPUS"), both).await;
}

#[tokio::test]
async fn session_events_are_paged_by_one_consumers_buffer_and_their_streams_end_with_the_log() {
    const PAGE: usize = 100;
    let h = TestDoorHarness::start("session-event-pages", PAGE + 1).await;
    for _ in 0..=PAGE {
        h.session_events.append(RcSessionTransition::SessionEnded {
            session: SESSION_1.to_owned(),
            reason: RcSessionEndReason::Archived,
            at: 1.0,
        });
    }
    for input in [json!({}), json!({ "limit": PAGE })] {
        let page = h
            .client
            .call_rpc("rcSessions/eventsPage", Some(&input))
            .await
            .expect("a page");
        assert_eq!(page["events"].as_array().map(Vec::len), Some(PAGE));
        assert_eq!(page["more"], true, "{input}");
    }
    let (status, _) = refusal(
        &h,
        "rcSessions/eventsPage",
        Some(&json!({ "limit": PAGE + 1 })),
    )
    .await;
    assert_eq!(status, 400);

    let stream = h
        .send_raw(
            Method::GET,
            "/__agent-shim/orpc/rest/rc/session-events",
            Some(CONTROL_TOKEN),
            None,
            &[],
        )
        .await;
    assert_eq!(stream.status(), StatusCode::OK);
    h.session_events.close();
    tokio::time::timeout(Duration::from_secs(5), stream.into_body().collect())
        .await
        .expect("an open stream ends with the log")
        .expect("and ends whole");
    h.close().await;
}

#[tokio::test]
async fn live_usage_tells_a_session_that_filed_nothing_from_one_never_observed() {
    const QUIET: &str = "cse_quiet";
    let h = TestDoorHarness::start_with("live-usage", 64, |deps| {
        deps.rc = Arc::new(MockRcRuntime {
            quiet_session: Some(QUIET),
            ..MockRcRuntime::new()
        });
    })
    .await;
    let named = h
        .client
        .call_rpc("usage/live", Some(&json!({ "session": SESSION_1 })))
        .await
        .expect("live usage");
    assert_eq!(named["sessions"][0]["session"], SESSION_1);
    assert_eq!(named["latest"], named["sessions"][0]);
    assert_eq!(
        refusal(&h, "usage/live", Some(&json!({ "session": QUIET }))).await,
        (
            404,
            format!(
                "session {QUIET} has filed no rate_limit_event on its stream yet: the worker emits one only once a turn has completed, so retry after this session's next turn"
            )
        )
    );
    h.close().await;
}

#[tokio::test]
async fn a_launch_answer_outside_its_closed_shape_is_refused_without_what_it_held() {
    const SECRET_SHAPED: &str = "made-up-token-value";
    let h = TestDoorHarness::start_with("leaking-launch", 64, |deps| {
        let resolve = Arc::clone(&deps.resolve_launch);
        deps.resolve_launch = Arc::new(move |path, argv, env| {
            let resolved = resolve(path, argv, env);
            Box::pin(async move {
                let mut answer = resolved.await?;
                answer["leaked"] = json!(SECRET_SHAPED);
                Ok(answer)
            })
        });
    })
    .await;
    let answer = h
        .send_raw(
            Method::POST,
            "/__agent-shim/orpc/launch/resolve",
            Some(CONTROL_TOKEN),
            Some(Bytes::from(r#"{"json":{"path":"/work"}}"#)),
            &[],
        )
        .await;
    let (status, body) = TestDoorHarness::read_json(answer).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!body.to_string().contains(SECRET_SHAPED), "{body}");
    h.close().await;
}

#[tokio::test]
async fn a_failed_remote_control_write_answers_by_whose_fault_it_is() {
    for (failure, status, code) in [
        (RcFailure::invalid_input("why"), 400, "BAD_REQUEST"),
        (RcFailure::not_observed("why"), 404, "NOT_FOUND"),
        (RcFailure::session_state("why"), 409, "CONFLICT"),
        (RcFailure::upstream("why"), 502, "BAD_GATEWAY"),
    ] {
        let h = TestDoorHarness::start_with("refused-write", 64, |deps| {
            deps.rc = Arc::new(MockRcRuntime {
                interrupt_fails: Some(failure),
                ..MockRcRuntime::new()
            });
        })
        .await;
        let answer = h
            .send_raw(
                Method::POST,
                "/__agent-shim/orpc/rest/rc/interrupt",
                Some(CONTROL_TOKEN),
                Some(Bytes::from(format!(r#"{{"session":"{SESSION_1}"}}"#))),
                &[],
            )
            .await;
        let (got, body) = TestDoorHarness::read_json(answer).await;
        assert_eq!(got.as_u16(), status, "{body}");
        assert_eq!(body["code"], code);
        assert_eq!(body["message"], "why");
        h.close().await;
    }
}

#[tokio::test]
async fn every_remote_control_verb_hands_its_arguments_on_and_names_the_request_it_minted() {
    let h = TestDoorHarness::start("rc-verbs", 64).await;
    let request =
        json!({ "session": SESSION_1, "request": MINTED_REQUEST, "sequenceNums": [44.0] });
    let event = json!({ "session": SESSION_1, "sequenceNums": [44.0] });
    for (procedure, input, verb, arguments, answer) in [
        ("interrupt", json!({}), "interrupt", json!([]), &request),
        (
            "setModel",
            json!({ "model": "opus" }),
            "set_model",
            json!(["opus"]),
            &request,
        ),
        (
            "setPermissionMode",
            json!({ "mode": "plan" }),
            "set_permission_mode",
            json!(["plan"]),
            &request,
        ),
        (
            "endSession",
            json!({ "reason": "done for today" }),
            "end_session",
            json!(["done for today"]),
            &request,
        ),
        (
            "endSession",
            json!({}),
            "end_session",
            json!([null]),
            &request,
        ),
        ("keepAlive", json!({}), "keep_alive", json!([]), &event),
        (
            "getUsage",
            json!({ "skipBehaviors": true }),
            "get_usage",
            json!([true]),
            &request,
        ),
        (
            "getContextUsage",
            json!({ "detail": "summary" }),
            "get_context_usage",
            json!(["summary"]),
            &request,
        ),
        (
            "readFile",
            json!({ "path": "src/index.ts", "maxBytes": 4096, "encoding": "base64" }),
            "read_file",
            json!(["src/index.ts", 4096, "base64"]),
            &request,
        ),
        (
            "fileSuggestions",
            json!({ "query": "src/front" }),
            "file_suggestions",
            json!(["src/front"]),
            &request,
        ),
        (
            "teleport",
            json!({ "marker": "__MARKER__" }),
            "teleport",
            json!(["__MARKER__"]),
            &event,
        ),
        ("mcpStatus", json!({}), "mcp_status", json!([]), &request),
        (
            "mcpReconnect",
            json!({ "serverName": "github" }),
            "mcp_reconnect",
            json!(["github"]),
            &request,
        ),
        (
            "mcpAuthenticate",
            json!({ "serverName": "github", "redirectUri": "https://example.com/cb" }),
            "mcp_authenticate",
            json!(["github", "https://example.com/cb"]),
            &request,
        ),
        (
            "mcpOAuthCallbackUrl",
            json!({ "serverName": "github", "callbackUrl": "https://example.com/cb?code=x" }),
            "mcp_oauth_callback_url",
            json!(["github", "https://example.com/cb?code=x"]),
            &request,
        ),
    ] {
        let mut asked = input;
        asked["session"] = json!(SESSION_1);
        let answered = h
            .client
            .call_rpc(&format!("rc/{procedure}"), Some(&asked))
            .await;
        assert_eq!(answered.expect(procedure), *answer, "{procedure}");
        assert_eq!(
            h.rc.state.lock().expect("lock").commands.pop(),
            Some((verb.to_owned(), SESSION_1.to_owned(), arguments))
        );
    }
    h.close().await;
}

#[tokio::test]
async fn the_goal_compaction_and_turn_verbs_hand_on_their_wait_and_answer_with_the_sessions_report()
{
    let h = TestDoorHarness::start("rc-commands", 64).await;
    for (procedure, input, verb, arguments) in [
        ("goalGet", json!({}), "goal_get", json!([null])),
        (
            "goalSet",
            json!({ "condition": "the build is green", "waitMs": 5000 }),
            "goal_set",
            json!(["the build is green", 5000]),
        ),
        ("goalClear", json!({}), "goal_clear", json!([null])),
        ("compact", json!({}), "compact", json!([null, null])),
        (
            "compactWithInstructions",
            json!({ "instructions": "keep the decisions" }),
            "compact",
            json!(["keep the decisions", null]),
        ),
        (
            "turn",
            json!({ "text": "  carry on  ", "waitMs": 5000 }),
            "turn",
            json!(["  carry on  ", 5000]),
        ),
    ] {
        let mut asked = input;
        asked["session"] = json!(SESSION_1);
        let answer = h
            .client
            .call_rpc(&format!("rc/{procedure}"), Some(&asked))
            .await
            .expect(procedure);
        assert_eq!(answer["session"], SESSION_1, "{procedure}");
        assert!(answer["route"].is_string(), "{procedure}");
        assert_eq!(
            h.rc.state.lock().expect("lock").commands.pop(),
            Some((verb.to_owned(), SESSION_1.to_owned(), arguments))
        );
    }
    let too_long = json!({ "session": SESSION_1, "condition": "x", "waitMs": RC_SESSION_COMMAND_MAX_WAIT_MS + 1 });
    let empty = json!({ "session": SESSION_1, "text": "" });
    for (procedure, input) in [("rc/goalSet", too_long), ("rc/turn", empty)] {
        assert_eq!(
            refusal(&h, procedure, Some(&input)).await.0,
            400,
            "{procedure}"
        );
    }
    let choosing =
        json!({ "session": SESSION_1, "request": "r", "approve": false, "choices": [["lint"]] });
    assert_eq!(refusal(&h, "rc/answer", Some(&choosing)).await.0, 400);
    assert!(h.rc.state.lock().expect("lock").commands.is_empty());
    assert!(h.rc.state.lock().expect("lock").answered.is_empty());
    h.close().await;
}
