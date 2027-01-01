#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::doctor::checks::FrontDoorListenerKind;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::door_client::DoorClient;
use agent_shim_door::events::USAGE_EVENT_SOURCE;
use agent_shim_door::real_port::{read_front_door_listeners, real_front_door_listener_probes};
use agent_shim_door::runtime::{
    FrontDoorRuntimeConfig, FrontDoorRuntimeHooks, assemble_front_door, collect_door_session_list,
    collect_door_session_show,
};
use agent_shim_door::state::{
    DoorFs, FrontDoorSession, RealDoorFs, read_front_door_codex_record, read_front_door_state,
    write_front_door_session,
};
use agent_shim_door::supervisor::{RunFrontDoorSupervisorOptions, run_front_door_supervisor};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{
    BoxBody, HttpTarget, ListenSource, PooledHttpClient, empty_body, full_body,
};
use agent_shim_net::http_server::{HttpServerHandler, start_http_server};
use agent_shim_net::probe::probe_listener_accept;
use agent_shim_net::tls::{TlsClientOptions, handshake_tls_client};
use bytes::Bytes;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((triple >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(triple & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

async fn read_http_head(stream: &mut TcpStream) -> String {
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await.expect("read byte");
        assert!(n > 0, "unexpected EOF reading HTTP response head");
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return String::from_utf8_lossy(&buf).into_owned();
        }
        assert!(buf.len() < 8192, "response head exceeded 8 KiB");
    }
}

fn test_http_client() -> Arc<PooledHttpClient> {
    let lookup = Arc::new(DoorLookup::with_custom_resolver(|_| async {
        Ok(vec![Ipv4Addr::LOCALHOST])
    }));
    let dialer = Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        lookup,
    ));
    Arc::new(PooledHttpClient::new(dialer))
}

/// The Codex home this process's door recorded for the launches that read its model lists.
fn codex_home_recorded(paths: &LayoutPaths) -> String {
    read_front_door_codex_record(
        &RealDoorFs,
        Path::new(&paths.frontdoor_dir),
        std::process::id(),
        true,
    )
    .expect("read the record")
    .expect("a record")
    .codex_home
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn daemon_runtime_end_to_end() {
    // 1. Mock upstream HTTP server handling routed /v1/messages and CONNECT passthrough /ping.
    let served_models = Arc::new(Mutex::new(Vec::<Value>::new()));
    let served_models_seen = Arc::clone(&served_models);
    let upstream_handler: HttpServerHandler = Arc::new(move |req: Request<BoxBody>, _, _| {
        let served_models = Arc::clone(&served_models_seen);
        Box::pin(async move {
            let method = req.method().clone();
            let path = req.uri().path().to_owned();
            let sent = req
                .into_body()
                .collect()
                .await
                .map(http_body_util::Collected::to_bytes);
            if let Ok(sent) = sent
                && let Ok(sent) = serde_json::from_slice::<Value>(&sent)
            {
                served_models
                    .lock()
                    .expect("lock")
                    .push(sent["model"].clone());
            }
            if method == Method::POST && path == "/v1/messages" {
                let payload = json!({
                    "id": "msg_mock_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-5",
                    "content": [{ "type": "text", "text": "hello from mock" }],
                    "stop_reason": "end_turn",
                    "usage": {
                        "input_tokens": 120,
                        "output_tokens": 45
                    }
                });
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
                    .body(full_body(payload.to_string()))
                    .unwrap();
            }
            if method == Method::GET && path == "/ping" {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, HeaderValue::from_static("text/plain"))
                    .body(full_body("pong"))
                    .unwrap();
            }
            Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(empty_body())
                .unwrap()
        })
    });
    let upstream = start_http_server(ListenSource::PreferredPort(None), None, upstream_handler)
        .await
        .expect("start mock upstream server");
    let mock_port = upstream.port();

    // 2. Seed isolated state root, mock-http provider, identity, and active launcher session.
    let tmp = TempDir::new("daemon-runtime-e2e");
    let paths = LayoutPaths::build(&tmp.path().to_string_lossy());
    std::fs::create_dir_all(&paths.providers_dir).expect("mkdir providers");
    std::fs::write(
        Path::new(&paths.providers_dir).join("mock-http.json"),
        json!({
            "kind": "http",
            "displayName": "mock-http",
            "baseUrl": format!("http://127.0.0.1:{mock_port}"),
            "credential": { "sources": [{ "literal": "mock-secret-key" }] }
        })
        .to_string(),
    )
    .expect("write mock-http provider");

    // What a person configures globally, which every session is routed by.
    std::fs::write(
        &paths.global_config_file,
        json!({ "models": { "virtual": { "everywhere": { "mode": "ordered", "members": ["mock-http/by-virtual-model"] } } } }).to_string(),
    )
    .expect("write config.json");
    std::fs::write(
        &paths.route_overrides_file,
        json!({ "schemaVersion": 1, "identities": { "alice": { "haiku": "mock-http/by-override" } } }).to_string(),
    )
    .expect("write route overrides");
    std::fs::create_dir_all(&paths.config_profiles_dir).expect("mkdir profiles");
    for (name, profile) in [
        ("base", json!({ "launch": { "provider": "mock-http" } })),
        ("child", json!({ "extends": ["base"] })),
    ] {
        std::fs::write(
            Path::new(&paths.config_profiles_dir).join(format!("{name}.json")),
            profile.to_string(),
        )
        .expect("write profile");
    }
    std::fs::write(
        &paths.provider_aliases_file,
        json!({ "former": "mock-http", "damaged": "mock-http" }).to_string(),
    )
    .expect("write provider aliases");
    std::fs::write(Path::new(&paths.providers_dir).join("damaged.json"), "{")
        .expect("write a damaged provider");

    let id_dir = Path::new(&paths.identities_dir).join("id-1");
    std::fs::create_dir_all(&id_dir).expect("mkdir identity");
    std::fs::write(id_dir.join("identity.json"), r#"{"name":"alice"}"#).expect("write identity");

    let session_token = "sess-cap-token-e2e";
    // Made before the session record, whose own directory would otherwise make it owner-only.
    std::fs::create_dir_all(&paths.frontdoor_dir).expect("mkdir frontdoor");
    write_front_door_session(
        &RealDoorFs,
        Path::new(&paths.frontdoor_sessions_dir),
        &FrontDoorSession {
            pid: std::process::id(),
            started_at: 1_700_000_000_000,
            token: session_token.to_owned(),
            supervisor_pid: Some(std::process::id()),
            session_id: Some("sess-1".to_owned()),
            identity: Some("id-1".to_owned()),
            models: None,
            config_dir: None,
            claude_version: None,
        },
    )
    .expect("write live session");

    let mut env = BTreeMap::new();
    env.insert("AGENT_SHIM_FRONTDOOR_CAPTURE".to_owned(), "1".to_owned());

    let (retire_tx, retire_rx) = watch::channel(false);
    let custom_lookup = Arc::new(DoorLookup::with_custom_resolver(|_| async {
        Ok(vec![Ipv4Addr::LOCALHOST])
    }));
    let assembled = assemble_front_door(FrontDoorRuntimeConfig {
        paths: paths.clone(),
        home_dir: tmp.path().to_path_buf(),
        env,
        hooks: FrontDoorRuntimeHooks {
            dns_lookup: Some(custom_lookup),
            upstream_for: Some(Arc::new(move |_| HttpTarget::http("127.0.0.1", mock_port))),
            retire: Some(retire_rx),
            enable_keepers: false,
            ..FrontDoorRuntimeHooks::default()
        },
    })
    .expect("assemble front door");

    let usage_events = Arc::new(Mutex::new(Vec::new()));
    let usage_events_cb = Arc::clone(&usage_events);
    let _usage_sub =
        assembled
            .events
            .subscribe(Some(&[USAGE_EVENT_SOURCE.to_owned()]), move |ev| {
                usage_events_cb.lock().expect("lock").push(ev.clone());
            });

    let session_events = assembled.session_events.clone();
    let supervisor_task = tokio::spawn(run_front_door_supervisor(
        15,
        assembled.ports,
        RunFrontDoorSupervisorOptions::default(),
    ));

    // Wait for state.json, ca.pem, and control-token to become ready.
    let state = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Some(st)) =
                read_front_door_state(&RealDoorFs, Path::new(&paths.frontdoor_state_file), false)
                && st.port.is_some()
                && st.connect_port.is_some()
                && st.direct_port.is_some()
                && Path::new(&paths.frontdoor_ca_cert_file).exists()
                && Path::new(&paths.frontdoor_control_token_file).exists()
            {
                break st;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("front door state readiness timeout");

    let provider_port = state.port.expect("provider port");
    let connect_port = state.connect_port.expect("connect port");
    let direct_port = state.direct_port.expect("direct port");
    let ca_pem =
        std::fs::read_to_string(&paths.frontdoor_ca_cert_file).expect("read frontdoor ca.pem");
    let control_token = std::fs::read_to_string(&paths.frontdoor_control_token_file)
        .expect("read control token")
        .trim()
        .to_owned();

    // The Codex login the door uses is the person's own, and what it recorded is where a launch looks for it.
    assert_eq!(
        codex_home_recorded(&paths),
        tmp.path().join(".codex").to_string_lossy()
    );

    // Check 1: read_front_door_listeners reports Provider & Connect ok, and direct port accepts.
    let probe_paths = paths.clone();
    let probe_state = state.clone();
    let readings = tokio::task::spawn_blocking(move || {
        read_front_door_listeners(
            &probe_state,
            true,
            &real_front_door_listener_probes(probe_paths),
        )
    })
    .await
    .expect("spawn_blocking probes");
    assert_eq!(
        readings.len(),
        2,
        "expected 2 listener readings: {readings:?}"
    );
    for reading in &readings {
        assert!(reading.ok, "listener failed probe: {reading:?}");
    }
    assert!(
        readings
            .iter()
            .any(|r| r.listener == FrontDoorListenerKind::Provider)
    );
    assert!(
        readings
            .iter()
            .any(|r| r.listener == FrontDoorListenerKind::Connect)
    );
    let direct_verdict = probe_listener_accept(direct_port, Duration::from_secs(2)).await;
    assert!(
        direct_verdict.is_ok(),
        "direct listener failed probe: {direct_verdict:?}"
    );

    // Check 2: DoorClient RPC frontdoor/status, openapi.json, and /__agent-shim/client HTML.
    let client = DoorClient::from_state(&RealDoorFs, &paths).expect("DoorClient::from_state");
    let status_val = client
        .call_rpc("frontdoor/status", None)
        .await
        .expect("frontdoor/status rpc");
    assert_eq!(status_val["supervisorAlive"], true);
    assert_eq!(status_val["state"]["port"], u64::from(provider_port));
    assert_eq!(status_val["state"]["connectPort"], u64::from(connect_port));

    let openapi = client.fetch_openapi().await.expect("fetch_openapi");
    let openapi_ver = openapi["openapi"].as_str().unwrap_or_default();
    assert!(
        openapi_ver.starts_with("3."),
        "unexpected openapi version: {openapi_ver}"
    );
    assert!(
        openapi["paths"].as_object().is_some_and(|m| !m.is_empty()),
        "expected non-empty openapi paths"
    );

    let http_client = test_http_client();
    let mut provider_tls_target = HttpTarget::https("127.0.0.1", provider_port);
    provider_tls_target.ca_only = true;
    provider_tls_target.extra_ca_pems = vec![ca_pem.clone()];

    let (client_status, client_headers, client_body) = http_client
        .send_bytes(
            &provider_tls_target,
            Method::GET,
            &format!("/__agent-shim/client?token={control_token}"),
            HeaderMap::new(),
            Bytes::new(),
        )
        .await
        .expect("GET /__agent-shim/client");
    assert_eq!(client_status, StatusCode::OK);
    let csp = client_headers
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(!csp.is_empty(), "expected content-security-policy header");
    let html = String::from_utf8_lossy(&client_body);
    assert!(
        html.contains("<html")
            || html.contains("<!doctype html")
            || html.contains("<!DOCTYPE html")
    );

    // Check 3: Routed POST /providers/mock-http/v1/messages persists usage JSONL, snapshot, and hub event.
    let mut msg_headers = HeaderMap::new();
    msg_headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    msg_headers.insert(
        HeaderName::from_static(agent_shim_door::route::AUTH_HEADER),
        HeaderValue::from_static(session_token),
    );
    msg_headers.insert(
        HeaderName::from_static("x-agent-shim-session"),
        HeaderValue::from_static("sess-1"),
    );
    msg_headers.insert(
        HeaderName::from_static("x-agent-shim-identity"),
        HeaderValue::from_static("id-1"),
    );
    let req_body = Bytes::from(
        json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "hi"}]
        })
        .to_string(),
    );
    let routed_headers = msg_headers.clone();
    let (msg_status, _, msg_body) = http_client
        .send_bytes(
            &provider_tls_target,
            Method::POST,
            "/providers/mock-http/v1/messages",
            msg_headers,
            req_body,
        )
        .await
        .expect("POST /providers/mock-http/v1/messages");
    assert_eq!(
        msg_status,
        StatusCode::OK,
        "unexpected /providers/mock-http response body={} log={}",
        String::from_utf8_lossy(&msg_body),
        std::fs::read_to_string(&paths.frontdoor_log_path).unwrap_or_default()
    );
    // The session's own paths follow what the person configured: a virtual model, an override for the identity's name, a profile's provider through the profile it extends, and a provider's former name. A damaged provider file is a provider all the same, so its name is never taken for one that moved.
    for (path, model, expected) in [
        ("/v1/messages", "everywhere", Some("by-virtual-model")),
        ("/v1/messages", "claude-haiku-4-5", Some("by-override")),
        (
            "/v1/messages",
            "auto/profile:child/in-the-profile",
            Some("in-the-profile"),
        ),
        (
            "/providers/former/v1/messages",
            "by-former-name",
            Some("by-former-name"),
        ),
        ("/providers/damaged/v1/messages", "never-sent", None),
    ] {
        let before = served_models.lock().expect("lock").len();
        let (status, _, body) = http_client
            .send_bytes(
                &provider_tls_target,
                Method::POST,
                path,
                routed_headers.clone(),
                Bytes::from(json!({ "model": model, "max_tokens": 8, "messages": [] }).to_string()),
            )
            .await
            .expect("a configured name is answered");
        let sent = served_models.lock().expect("lock")[before..].to_vec();
        let expected: Vec<Value> = expected.map(Value::from).into_iter().collect();
        assert_eq!(
            sent,
            expected,
            "{model}: {status} {}",
            String::from_utf8_lossy(&body)
        );
    }

    let msg_json: Value = serde_json::from_slice(&msg_body).expect("parse mock response JSON");
    assert_eq!(msg_json["id"], "msg_mock_1");
    assert_eq!(msg_json["usage"]["input_tokens"], 120);

    let res = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let has_event = !usage_events.lock().expect("lock").is_empty();
            let snap_exists = Path::new(&paths.usage_snapshots_dir)
                .join("id-1.json")
                .exists();
            let usage_files = std::fs::read_dir(&paths.usage_log_dir)
                .map(|rd| {
                    rd.flatten()
                        .any(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                })
                .unwrap_or(false);
            if has_event && snap_exists && usage_files {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if res.is_err() {
        let has_event = !usage_events.lock().expect("lock").is_empty();
        let snap_exists = Path::new(&paths.usage_snapshots_dir)
            .join("id-1.json")
            .exists();
        let usage_entries: Vec<_> = std::fs::read_dir(&paths.usage_log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        let log_tail = std::fs::read_to_string(&paths.frontdoor_log_path).unwrap_or_default();
        panic!(
            "timed out waiting for usage persistence: has_event={has_event} snap_exists={snap_exists} usage_entries={usage_entries:?} log={log_tail}"
        );
    }

    // Check 4: CONNECT 407 refusal without token + authenticated TLS MITM capture redaction.
    let mut unauth_conn = TcpStream::connect(("127.0.0.1", connect_port))
        .await
        .expect("connect unauthenticated");
    unauth_conn
        .write_all(b"CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\n\r\n")
        .await
        .expect("write 407 probe");
    let r407 = read_http_head(&mut unauth_conn).await;
    assert!(
        r407.starts_with("HTTP/1.1 407"),
        "expected 407 refusal, got: {r407}"
    );
    drop(unauth_conn);

    let mut auth_conn = TcpStream::connect(("127.0.0.1", connect_port))
        .await
        .expect("connect authenticated");
    let creds = encode_base64(format!("agent-shim:{session_token}").as_bytes());
    let connect_head = format!(
        "CONNECT api.anthropic.com:443 HTTP/1.1\r\nHost: api.anthropic.com:443\r\nProxy-Authorization: Basic {creds}\r\n\r\n"
    );
    auth_conn
        .write_all(connect_head.as_bytes())
        .await
        .expect("write CONNECT head");
    let r200 = read_http_head(&mut auth_conn).await;
    assert!(
        r200.starts_with("HTTP/1.1 200"),
        "expected 200 Connection Established, got: {r200}"
    );

    let mut tls_stream = handshake_tls_client(
        auth_conn,
        "api.anthropic.com",
        &TlsClientOptions {
            ca_only: true,
            extra_ca_pems: vec![ca_pem],
            ..TlsClientOptions::default()
        },
    )
    .await
    .expect("TLS handshake over CONNECT tunnel");

    let secret_token = "sk-super-secret-value";
    let ping_req = format!(
        "GET /ping HTTP/1.1\r\nHost: api.anthropic.com\r\nAuthorization: Bearer {secret_token}\r\nConnection: close\r\n\r\n"
    );
    tls_stream
        .write_all(ping_req.as_bytes())
        .await
        .expect("write GET /ping over TLS");
    tls_stream.flush().await.expect("flush GET /ping");
    let mut ping_resp = String::new();
    tls_stream
        .read_to_string(&mut ping_resp)
        .await
        .expect("read GET /ping response");
    assert!(
        ping_resp.starts_with("HTTP/1.1 200") && ping_resp.ends_with("pong"),
        "unexpected GET /ping response: {ping_resp}"
    );

    let capture_path = Path::new(&paths.logs_dir).join("frontdoor-capture.jsonl");
    let capture_text = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&capture_path)
                && text.contains("<redacted>")
            {
                break text;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for redacted frontdoor-capture.jsonl");
    assert!(
        capture_text.contains("<redacted>"),
        "expected <redacted> in capture log: {capture_text}"
    );
    assert!(
        !capture_text.contains(secret_token),
        "secret leaked into capture log: {capture_text}"
    );

    // Check 5: Clean retirement via retire_tx exits supervisor with 0.
    let _ = retire_tx.send(true);
    let exit_code = tokio::time::timeout(Duration::from_secs(5), supervisor_task)
        .await
        .expect("supervisor shutdown timeout")
        .expect("supervisor join");
    assert_eq!(exit_code, 0, "expected clean supervisor shutdown");
    assert!(
        session_events.closed(),
        "a session event stream left open would still be waiting"
    );

    // The supervisor's lines name the door once, and the door leaves the mode of a directory that was there.
    let log = std::fs::read_to_string(&paths.frontdoor_log_path).expect("door log");
    assert!(
        log.lines().any(|line| line
            .split_once(' ')
            .is_some_and(|(_, rest)| rest.starts_with("agent-shim frontdoor supervisor "))),
        "no unprefixed supervisor line: {log}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |dir: &Path| {
            std::fs::metadata(dir)
                .expect("directory")
                .permissions()
                .mode()
                & 0o777
        };
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).expect("plain directory");
        assert_eq!(mode(Path::new(&paths.frontdoor_dir)), mode(&plain));
    }

    upstream.close().await;
}

/// The door binds the port `AGENT_SHIM_TRANSPARENT_SURFACE` names, terminates a redirected connection as the host it names under a session of its own, and forgets that session when it drains.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_transparent_surface_serves_on_the_port_the_environment_names() {
    let upstream_handler: HttpServerHandler = Arc::new(|_: Request<BoxBody>, _, _| {
        Box::pin(async {
            Response::builder()
                .status(StatusCode::OK)
                .body(full_body("pong"))
                .expect("response")
        })
    });
    let upstream = start_http_server(ListenSource::PreferredPort(None), None, upstream_handler)
        .await
        .expect("start mock upstream server");
    let mock_port = upstream.port();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port")
        .port();

    let tmp = TempDir::new("daemon-transparent");
    let paths = LayoutPaths::build(&tmp.path().to_string_lossy());
    let (retire_tx, retire_rx) = watch::channel(false);
    let assembled = assemble_front_door(FrontDoorRuntimeConfig {
        paths: paths.clone(),
        home_dir: tmp.path().to_path_buf(),
        env: BTreeMap::from([
            (
                "AGENT_SHIM_TRANSPARENT_SURFACE".to_owned(),
                port.to_string(),
            ),
            ("CODEX_HOME".to_owned(), "/elsewhere/codex".to_owned()),
        ]),
        hooks: FrontDoorRuntimeHooks {
            upstream_for: Some(Arc::new(move |_| HttpTarget::http("127.0.0.1", mock_port))),
            retire: Some(retire_rx),
            enable_keepers: false,
            ..FrontDoorRuntimeHooks::default()
        },
    })
    .expect("assemble front door");
    let connect = Arc::clone(&assembled.connect_server);
    let keepers_stopped = assembled.keepers_stopped.clone();
    let supervisor_task = tokio::spawn(run_front_door_supervisor(
        15,
        assembled.ports,
        RunFrontDoorSupervisorOptions::default(),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while connect.get().is_none() || !Path::new(&paths.frontdoor_ca_cert_file).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("front door readiness timeout");
    assert_eq!(
        connect.get().and_then(|server| server.transparent_port()),
        Some(port)
    );
    assert_eq!(codex_home_recorded(&paths), "/elsewhere/codex");
    let record =
        Path::new(&paths.frontdoor_sessions_dir).join(format!("{}.json", std::process::id()));
    assert!(record.exists(), "the surface's session is recorded");

    let mut target = HttpTarget::https("127.0.0.1", port);
    target.servername = Some("api.anthropic.com".to_owned());
    target.ca_only = true;
    target.extra_ca_pems =
        vec![std::fs::read_to_string(&paths.frontdoor_ca_cert_file).expect("read ca.pem")];
    let (status, _, body) = test_http_client()
        .send_bytes(
            &target,
            Method::GET,
            "/ping",
            HeaderMap::new(),
            Bytes::new(),
        )
        .await
        .expect("redirected request");
    assert_eq!((status, body.as_ref()), (StatusCode::OK, &b"pong"[..]));

    assert!(
        !*keepers_stopped.borrow(),
        "a serving door keeps its keepers"
    );
    retire_tx.send(true).expect("retire");
    tokio::time::timeout(Duration::from_secs(20), supervisor_task)
        .await
        .expect("supervisor retired")
        .expect("join");
    assert!(
        *keepers_stopped.borrow(),
        "a drained door leaves them to the next"
    );
    assert!(!record.exists(), "a drained door forgets the session");
}

/// Identities that cannot be listed are a fault of the door, never a machine without sessions.
#[test]
fn a_session_read_says_when_the_identities_cannot_be_listed() {
    let tmp = TempDir::new("daemon-sessions");
    let paths = LayoutPaths::build(&tmp.path().to_string_lossy());
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    let listed = collect_door_session_list(&fs, &paths, None, true).expect("no sessions yet");
    assert!(listed.is_empty());
    std::fs::create_dir(&paths.active_identity_file).expect("mkdir");
    let list = collect_door_session_list(&fs, &paths, None, true).err();
    let show = collect_door_session_show(&fs, &paths, "sess", None).err();
    for refused in [list, show] {
        let status = refused.expect("a refusal").status;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
