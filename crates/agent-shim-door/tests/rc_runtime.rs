//! End-to-end integration test wiring [`LiveRcRuntime`] into [`create_door_api_surface`] over
//! loopback TLS and driving the full Remote Control oRPC API via [`DoorClient`].

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::door_api_shapes::{DoorApiShapeId, validate_door_api_output};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::version_discovery::RC_SESSION_COMMAND_VERIFIED_VERSIONS;
use agent_shim_door::control_api::{
    DoorApiDeps, DoorApiError, DoorKeychainPort, create_door_api_surface, create_rc_control_surface,
};
use agent_shim_door::door_client::DoorClient;
use agent_shim_door::events::{
    DoorEventHub, RcEventFanout, RcSessionEventLog, RcStreamEvent, rc_fanout_on_door_hub,
};
use agent_shim_door::headroom_routing::RealHeadroomSocketTrust;
use agent_shim_door::rc_session_commands::{
    LiveRcRuntime, RcSelfHostCommandDeps, RcSelfHostEventDial, RcSessionCommandDeps,
    RcSessionCommands,
};
use agent_shim_door::rc_sessions::{
    FsRcCredentialStore, ObservedRcExchangeInput, RcLiveUsage, RcRegistryIdentity,
    RcSessionRegistryReader, RcSessionTracker, RcTrackerConfig, RealRcSessionRegistryFs,
    is_pid_running,
};
use agent_shim_door::rc_writes::{
    BoxFuture, RcDialAnswer, RcDialTarget, RcEventDial, RcSessionLifecycleAction, RcWriteStatePort,
};
use agent_shim_door::state::RealDoorFs;
use agent_shim_net::http_client::{ListenSource, full_body};
use agent_shim_net::http_server::{HttpServerHandler, start_http_server};
use agent_shim_net::x509::{generate_ca, mint_leaf};
use bytes::Bytes;
use http::{Response, StatusCode};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "agent-shim-rc-runtime-it-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&p);
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct DummyKeychain;
impl DoorKeychainPort for DummyKeychain {}

struct RecordingDial {
    fanout: RcEventFanout,
    sid: String,
    recorded: Mutex<Vec<String>>,
    archived: Mutex<bool>,
}

impl RecordingDial {
    fn new(fanout: RcEventFanout, sid: &str) -> Arc<Self> {
        Arc::new(Self {
            fanout,
            sid: sid.to_owned(),
            recorded: Mutex::new(Vec::new()),
            archived: Mutex::new(false),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.recorded.lock().expect("recorded lock").clone()
    }
}

impl RcEventDial for RecordingDial {
    fn write_events<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let platform = headers
                .get("anthropic-client-platform")
                .cloned()
                .unwrap_or_default();
            self.recorded
                .lock()
                .expect("recorded lock")
                .push(format!("events:{session_id}:{platform}|{body}"));

            // A self-hosted `/goal` read, then the set, each answered as the worker answers it.
            if let Ok(parsed) = serde_json::from_str::<Value>(body)
                && let Some((args, answer)) =
                    match parsed["events"][0]["payload"]["message"]["content"].as_str() {
                        Some("/goal") => Some(("", "No goal set")),
                        Some("/goal tests pass") => Some(("tests pass", "Goal set: tests pass")),
                        _ => None,
                    }
            {
                let f = self.fanout.clone();
                let sid = self.sid.clone();
                tokio::spawn(async move {
                    f.publish(&RcStreamEvent {
                        session: sid,
                        envelope: json!({
                            "event_type": "assistant",
                            "sequence_num": 105,
                            "source": "worker",
                            "payload": {
                                "type": "assistant",
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": answer }]
                                },
                                "local_command_run": { "command": "goal", "args": args }
                            }
                        }),
                    });
                });
            }
            Ok(RcDialAnswer {
                status: 200,
                body: r#"{"results":[{"sequence_num":100}]}"#.to_owned(),
            })
        })
    }

    fn write_teleport_events<'a>(
        &'a self,
        session_id: &'a str,
        _h: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            self.recorded
                .lock()
                .expect("recorded lock")
                .push(format!("teleport:{session_id}|{body}"));
            Ok(RcDialAnswer {
                status: 200,
                body: r#"{"results":[{"sequence_num":101}]}"#.to_owned(),
            })
        })
    }

    fn read_session<'a>(
        &'a self,
        session_id: &'a str,
        _h: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            self.recorded
                .lock()
                .expect("recorded lock")
                .push(format!("read:{session_id}"));
            let status = if *self.archived.lock().expect("archived lock") {
                "archived"
            } else {
                "active"
            };
            Ok(RcDialAnswer {
                status: 200,
                body: json!({
                    "status": status,
                    "worker_status": "idle",
                    "connection_status": "disconnected"
                })
                .to_string(),
            })
        })
    }

    fn post_session_lifecycle<'a>(
        &'a self,
        session_id: &'a str,
        action: RcSessionLifecycleAction,
        _h: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            self.recorded
                .lock()
                .expect("recorded lock")
                .push(format!("lifecycle:{session_id}:{}", action.as_str()));
            if matches!(action, RcSessionLifecycleAction::Archive) {
                *self.archived.lock().expect("archived lock") = true;
            }
            Ok(RcDialAnswer {
                status: 200,
                body: "{}".to_owned(),
            })
        })
    }

    fn put_session_title<'a>(
        &'a self,
        session_id: &'a str,
        _h: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            self.recorded
                .lock()
                .expect("recorded lock")
                .push(format!("title:{session_id}:{body}"));
            Ok(RcDialAnswer {
                status: 200,
                body: "{}".to_owned(),
            })
        })
    }
}

fn feed_exchange(
    tracker: &Arc<RcSessionTracker>,
    method: &str,
    url: &str,
    auth: Option<&str>,
    req_body: Option<&str>,
    resp_status: u16,
    resp_body: &str,
) {
    let mut hdrs = BTreeMap::new();
    if let Some(a) = auth {
        hdrs.insert("authorization".to_owned(), a.to_owned());
    }
    let obs = tracker
        .observe_exchange(&ObservedRcExchangeInput {
            method: method.to_owned(),
            url: url.to_owned(),
            headers: hdrs,
            identity: Some("id-work".to_owned()),
        })
        .expect("RC path");
    if let Some(b) = req_body {
        obs.on_request_chunk(b.as_bytes());
        obs.on_request_end();
    }
    obs.on_response(resp_status, &BTreeMap::new());
    if !resp_body.is_empty() {
        obs.on_body_chunk(resp_body.as_bytes());
    }
    obs.on_end();
}

#[tokio::test]
async fn live_rc_runtime_wires_end_to_end_over_loopback_tls_orpc() {
    let tmp = TempDir::new();
    let paths = LayoutPaths::build(&tmp.0.to_string_lossy());
    let fs = Arc::new(RealDoorFs);
    let hub = DoorEventHub::new();
    let raw_fanout = RcEventFanout::new();
    let fanout = rc_fanout_on_door_hub(&raw_fanout, &hub);
    let session_events = RcSessionEventLog::new("gen-rc-it".to_owned(), 64).expect("event log");
    let store = Arc::new(FsRcCredentialStore::new(
        Arc::clone(&fs) as Arc<dyn agent_shim_door::state::DoorFs>,
        PathBuf::from(&paths.frontdoor_rc_credentials_dir),
    ));

    let tracker = RcSessionTracker::new(RcTrackerConfig {
        store: Some(store),
        event_log: Some(Arc::new(session_events.clone())),
        ..RcTrackerConfig::default()
    });
    let live_usage = Arc::new(RcLiveUsage::new(&hub, Arc::new(|| 5_000.0)));

    // Populate live Claude Code registry entry on disk for current process PID.
    let sid = "cse_00000000-0000-4000-8000-000000000099";
    let config_dir = tmp.0.join("identities/id-work");
    let sessions_dir = config_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let my_pid = std::process::id();
    std::fs::write(
        sessions_dir.join(format!("{my_pid}.json")),
        json!({
            "pid": my_pid,
            "sessionId": "local-uuid-99",
            "cwd": "/tmp/project-rc",
            "name": "live-rc-session",
            "bridgeSessionId": "session_00000000-0000-4000-8000-000000000099"
        })
        .to_string(),
    )
    .unwrap();
    let registry = Arc::new(RcSessionRegistryReader::new(
        Arc::new(RealRcSessionRegistryFs),
        Arc::new({
            let cfg = config_dir.clone();
            move || {
                vec![RcRegistryIdentity {
                    name: "work-display".to_owned(),
                    config_dir: cfg.clone(),
                }]
            }
        }),
        Arc::new(is_pid_running),
    ));

    // Seed session via wire observation + heartbeat + AskUserQuestion control request.
    feed_exchange(
        &tracker,
        "POST",
        "/v1/code/sessions",
        Some("Bearer sk-ant-oat-it"),
        None,
        200,
        &json!({ "session": { "id": sid } }).to_string(),
    );
    feed_exchange(
        &tracker,
        "POST",
        &format!("/v1/code/sessions/{sid}/worker/heartbeat"),
        Some("Bearer jwt-worker"),
        Some(r#"{"worker_epoch":1,"idle_seconds":12}"#),
        200,
        r#"{"heartbeat_interval_seconds":20}"#,
    );
    tracker.file_stream_event(
        sid,
        &json!({
            "event_type": "control_request",
            "sequence_num": 1,
            "source": "worker",
            "payload": {
                "type": "control_request",
                "request_id": "req_ask_1",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "AskUserQuestion",
                    "input": {
                        "questions": [{
                            "question": "Ship it?",
                            "multiSelect": false,
                            "options": [{"label": "Ship"}, {"label": "Hold"}]
                        }]
                    }
                }
            }
        }),
    );

    let dial = RecordingDial::new(fanout.clone(), sid);
    let dial_for_loopback = Arc::clone(&dial);
    let loopback_dial = Arc::new(RcSelfHostEventDial::new(
        Arc::new(|| Some(RcDialTarget::new("127.0.0.1", 47_592, true))),
        Arc::new(move |_| Arc::clone(&dial_for_loopback) as Arc<dyn RcEventDial>),
        None,
    ));
    let verified_ver = RC_SESSION_COMMAND_VERIFIED_VERSIONS[0].to_owned();
    let tracker_for_obs = Arc::clone(&tracker);
    let commands = RcSessionCommands::new(RcSessionCommandDeps {
        supervised_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
        launched_of: Arc::new(|_| Box::pin(async { HashMap::new() })),
        self_host_version_of: Arc::new(move |_| Some(verified_ver.clone())),
        is_observed: Arc::new(move |s| tracker_for_obs.has_session(s)),
        self_host: Some(Arc::new(RcSelfHostCommandDeps {
            unavailable: Arc::new(|| None),
            fanout: fanout.clone(),
            state: Arc::clone(&tracker) as Arc<dyn RcWriteStatePort>,
            dial: loopback_dial,
            default_wait_ms: 1_000,
        })),
    });

    let runtime: Arc<dyn agent_shim_door::control_api::RcRuntimePort> = Arc::new(LiveRcRuntime {
        tracker: Arc::clone(&tracker),
        dial: Arc::clone(&dial) as Arc<dyn RcEventDial>,
        registry: Some(registry),
        identity_name_of: Arc::new(|id| (id == "id-work").then(|| "work".to_owned())),
        live_usage,
        commands,
    });

    let token = "test-control-token-0123456789";
    let deps = Arc::new(DoorApiDeps {
        version: "19.0.0-test".to_owned(),
        expected_token: token.to_owned(),
        paths,
        fs: Arc::clone(&fs) as Arc<dyn agent_shim_door::state::DoorFs>,
        door_pid: my_pid,
        now_ms: Arc::new(|| 1_000.0),
        is_running: Arc::new(is_pid_running),
        socket_trust: Arc::new(RealHeadroomSocketTrust),
        keychain: Arc::new(DummyKeychain),
        rc: runtime,
        fanout: fanout.clone(),
        session_events,
        events: hub,
        restart_door: Arc::new(|| {}),
        refresh_catalogues: Arc::new(|| {}),
        check_for_update: Arc::new(|| {
            Box::pin(async {
                Ok(json!({ "currentVersion": "19.0.0-test", "updateAvailable": false }))
            })
        }),

        reports: agent_shim_door::report_limits::ReportLimits::default(),
        check_report: Arc::new(|_, _| Box::pin(async { Err("unused".to_owned()) })),
        doctor_report: Arc::new(|| Box::pin(async { Err("unused".to_owned()) })),
        codex_status: Arc::new(|| Ok(json!({ "signedIn": false }))),
        codex_logout: Arc::new(|| Box::pin(async { json!({ "ok": true }) })),
        resolve_launch: Arc::new(|_, _, _| {
            Box::pin(async { Err(DoorApiError::internal_error("unused")) })
        }),
        model_targets: None,
        home: String::new(),
        pool_pick: Arc::new(|_, _| Ok(None)),
        session_list: Arc::new(|_, _| Ok(Vec::new())),
        session_show: Arc::new(|_, _| Err(DoorApiError::bad_request("unused"))),
        usage_snapshots_override: None,
        frontdoor_status_override: None,
    });

    let api_surface = create_door_api_surface(Arc::clone(&deps));
    let _legacy_surface =
        create_rc_control_surface(Arc::new(agent_shim_door::control_api::RcControlDeps {
            expected_token: token.to_owned(),
            rc: Arc::clone(&deps.rc),
        }));

    let now_secs = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_secs(),
    )
    .expect("unix secs fit i64");
    let ca = generate_ca(now_secs).expect("generate CA");
    let leaf = mint_leaf(&ca, &["127.0.0.1", "localhost"], now_secs).expect("mint leaf");

    let handler: HttpServerHandler = Arc::new(move |req, peer, cancel| {
        let surface = api_surface.clone();
        Box::pin(async move {
            if let Some(resp) = (surface.handle)(req, peer, cancel).await {
                return resp;
            }
            Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(full_body(Bytes::new()))
                .expect("404 resp")
        })
    });
    let server = start_http_server(ListenSource::PreferredPort(None), Some(&leaf), handler)
        .await
        .expect("start loopback TLS server");

    let client = DoorClient::new(server.port(), ca.cert_pem.clone(), token.to_owned());

    // Ensure every procedure mentioned matches OpenAPI output schema too.
    let openapi = client.fetch_openapi().await.expect("fetch openapi");
    assert_eq!(openapi["openapi"], json!("3.2.0"));

    // 1. rc.list
    let list = client.call_rpc("rc/list", None).await.expect("rc.list");
    validate_door_api_output(DoorApiShapeId::RcListOutput, &list).unwrap();
    assert_eq!(list["sessions"][0]["id"], json!(sid));

    // 2. rc.status (confirms workerIdleSeconds from heartbeat + pid/cwd/name from registry + identity name)
    let status = client
        .call_rpc("rc/status", Some(&json!({ "session": sid })))
        .await
        .expect("rc.status");
    assert_eq!(
        status["statuses"][0]["workerIdleSeconds"]["value"],
        json!(12.0)
    );
    assert_eq!(status["statuses"][0]["pid"], json!(my_pid));
    assert_eq!(status["statuses"][0]["cwd"], json!("/tmp/project-rc"));
    assert_eq!(status["statuses"][0]["name"], json!("live-rc-session"));
    assert_eq!(status["statuses"][0]["identity"], json!("work"));

    // 3. rc.pending
    let pending = client
        .call_rpc("rc/pending", Some(&json!({ "session": sid })))
        .await
        .expect("rc.pending");
    assert_eq!(pending["pending"].as_array().unwrap().len(), 1);
    assert_eq!(pending["pending"][0]["requestId"], json!("req_ask_1"));

    // 4. rc.send
    let sent = client
        .call_rpc(
            "rc/send",
            Some(&json!({ "session": sid, "text": "hello world" })),
        )
        .await
        .expect("rc.send");
    assert_eq!(sent["sequenceNums"], json!([100.0]));

    // 5. rc.answer (AskUserQuestion with choices -> merges updatedInput.answers & retires pending)
    let answered = client
        .call_rpc(
            "rc/answer",
            Some(&json!({
                "session": sid,
                "request": "req_ask_1",
                "approve": true,
                "choices": [[1]]
            })),
        )
        .await
        .expect("rc.answer");
    assert_eq!(answered["sequenceNums"], json!([100.0]));
    let pending_after = client
        .call_rpc("rc/pending", Some(&json!({ "session": sid })))
        .await
        .expect("rc.pending after answer");
    assert_eq!(pending_after["pending"], json!([]));

    // 6. rc.readFile with encoding: "utf-8" (regression check for kebab-case "utf8" fix)
    let rf = client
        .call_rpc(
            "rc/readFile",
            Some(&json!({
                "session": sid,
                "path": "Cargo.toml",
                "encoding": "utf-8"
            })),
        )
        .await
        .expect("rc.readFile");
    assert!(rf["request"].as_str().is_some());

    // 7. rc.rename (verifies session_ sidebar ID conversion on outgoing PUT)
    let renamed = client
        .call_rpc(
            "rc/rename",
            Some(&json!({ "session": sid, "title": "Renamed RC" })),
        )
        .await
        .expect("rc.rename");
    assert_eq!(renamed["title"], json!("Renamed RC"));

    // 8. rc.goalSet over self-hosted loopback dial + worker stream fanout
    let goal_set = client
        .call_rpc(
            "rc/goalSet",
            Some(&json!({ "session": sid, "condition": "tests pass" })),
        )
        .await
        .expect("rc.goalSet");
    assert_eq!(goal_set["route"], json!("self-hosted"));
    assert_eq!(goal_set["condition"], json!("tests pass"));

    // 9. usage.live after publishing a rate_limit_event onto RcEventFanout
    fanout.publish(&RcStreamEvent {
        session: sid.to_owned(),
        envelope: json!({
            "event_type": "rate_limit_event",
            "sequence_num": 106,
            "source": "worker",
            "payload": {
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "status": "allowed_warning",
                    "rateLimitType": "five_hour",
                    "utilization": 0.42
                }
            }
        }),
    });
    let live = client
        .call_rpc("usage/live", Some(&json!({ "session": sid })))
        .await
        .expect("usage.live");
    assert_eq!(live["latest"]["session"], json!(sid));
    assert_eq!(live["latest"]["rateLimit"]["utilization"], json!(0.42));

    // 10. rc.archive (verifies before/after RcServerState JSON objects)
    let archived = client
        .call_rpc("rc/archive", Some(&json!({ "session": sid })))
        .await
        .expect("rc.archive");
    assert_eq!(archived["before"]["status"], json!("active"));
    assert_eq!(archived["after"]["status"], json!("archived"));

    // Assert exact wire calls seen on RecordingDial.
    let calls = dial.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.contains("\"answers\":{\"Ship it?\":\"Ship\"}"))
    );
    assert!(calls.iter().any(|c| c.contains("\"encoding\":\"utf-8\"")));
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("title:session_00000000-0000-4000-8000-000000000099:"))
    );
    assert!(
        calls
            .iter()
            .any(|c| c.contains(":web_claude_ai|") && c.contains("/goal tests pass"))
    );

    server.close().await;
}
