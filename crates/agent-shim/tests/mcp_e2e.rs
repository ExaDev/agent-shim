//! Integration and end-to-end tests for `agent_shim::mcp`:
//! stored permission persistence (`0o600`), strict validation & directory watcher,
//! OpenAPI 3.2.0 -> MCP tool projection across all 4 permission grants, live stdio JSON-RPC 2.0
//! server wired to an in-process CA-pinned HTTPS front door (`DoorMcpPorts`), and CLI helpers.
//!
//! All state is strictly isolated under `std::env::temp_dir()`.

use std::collections::{BTreeSet, HashMap};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim::mcp::command::{
    DoorMcpPorts, McpServeFlags, format_mcp_permissions_show, run_mcp_permissions_set,
    run_mcp_permissions_show,
};
use agent_shim::mcp::permissions::{
    McpPermissions, McpPermissionsError, effective_mcp_permissions, read_stored_mcp_permissions,
    watch_mcp_permissions, write_stored_mcp_permissions,
};
use agent_shim::mcp::server::{
    AnnounceToolsChangedFn, BoxMcpFuture, MCP_LATEST_PROTOCOL_VERSION, McpServerIdentity,
    McpServerPorts, ServeMcpOptions, serve_mcp_io,
};
use agent_shim::mcp::tools::{McpToolSpec, REMOTE_CONTROL_TAG, tools_from_openapi_document};
use agent_shim_core::agents::live_tasks::LiveTask;
use agent_shim_core::agents::read::{SessionAgentTree, SessionSummary};
use agent_shim_core::agents::sessions::SessionView;
use agent_shim_core::check_report::{AmbientCredentialGuardResult, CheckReport, CredentialReport};
use agent_shim_core::doctor::report::DoctorReport;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::decide::EntryFacts;
use agent_shim_core::resolve::pipeline::{ResolveDecisionsInput, resolve_decisions};
use agent_shim_core::resolve::walk::CascadeInput;
use agent_shim_door::control_api::{
    AgentTreeSessionItem, BoxFuture, DoorApiDeps, NoopDoorKeychainPort, RcAnswerDecision,
    RcCommandResult, RcControlDeps, RcFailure, RcLifecycleResult, RcReadFileOptions, RcRuntimePort,
    RcSessionCommandOptions, RcTitleResult, RcWriteResult, create_door_api_surface,
    create_rc_control_surface,
};
use agent_shim_door::door_client::DoorClient;
use agent_shim_door::events::{
    DoorEventHub, RcEventFanout, RcSessionEventLog, RcSessionTransition, rc_fanout_on_door_hub,
};
use agent_shim_door::headroom_routing::RealHeadroomSocketTrust;
use agent_shim_door::listeners::build_frontdoor_http_handler;
use agent_shim_door::openapi::build_openapi_document;
use agent_shim_door::state::{
    FRONT_DOOR_PROTOCOL, FrontDoorState, RealDoorFs, write_front_door_state,
};
use agent_shim_net::http_client::{ListenSource, full_body};
use agent_shim_net::http_server::{HttpServerHandle, HttpServerHandler, start_http_server};
use agent_shim_net::x509::{generate_ca, mint_leaf, now_unix_secs};
use http::{Response, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const CONTROL_TOKEN: &str = "mcp-e2e-frontdoor-control-token";
const GENERATION: &str = "gen_mcp_e2e_1";
const SESSION_1: &str = "cse_mcp_e2e_session_1";

/// What a session waiting on a person asks.
fn questions() -> Value {
    json!([{ "question": "Which database?", "header": "Database", "multiSelect": false, "options": [{ "label": "Postgres", "description": "relational" }, { "label": "SQLite" }] }])
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "agent-shim-mcp-e2e-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn paths(&self) -> LayoutPaths {
        LayoutPaths::build(&self.path.to_string_lossy())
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
    goals_set: Vec<(String, String)>,
    answered: Vec<(String, String, RcAnswerDecision)>,
    commands: Vec<(String, String)>,
}

struct MockRcRuntime {
    now: f64,
    state: Mutex<MockRcState>,
}

impl MockRcRuntime {
    fn new() -> Self {
        Self {
            now: 1_776_000_000_000.0,
            state: Mutex::new(MockRcState::default()),
        }
    }
}

impl RcRuntimePort for MockRcRuntime {
    fn list(&self) -> Vec<Value> {
        vec![json!({
            "id": SESSION_1,
            "createdAt": self.now - 10_000.0,
            "lastSeenAt": self.now,
        })]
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
            "pending": [],
            "identity": "alpha",
            "model": "claude-sonnet-4-6",
            "cwd": "/tmp/work",
        })]
    }

    fn pending_of(&self, session_id: Option<&str>) -> Vec<Value> {
        let held = json!({ "sessionId": SESSION_1, "requestId": "req_listed", "type": "can_use_tool", "summary": "AskUserQuestion", "observedAt": 1, "questions": questions() });
        let asked_for = session_id.is_none_or(|id| id == SESSION_1);
        asked_for.then_some(held).into_iter().collect()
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
            self.state
                .lock()
                .expect("lock")
                .commands
                .push(("interrupt".to_owned(), session_id.to_owned()));
            RcWriteResult::Ok {
                sequence_nums: vec![44.0],
                request_id: None,
            }
        })
    }

    fn set_model<'a>(
        &'a self,
        session_id: &'a str,
        model: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            self.state
                .lock()
                .expect("lock")
                .commands
                .push(("set_model".to_owned(), format!("{session_id}:{model}")));
            RcWriteResult::Ok {
                sequence_nums: vec![45.0],
                request_id: None,
            }
        })
    }

    fn set_permission_mode<'a>(
        &'a self,
        session_id: &'a str,
        mode: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            self.state.lock().expect("lock").commands.push((
                "set_permission_mode".to_owned(),
                format!("{session_id}:{mode}"),
            ));
            RcWriteResult::Ok {
                sequence_nums: vec![46.0],
                request_id: None,
            }
        })
    }

    fn end_session<'a>(
        &'a self,
        session_id: &'a str,
        reason: Option<&'a str>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            self.state.lock().expect("lock").commands.push((
                "end_session".to_owned(),
                format!("{session_id}:{}", reason.unwrap_or("none")),
            ));
            RcWriteResult::Ok {
                sequence_nums: vec![47.0],
                request_id: None,
            }
        })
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
        _session_id: &'a str,
        _skip_behaviors: Option<bool>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![48.0],
                request_id: None,
            }
        })
    }

    fn get_context_usage<'a>(
        &'a self,
        _session_id: &'a str,
        _detail: Option<&'a str>,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![49.0],
                request_id: None,
            }
        })
    }

    fn read_file<'a>(
        &'a self,
        _session_id: &'a str,
        _path: &'a str,
        _options: RcReadFileOptions,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![50.0],
                request_id: None,
            }
        })
    }

    fn file_suggestions<'a>(
        &'a self,
        _session_id: &'a str,
        _query: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![51.0],
                request_id: None,
            }
        })
    }

    fn keep_alive<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![52.0],
                request_id: None,
            }
        })
    }

    fn mcp_status<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![53.0],
                request_id: None,
            }
        })
    }

    fn mcp_reconnect<'a>(
        &'a self,
        _session_id: &'a str,
        _server_name: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![54.0],
                request_id: None,
            }
        })
    }

    fn mcp_authenticate<'a>(
        &'a self,
        _session_id: &'a str,
        _server_name: &'a str,
        _redirect_uri: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![55.0],
                request_id: None,
            }
        })
    }

    fn mcp_oauth_callback_url<'a>(
        &'a self,
        _session_id: &'a str,
        _server_name: &'a str,
        _callback_url: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![56.0],
                request_id: None,
            }
        })
    }

    fn teleport<'a>(
        &'a self,
        _session_id: &'a str,
        _marker: &'a str,
    ) -> BoxFuture<'a, RcWriteResult> {
        Box::pin(async move {
            RcWriteResult::Ok {
                sequence_nums: vec![57.0],
                request_id: None,
            }
        })
    }

    fn goal_get<'a>(
        &'a self,
        _session_id: &'a str,
        _options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move {
            RcCommandResult::Ok(json!({
                "status": "none",
                "route": "self-hosted",
            }))
        })
    }

    fn goal_set<'a>(
        &'a self,
        session_id: &'a str,
        condition: &'a str,
        _options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move {
            self.state
                .lock()
                .expect("lock")
                .goals_set
                .push((session_id.to_owned(), condition.to_owned()));
            RcCommandResult::Ok(json!({
                "route": "self-hosted",
                "condition": condition,
                "superseded": Value::Null,
            }))
        })
    }

    fn goal_clear<'a>(
        &'a self,
        _session_id: &'a str,
        _options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move {
            RcCommandResult::Ok(json!({
                "status": "cleared",
                "route": "self-hosted",
            }))
        })
    }

    fn compact<'a>(
        &'a self,
        _session_id: &'a str,
        _instructions: Option<&'a str>,
        _options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move {
            RcCommandResult::Ok(json!({
                "status": "compacted",
                "route": "self-hosted",
            }))
        })
    }

    fn turn<'a>(
        &'a self,
        _session_id: &'a str,
        _text: &'a str,
        _options: RcSessionCommandOptions,
    ) -> BoxFuture<'a, RcCommandResult> {
        Box::pin(async move {
            RcCommandResult::Ok(json!({
                "status": "completed",
                "turn": "done",
                "route": "self-hosted",
            }))
        })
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

    fn live_rate_limits(&self, _session_id: Option<&str>) -> Vec<Value> {
        Vec::new()
    }

    fn latest_rate_limit(&self) -> Option<Value> {
        None
    }

    fn live_tasks(&self) -> Vec<LiveTask> {
        Vec::new()
    }
}

struct TestHttpsDoor {
    _temp: TempDir,
    paths: LayoutPaths,
    port: u16,
    server: HttpServerHandle,
    rc: Arc<MockRcRuntime>,
    session_events: RcSessionEventLog,
}

impl TestHttpsDoor {
    async fn start(label: &str) -> Self {
        let temp = TempDir::new(label);
        let paths = temp.paths();
        let now = now_unix_secs();
        let ca = generate_ca(now).expect("generate CA");
        let leaf = mint_leaf(&ca, &["127.0.0.1", "localhost"], now).expect("mint leaf");
        let events = DoorEventHub::new();
        let fanout = rc_fanout_on_door_hub(&RcEventFanout::new(), &events);
        let session_events =
            RcSessionEventLog::new(GENERATION.to_owned(), 32).expect("session log");
        let rc = Arc::new(MockRcRuntime::new());

        let deps = Arc::new(DoorApiDeps {
            version: "19.0.0".to_owned(),
            expected_token: CONTROL_TOKEN.to_owned(),
            paths: paths.clone(),
            fs: Arc::new(RealDoorFs),
            door_pid: std::process::id(),
            now_ms: Arc::new(|| 1_776_000_000_000.0),
            is_running: Arc::new(|_| false),
            socket_trust: Arc::new(RealHeadroomSocketTrust),
            keychain: Arc::new(NoopDoorKeychainPort),
            rc: rc.clone(),
            fanout,
            session_events: session_events.clone(),
            events,
            restart_door: Arc::new(|| {}),
            refresh_catalogues: Arc::new(|| {}),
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
                    .expect("resolve");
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
                Ok(json!({ "signIn": { "state": "none" }, "codexProviders": [] }))
            }),
            codex_logout: Arc::new(|| {
                Box::pin(async { json!({ "hadGrant": false, "revoked": false }) })
            }),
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
                        "routing": { "frontDoor": true, "headroom": false },
                        "environment": [],
                        "warnings": []
                    }))
                })
            }),
            model_targets: None,
            home: String::new(),
            pool_pick: Arc::new(|_pool, _dir| Ok(None)),
            session_list: Arc::new(|_id, _all| {
                Ok(vec![AgentTreeSessionItem {
                    summary: SessionSummary {
                        project: "proj".to_owned(),
                        session_id: "sess-1".to_owned(),
                        superseded: false,
                        entry: "run".to_owned(),
                        agent_count: 1,
                        workflow_run_count: 0,
                        updated_at: None,
                        identities: vec!["alpha".to_owned()],
                    },
                    identities: vec!["alpha".to_owned()],
                }])
            }),
            session_show: Arc::new(|_session, _id| {
                Ok(SessionView {
                    identities: vec!["alpha".to_owned()],
                    tree: SessionAgentTree {
                        project: "proj".to_owned(),
                        session_id: "sess-1".to_owned(),
                        superseded: false,
                        agents: Vec::new(),
                        tasks: Vec::new(),
                        workflow_runs: Vec::new(),
                        problems: Vec::new(),
                    },
                })
            }),
            usage_snapshots_override: None,
            frontdoor_status_override: None,
        });

        let rc_deps = Arc::new(RcControlDeps {
            expected_token: CONTROL_TOKEN.to_owned(),
            rc: rc.clone(),
        });

        let fallback: HttpServerHandler = Arc::new(move |_req, _peer, _cancel| {
            Box::pin(async {
                Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(full_body("not found"))
                    .expect("response")
            })
        });

        let surfaces = vec![
            create_door_api_surface(deps),
            create_rc_control_surface(rc_deps),
        ];
        let handler = build_frontdoor_http_handler(surfaces, fallback);
        let server = start_http_server(ListenSource::PreferredPort(None), Some(&leaf), handler)
            .await
            .expect("start loopback HTTPS door");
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
        write_front_door_state(&RealDoorFs, Path::new(&paths.frontdoor_state_file), &state)
            .expect("write frontdoor state");
        let ca_path = Path::new(&paths.frontdoor_ca_cert_file);
        if let Some(p) = ca_path.parent() {
            std::fs::create_dir_all(p).expect("create ca dir");
        }
        std::fs::write(ca_path, &ca.cert_pem).expect("write CA");
        std::fs::write(&paths.frontdoor_control_token_file, CONTROL_TOKEN).expect("write token");

        Self {
            _temp: temp,
            paths,
            port,
            server,
            rc,
            session_events,
        }
    }
}

#[test]
fn stored_permissions_persistence_validation_effective_union_and_watcher() {
    let dir = TempDir::new("perms");
    let paths = dir.paths();

    assert_eq!(
        read_stored_mcp_permissions(&paths).expect("missing returns NONE"),
        McpPermissions::NONE
    );

    let custom = McpPermissions {
        writes: true,
        remote_control: false,
        history: true,
        directives: false,
    };
    write_stored_mcp_permissions(&paths, &custom).expect("write permissions");
    assert_eq!(
        read_stored_mcp_permissions(&paths).expect("read back"),
        custom
    );

    #[cfg(unix)]
    {
        let meta = std::fs::metadata(&paths.mcp_permissions_file).expect("stat file");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    // Legacy files omit `history` and `directives` and must default both to false.
    std::fs::write(
        &paths.mcp_permissions_file,
        "{\"writes\":true,\"remoteControl\":false}\n",
    )
    .expect("write legacy JSON");
    assert_eq!(
        read_stored_mcp_permissions(&paths).expect("read legacy"),
        McpPermissions {
            writes: true,
            remote_control: false,
            history: false,
            directives: false,
        }
    );

    // Corrupt JSON raises NotJson rather than falling back silently.
    std::fs::write(&paths.mcp_permissions_file, "{not-valid-json").expect("write corrupt");
    assert!(matches!(
        read_stored_mcp_permissions(&paths),
        Err(McpPermissionsError::NotJson { .. })
    ));

    // A setting a newer release wrote is ignored when read and put back when the file is written.
    std::fs::write(
        &paths.mcp_permissions_file,
        "{\"writes\":true,\"remoteControl\":false,\"extra\":1}\n",
    )
    .expect("write unknown key");
    assert_eq!(
        read_stored_mcp_permissions(&paths).expect("read with an unknown key"),
        McpPermissions {
            writes: true,
            remote_control: false,
            history: false,
            directives: false,
        }
    );
    write_stored_mcp_permissions(&paths, &custom).expect("write over an unknown key");
    assert!(
        std::fs::read_to_string(&paths.mcp_permissions_file)
            .expect("read file")
            .contains("\"extra\": 1")
    );

    // An invalid type raises Validation.
    std::fs::write(
        &paths.mcp_permissions_file,
        "{\"writes\":\"yes\",\"remoteControl\":false}\n",
    )
    .expect("write bad field type");
    assert!(matches!(
        read_stored_mcp_permissions(&paths),
        Err(McpPermissionsError::Validation { .. })
    ));

    // Startup flags act as a floor and stored file raises grants via OR.
    assert_eq!(
        effective_mcp_permissions(
            McpPermissions {
                writes: true,
                remote_control: false,
                history: false,
                directives: true,
            },
            McpPermissions {
                writes: false,
                remote_control: true,
                history: true,
                directives: false,
            }
        ),
        McpPermissions {
            writes: true,
            remote_control: true,
            history: true,
            directives: true,
        }
    );

    // Directory watcher fires on permission rewrites and stops once closed.
    let _ = std::fs::remove_file(&paths.mcp_permissions_file);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = Arc::clone(&hits);
    let stop = watch_mcp_permissions(
        &paths,
        Arc::new(move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        }),
    );

    std::thread::sleep(Duration::from_millis(80));
    write_stored_mcp_permissions(&paths, &custom).expect("trigger watcher");

    let mut observed = false;
    for _ in 0..40 {
        if hits.load(Ordering::SeqCst) > 0 {
            observed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        observed,
        "watcher should observe mcp-permissions.json write"
    );

    stop();
    let count_after_stop = hits.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(80));
    write_stored_mcp_permissions(&paths, &McpPermissions::NONE).expect("write after stop");
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(hits.load(Ordering::SeqCst), count_after_stop);
}

#[test]
fn openapi_projection_filters_gates_and_validates_synthetic_and_live_specs() {
    let synthetic = json!({
        "openapi": "3.2.0",
        "paths": {
            "/status": {
                "get": {
                    "operationId": "door.status",
                    "summary": "Read door status",
                    "parameters": [
                        {
                            "in": "query",
                            "name": "verbose",
                            "required": false,
                            "description": "Include extra details",
                            "schema": { "type": "boolean" }
                        },
                        {
                            "in": "path",
                            "name": "ignoredPathParam",
                            "required": true,
                            "schema": { "type": "string" }
                        }
                    ],
                    "responses": { "200": { "description": "ok" } }
                }
            },
            "/resolve": {
                "post": {
                    "operationId": "launch.resolve",
                    "summary": "Resolve launch",
                    "x-agent-shim-read-only": true,
                    "requestBody": {
                        "content": {
                            "application/json": {
                                "schema": {
                                    "properties": { "path": { "type": "string" } },
                                    "required": ["path"]
                                }
                            }
                        }
                    },
                    "responses": { "200": { "description": "ok" } }
                }
            },
            "/write": {
                "post": {
                    "operationId": "config.set",
                    "description": "Mutate config",
                    "requestBody": {
                        "content": {
                            "application/json": {
                                "schema": { "properties": { "key": { "type": "string" } } }
                            }
                        }
                    },
                    "responses": { "200": { "description": "ok" } }
                }
            },
            "/stream": {
                "get": {
                    "operationId": "events.stream",
                    "summary": "SSE stream",
                    "responses": {
                        "200": {
                            "content": {
                                "text/event-stream": { "schema": { "type": "string" } }
                            }
                        }
                    }
                }
            }
        }
    });

    let read_only_tools =
        tools_from_openapi_document(&synthetic, McpPermissions::NONE).expect("synthetic NONE");
    let names: BTreeSet<&str> = read_only_tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, BTreeSet::from(["door_status", "launch_resolve"]));

    let status_tool = read_only_tools
        .iter()
        .find(|t| t.name == "door_status")
        .expect("door_status");
    assert_eq!(status_tool.procedure, vec!["door", "status"]);
    assert!(status_tool.read_only);
    assert_eq!(
        status_tool.input_schema,
        json!({
            "type": "object",
            "properties": {
                "verbose": {
                    "type": "boolean",
                    "description": "Include extra details"
                }
            },
            "additionalProperties": false
        })
    );

    let resolve_tool = read_only_tools
        .iter()
        .find(|t| t.name == "launch_resolve")
        .expect("launch_resolve");
    assert!(resolve_tool.read_only);
    assert_eq!(
        resolve_tool.input_schema.get("type"),
        Some(&json!("object"))
    );

    let write_tools = tools_from_openapi_document(
        &synthetic,
        McpPermissions {
            writes: true,
            ..McpPermissions::NONE
        },
    )
    .expect("synthetic writes");
    assert!(write_tools.iter().any(|t| t.name == "config_set"));

    // Collision detection (`a.b` vs `a_b`).
    let colliding = json!({
        "paths": {
            "/a": { "get": { "operationId": "a.b" } },
            "/b": { "get": { "operationId": "a_b" } }
        }
    });
    let dup_err =
        tools_from_openapi_document(&colliding, McpPermissions::NONE).expect_err("collision");
    assert!(dup_err.contains("a_b"));

    // Malformed OpenAPI docs fail loudly.
    assert!(tools_from_openapi_document(&json!(null), McpPermissions::NONE).is_err());
    assert!(tools_from_openapi_document(&json!({}), McpPermissions::NONE).is_err());
    assert!(
        tools_from_openapi_document(
            &json!({ "paths": { "/x": { "get": {} } } }),
            McpPermissions::NONE
        )
        .is_err()
    );

    // Live OpenAPI 3.2.0 door document checks across all 4 permission grants.
    let live_doc = build_openapi_document("19.0.0");

    let live_none =
        tools_from_openapi_document(&live_doc, McpPermissions::NONE).expect("live NONE");
    let none_names: BTreeSet<&str> = live_none.iter().map(|t| t.name.as_str()).collect();
    assert!(none_names.contains("frontdoor_status"));
    assert!(none_names.contains("launch_resolve"));
    assert!(!none_names.contains("config_identity_add"));
    assert!(!none_names.contains("frontdoor_restart"));
    assert!(!none_names.contains("rc_send"));
    assert!(!none_names.contains("agentTrees_list"));
    assert!(!none_names.contains("rc_goalSet"));
    assert!(!none_names.contains("events_subscribe"));
    assert!(!none_names.contains("rcSessions_eventsStream"));

    let live_writes = tools_from_openapi_document(
        &live_doc,
        McpPermissions {
            writes: true,
            ..McpPermissions::NONE
        },
    )
    .expect("live writes");
    assert!(live_writes.iter().any(|t| t.name == "config_identity_add"));
    assert!(live_writes.iter().any(|t| t.name == "frontdoor_restart"));
    assert!(!live_writes.iter().any(|t| t.name == "rc_send"));

    let live_history = tools_from_openapi_document(
        &live_doc,
        McpPermissions {
            history: true,
            ..McpPermissions::NONE
        },
    )
    .expect("live history");
    assert!(live_history.iter().any(|t| t.name == "agentTrees_list"));
    assert!(live_history.iter().any(|t| t.name == "agentTrees_show"));

    // `directives` alone NEVER exposes directives without `remote_control`.
    let directives_only = tools_from_openapi_document(
        &live_doc,
        McpPermissions {
            directives: true,
            ..McpPermissions::NONE
        },
    )
    .expect("directives without remote_control");
    assert!(!directives_only.iter().any(|t| t.name == "rc_goalSet"));
    assert!(!directives_only.iter().any(|t| t.name == "rc_turn"));
    assert!(
        !directives_only
            .iter()
            .any(|t| t.name == "rc_compactWithInstructions")
    );

    // `remote_control` without `directives` exposes `rc_send`/`rc_answer` but NOT directives.
    let rc_only = tools_from_openapi_document(
        &live_doc,
        McpPermissions {
            remote_control: true,
            ..McpPermissions::NONE
        },
    )
    .expect("rc only");
    assert!(
        rc_only
            .iter()
            .any(|t| t.name == "rc_send" && t.tag.as_deref() == Some(REMOTE_CONTROL_TAG))
    );
    assert!(!rc_only.iter().any(|t| t.name == "rc_goalSet"));

    // `remote_control && directives` unlocks all directive tools cleanly.
    let rc_and_directives = tools_from_openapi_document(
        &live_doc,
        McpPermissions {
            remote_control: true,
            directives: true,
            ..McpPermissions::NONE
        },
    )
    .expect("rc + directives");
    let all_dir: BTreeSet<&str> = rc_and_directives.iter().map(|t| t.name.as_str()).collect();
    for expected in [
        "rc_goalGet",
        "rc_goalSet",
        "rc_goalClear",
        "rc_compact",
        "rc_compactWithInstructions",
        "rc_turn",
    ] {
        assert!(all_dir.contains(expected), "missing {expected}");
    }
    assert!(!all_dir.contains("events_subscribe"));
}

async fn send_rpc(writer: &mut tokio::io::DuplexStream, payload: Value) {
    let mut line = payload.to_string();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.expect("write rpc");
    writer.flush().await.expect("flush rpc");
}

async fn next_rpc_message(reader: &mut BufReader<tokio::io::DuplexStream>) -> Option<Value> {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for MCP server message")
        .expect("read MCP line");
    if n == 0 {
        return None;
    }
    Some(serde_json::from_str(line.trim_end()).expect("valid JSON-RPC line"))
}

#[tokio::test]
async fn live_stdio_mcp_server_talks_to_https_door_respects_dynamic_permissions_and_cleans_up() {
    let door = TestHttpsDoor::start("live-stdio").await;
    let paths_for_perms = door.paths.clone();
    let floor = McpPermissions::from(McpServeFlags::default());

    let ports: Arc<dyn McpServerPorts> = Arc::new(DoorMcpPorts::new(
        door.paths.clone(),
        Arc::new(move || {
            let stored =
                read_stored_mcp_permissions(&paths_for_perms).map_err(|e| e.to_string())?;
            Ok(effective_mcp_permissions(floor, stored))
        }),
    ));

    let announce_slot: Arc<Mutex<Option<AnnounceToolsChangedFn>>> = Arc::new(Mutex::new(None));
    let announce_slot_hook = Arc::clone(&announce_slot);
    let cleanup_called = Arc::new(AtomicBool::new(false));
    let cleanup_flag_hook = Arc::clone(&cleanup_called);

    let (client_in_w, server_in_r) = tokio::io::duplex(64 * 1024);
    let (server_out_w, client_out_r) = tokio::io::duplex(64 * 1024);

    let server_task = tokio::spawn(serve_mcp_io(
        McpServerIdentity {
            name: "agent-shim".to_owned(),
            version: "19.0.0".to_owned(),
        },
        ports,
        server_in_r,
        server_out_w,
        ServeMcpOptions {
            while_connected: Some(Box::new(move |announce| {
                *announce_slot_hook.lock().expect("lock") = Some(announce);
                Box::new(move || {
                    cleanup_flag_hook.store(true, Ordering::SeqCst);
                })
            })),
        },
    ));

    let mut client_w = client_in_w;
    let mut client_r = BufReader::new(client_out_r);

    // 1. initialize handshake & protocol version negotiation.
    send_rpc(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }
        }),
    )
    .await;
    let init_resp = next_rpc_message(&mut client_r).await.expect("init reply");
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        init_resp["result"]["capabilities"]["tools"]["listChanged"],
        true
    );
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "agent-shim");

    // Unknown future protocol version falls back to MCP_LATEST_PROTOCOL_VERSION.
    send_rpc(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "protocolVersion": "2099-01-01",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }
        }),
    )
    .await;
    let fallback_init = next_rpc_message(&mut client_r)
        .await
        .expect("init fallback");
    assert_eq!(
        fallback_init["result"]["protocolVersion"],
        MCP_LATEST_PROTOCOL_VERSION
    );

    // 2. Notification produces no reply; concurrent `ping` + `tools/list` both answer.
    send_rpc(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    send_rpc(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
    )
    .await;
    send_rpc(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }),
    )
    .await;

    let mut replies = Vec::new();
    replies.push(next_rpc_message(&mut client_r).await.expect("reply a"));
    replies.push(next_rpc_message(&mut client_r).await.expect("reply b"));
    let ping_reply = replies.iter().find(|r| r["id"] == 3).expect("ping reply");
    assert_eq!(ping_reply["result"], json!({}));
    let list_reply = replies.iter().find(|r| r["id"] == 4).expect("list reply");
    let initial_tool_names: BTreeSet<&str> = list_reply["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(initial_tool_names.contains("frontdoor_status"));
    assert!(!initial_tool_names.contains("rc_send"));
    assert!(!initial_tool_names.contains("rc_goalSet"));

    // 3. Call read-only frontdoor_status over real HTTPS door.
    send_rpc(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "frontdoor_status", "arguments": {} }
        }),
    )
    .await;
    let status_reply = next_rpc_message(&mut client_r).await.expect("status reply");
    assert_ne!(status_reply["result"]["isError"], json!(true));
    let status_text = status_reply["result"]["content"][0]["text"]
        .as_str()
        .expect("status text");
    let parsed_status: Value = serde_json::from_str(status_text).expect("json text");
    assert_eq!(parsed_status["state"]["port"], door.port);

    // 4. Unpermitted / unknown / failing door calls yield `{ isError: true }` tool results.
    send_rpc(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "rc_send", "arguments": { "session": SESSION_1, "text": "blocked" } }
        }),
    )
    .await;
    let blocked_reply = next_rpc_message(&mut client_r).await.expect("blocked");
    assert_eq!(blocked_reply["result"]["isError"], json!(true));
    assert!(
        blocked_reply["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("rc_send"))
    );

    send_rpc(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "usage_effectiveWindow", "arguments": { "identity": "missing-id" } }
        }),
    )
    .await;
    let err_call = next_rpc_message(&mut client_r)
        .await
        .expect("missing identity");
    assert_eq!(err_call["result"]["isError"], json!(true));
    assert!(
        err_call["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("NOT_FOUND") || s.contains("missing-id"))
    );

    // Unknown JSON-RPC method still yields JSON-RPC error `-32601`.
    send_rpc(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": 8, "method": "no/such/method" }),
    )
    .await;
    let meth_err = next_rpc_message(&mut client_r)
        .await
        .expect("method not found");
    assert_eq!(meth_err["error"]["code"], -32_601);

    // 5. Grant `remoteControl + directives` live without restarting server, trigger `list_changed`.
    write_stored_mcp_permissions(
        &door.paths,
        &McpPermissions {
            writes: false,
            remote_control: true,
            history: false,
            directives: true,
        },
    )
    .expect("grant rc + directives");

    let announce_fn = announce_slot
        .lock()
        .expect("lock")
        .as_ref()
        .expect("while_connected registered announce callback")
        .clone();
    announce_fn();

    let notif = next_rpc_message(&mut client_r)
        .await
        .expect("list_changed notif");
    assert_eq!(notif["method"], "notifications/tools/list_changed");

    send_rpc(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/list" }),
    )
    .await;
    let updated_list = next_rpc_message(&mut client_r)
        .await
        .expect("updated tools");
    let updated_names: BTreeSet<&str> = updated_list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(updated_names.contains("rc_send"));
    assert!(updated_names.contains("rc_goalSet"));

    // 6. Invoke newly permitted rc_send and rc_goalSet over the HTTPS door.
    send_rpc(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "rc_send",
                "arguments": { "session": SESSION_1, "text": "hello mcp" }
            }
        }),
    )
    .await;
    let send_ok = next_rpc_message(&mut client_r).await.expect("rc_send ok");
    assert_ne!(send_ok["result"]["isError"], json!(true));

    send_rpc(
        &mut client_w,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "rc_goalSet",
                "arguments": { "session": SESSION_1, "condition": "green build" }
            }
        }),
    )
    .await;
    let goal_ok = next_rpc_message(&mut client_r)
        .await
        .expect("rc_goalSet ok");
    assert_ne!(goal_ok["result"]["isError"], json!(true));

    {
        let state = door.rc.state.lock().expect("lock");
        assert_eq!(
            state.injected,
            vec![(SESSION_1.to_owned(), "hello mcp".to_owned())]
        );
        assert_eq!(
            state.goals_set,
            vec![(SESSION_1.to_owned(), "green build".to_owned())]
        );
    }

    // 7. A page of the sessions' transitions, a pending question, and its answer.
    door.session_events
        .append(RcSessionTransition::SessionAppeared {
            session: SESSION_1.to_owned(),
            at: 1.0,
        });
    let answer = |choices: Value| json!({ "session": SESSION_1, "request": "req_q", "approve": true, "choices": choices });
    let chosen = json!([["SQLite"], [1, { "text": "fmt" }]]);
    for (id, name, arguments) in [
        (12, "rcSessions_eventsPage", json!({ "limit": 1 })),
        (13, "rc_pending", json!({ "session": SESSION_1 })),
        (14, "rc_answer", answer(chosen.clone())),
        (15, "rc_answer", answer(json!([[{ "text": "  " }]]))),
    ] {
        let params = json!({ "name": name, "arguments": arguments });
        let call = json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
        send_rpc(&mut client_w, call).await;
        let reply = next_rpc_message(&mut client_r).await.expect("a reply");
        let text = reply["result"]["content"][0]["text"].as_str();
        let text = text.expect("a text");
        let refused = reply["result"]["isError"] == json!(true);
        assert_eq!(refused, id == 15, "{text}");
        if refused {
            continue;
        }
        let said: Value = serde_json::from_str(text).expect("json");
        match name {
            "rcSessions_eventsPage" => {
                assert_eq!(said["status"], "ok");
                assert_eq!(said["events"][0]["kind"], "session-appeared");
                assert_eq!(said["events"][0]["session"], SESSION_1);
                assert_eq!(said["events"][0]["sequence"], 1);
            }
            "rc_pending" => {
                assert_eq!(said["pending"][0]["requestId"], "req_listed");
                assert_eq!(said["pending"][0]["questions"], questions());
            }
            _ => {}
        }
    }
    let answer_tool = updated_list["result"]["tools"].as_array().expect("tools");
    let answer_tool = answer_tool.iter().find(|tool| tool["name"] == "rc_answer");
    let schema = &answer_tool.expect("the tool")["inputSchema"];
    assert!(schema["properties"].get("choices").is_some());
    let decision = RcAnswerDecision {
        approve: true,
        message: None,
        choices: Some(chosen),
    };
    let answered = (SESSION_1.to_owned(), "req_q".to_owned(), decision);
    assert_eq!(door.rc.state.lock().expect("lock").answered, [answered]);

    // 8. Closing stdin causes clean exit and invokes `while_connected` cleanup.
    client_w.shutdown().await.expect("close client stdin");
    assert!(next_rpc_message(&mut client_r).await.is_none());
    server_task
        .await
        .expect("server join")
        .expect("server clean exit");
    assert!(cleanup_called.load(Ordering::SeqCst));

    door.server.close().await;
}

/// A listener that took the door's port cannot answer as the door.
#[tokio::test]
async fn a_client_refuses_a_listener_whose_certificate_another_ca_signed() {
    let door = TestHttpsDoor::start("other-ca").await;
    let ca = std::fs::read_to_string(&door.paths.frontdoor_ca_cert_file).expect("the CA");
    let other = generate_ca(now_unix_secs()).expect("another CA").cert_pem;
    let client = |ca: String| DoorClient::new(door.port, ca, CONTROL_TOKEN.to_owned());
    client(ca).fetch_openapi().await.expect("the door answers");
    client(other).fetch_openapi().await.expect_err("a refusal");
    door.server.close().await;
}

#[test]
fn mcp_permissions_cli_helpers_format_toggle_and_reject_unknown_names() {
    let dir = TempDir::new("cli-helpers");
    let paths = dir.paths();

    assert_eq!(
        format_mcp_permissions_show(McpPermissions::NONE),
        "writes: not allowed\nremote-control: not allowed\nhistory: not allowed\nremote-control-directives: not allowed"
    );

    assert_eq!(
        run_mcp_permissions_show(&paths, false).expect("show text"),
        "writes: not allowed\nremote-control: not allowed\nhistory: not allowed\nremote-control-directives: not allowed"
    );

    assert_eq!(
        run_mcp_permissions_set(&paths, "remote-control", true).expect("allow remote-control"),
        "remote-control: allowed"
    );
    assert_eq!(
        run_mcp_permissions_set(&paths, "remote-control-directives", true)
            .expect("allow directives"),
        "remote-control-directives: allowed"
    );
    assert_eq!(
        run_mcp_permissions_set(&paths, "history", true).expect("allow history"),
        "history: allowed"
    );
    assert_eq!(
        run_mcp_permissions_set(&paths, "writes", true).expect("allow writes"),
        "writes: allowed"
    );
    assert_eq!(
        run_mcp_permissions_set(&paths, "writes", false).expect("deny writes"),
        "writes: not allowed"
    );

    let json_text = run_mcp_permissions_show(&paths, true).expect("show json");
    let parsed: Value = serde_json::from_str(&json_text).expect("valid json");
    assert_eq!(
        parsed,
        json!({
            "writes": false,
            "remoteControl": true,
            "history": true,
            "directives": true,
        })
    );

    let err = run_mcp_permissions_set(&paths, "bogus", true).expect_err("unknown perm");
    assert_eq!(
        err,
        "unknown permission \"bogus\": expected writes, remote-control, remote-control-directives or history"
    );
}

/// A door that answers nothing until it is told to.
struct HeldDoor {
    release: Arc<tokio::sync::Notify>,
    answered: Arc<AtomicBool>,
}

impl McpServerPorts for HeldDoor {
    fn list_tools(&self) -> BoxMcpFuture<'_, Result<Vec<McpToolSpec>, String>> {
        Box::pin(async move {
            self.release.notified().await;
            self.answered.store(true, Ordering::SeqCst);
            Ok(Vec::new())
        })
    }

    fn call_procedure(
        &self,
        _procedure: Vec<String>,
        _input: Value,
    ) -> BoxMcpFuture<'_, Result<Value, String>> {
        Box::pin(async { Err("not called".to_owned()) })
    }
}

#[tokio::test]
async fn the_end_of_input_drops_the_reply_still_waiting_on_the_door_but_lets_the_call_finish() {
    let release = Arc::new(tokio::sync::Notify::new());
    let answered = Arc::new(AtomicBool::new(false));
    let ports: Arc<dyn McpServerPorts> = Arc::new(HeldDoor {
        release: Arc::clone(&release),
        answered: Arc::clone(&answered),
    });
    let (mut client_w, server_in_r) = tokio::io::duplex(64 * 1024);
    let (server_out_w, client_out_r) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(serve_mcp_io(
        McpServerIdentity {
            name: "agent-shim".to_owned(),
            version: "19.0.0".to_owned(),
        },
        ports,
        server_in_r,
        server_out_w,
        ServeMcpOptions {
            while_connected: None,
        },
    ));

    send_rpc(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    send_rpc(
        &mut client_w,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
    )
    .await;
    drop(client_w);

    let mut client_r = BufReader::new(client_out_r);
    let ping = next_rpc_message(&mut client_r).await.expect("ping reply");
    assert_eq!(ping["id"], 2);
    assert_eq!(next_rpc_message(&mut client_r).await, None);
    assert!(!answered.load(Ordering::SeqCst));

    release.notify_one();
    server_task.await.expect("join").expect("serve");
    assert!(answered.load(Ordering::SeqCst));
}

#[tokio::test]
async fn lines_that_arrive_together_are_answered_in_the_order_the_sdk_answers_them() {
    let ports: Arc<dyn McpServerPorts> = Arc::new(HeldDoor {
        release: Arc::new(tokio::sync::Notify::new()),
        answered: Arc::new(AtomicBool::new(false)),
    });
    let (mut client_w, server_in_r) = tokio::io::duplex(64 * 1024);
    let (server_out_w, client_out_r) = tokio::io::duplex(64 * 1024);
    let burst = [
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"cursor":1}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"nothing"}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#,
    ];
    client_w
        .write_all(format!("{}\n", burst.join("\n")).as_bytes())
        .await
        .expect("write");
    let server_task = tokio::spawn(serve_mcp_io(
        McpServerIdentity {
            name: "agent-shim".to_owned(),
            version: "19.0.0".to_owned(),
        },
        ports,
        server_in_r,
        server_out_w,
        ServeMcpOptions {
            while_connected: None,
        },
    ));
    drop(client_w);

    let mut client_r = BufReader::new(client_out_r);
    let mut order = Vec::new();
    while let Some(reply) = next_rpc_message(&mut client_r).await {
        order.push(reply["id"].clone());
    }
    assert_eq!(order, [json!(3), json!(2), json!(4), json!(1), json!(5)]);
    server_task.await.expect("join").expect("serve");
}
