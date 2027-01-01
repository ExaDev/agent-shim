//! End-to-end integration tests for self-hosted CCR v2 surface, launch/peer ownership
//! attribution, SSRF-hardened web_fetch, upstream mirroring hub, and tap mirroring.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::doctor::RcSelfHostMintFacts;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{GrantSessions, IdentityGrant};
use agent_shim_door::events::{RcSessionEndReason, RcSessionTransition, RcStreamEvent};
use agent_shim_door::lending::LendingIdentity;
use agent_shim_door::rc_mirror::{
    RcControllerHeaders, RcMirrorHub, RcMirrorHubDeps, RcTapMirror, stop_mirrors_within,
};
use agent_shim_door::rc_self_host::{
    LocalServeOutcome, RC_CONVERSATIONS_PATH_PREFIX, RC_SELF_HOST_EMAIL, RcSelfHostBackfill,
    RcSelfHostCredentialRecord, RcSelfHostDeps, RcSelfHostLaunchCheckDeps, RcSelfHostMintDeps,
    backfill_rc_self_host_identity, create_rc_self_host_launch_check, create_rc_self_host_surface,
    default_random_token, mint_rc_self_host_credential, rc_self_host_mint_facts,
    rc_self_host_offline_answer, read_rc_self_host_record,
};
use agent_shim_door::rc_sessions::{
    ObservedRcExchangeInput, RcSessionTracker, RcTrackerConfig, RcTrackerHooks,
};
use agent_shim_door::rc_stream::{
    RcOpenStreamAnswer, RcUpstreamHttpResponse, RcUpstreamPorts, RcUpstreamRequest, SseParser,
    parse_rc_stream_envelope,
};
use agent_shim_door::rc_web_fetch::{RC_WEB_FETCH_MAX_BYTES, RcWebFetchOutcome, real_rc_web_fetch};
use agent_shim_door::route::{
    FrontDoorRoute, PROVIDER_HEADER, RoutedRequest, RoutedResponse, SessionIdentity,
};
use agent_shim_door::state::{
    DoorFs, FrontDoorLaunch, FrontDoorSession, RealDoorFs, write_front_door_session,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::{DnsConfig, DoorLookup};
use agent_shim_net::http_client::{ListenSource, PooledHttpClient, empty_body, full_body};
use agent_shim_net::http_server::{HttpServerHandler, random_uuid_v4, start_http_server};
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "agent-shim-selfhost-it-{prefix}-{}-{n}",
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

struct CollectingResponse {
    status: Mutex<Option<u16>>,
    headers: Mutex<BTreeMap<String, String>>,
    chunks_tx: mpsc::UnboundedSender<Bytes>,
    all_bytes: Mutex<Vec<u8>>,
    ended_tx: watch::Sender<bool>,
}

impl CollectingResponse {
    fn new() -> (
        Arc<Self>,
        mpsc::UnboundedReceiver<Bytes>,
        watch::Receiver<bool>,
    ) {
        let (chunks_tx, chunks_rx) = mpsc::unbounded_channel();
        let (ended_tx, ended_rx) = watch::channel(false);
        (
            Arc::new(Self {
                status: Mutex::new(None),
                headers: Mutex::new(BTreeMap::new()),
                chunks_tx,
                all_bytes: Mutex::new(Vec::new()),
                ended_tx,
            }),
            chunks_rx,
            ended_rx,
        )
    }

    fn take_json(&self) -> (u16, Value) {
        let st = self.status.lock().unwrap().unwrap_or(0);
        let raw = self.all_bytes.lock().unwrap().clone();
        let val: Value = serde_json::from_slice(&raw)
            .unwrap_or_else(|e| panic!("invalid JSON {e}: {}", String::from_utf8_lossy(&raw)));
        (st, val)
    }
}

impl RoutedResponse for CollectingResponse {
    fn headers_sent(&self) -> bool {
        self.status.lock().unwrap().is_some()
    }

    fn start(&self, status: u16, headers: BTreeMap<String, String>) {
        *self.status.lock().unwrap() = Some(status);
        *self.headers.lock().unwrap() = headers;
    }

    fn flush(&self) {}

    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.all_bytes.lock().unwrap().extend_from_slice(&chunk);
        let _ = self.chunks_tx.send(chunk);
        Box::pin(async {})
    }

    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let _ = self.ended_tx.send(true);
        Box::pin(async {})
    }

    fn destroy(&self) {
        let _ = self.ended_tx.send(true);
    }
}

async fn drive_route_json(
    route: &Arc<dyn FrontDoorRoute>,
    method: Method,
    url: &str,
    auth: Option<&str>,
    extra: &[(&str, &str)],
    body: Option<Value>,
) -> (u16, Value, BTreeMap<String, String>) {
    let mut headers = HeaderMap::new();
    if let Some(a) = auth {
        headers.insert(AUTHORIZATION, a.parse().unwrap());
    }
    for &(k, v) in extra {
        headers.insert(
            k.parse::<http::header::HeaderName>().unwrap(),
            v.parse().unwrap(),
        );
    }
    let req_body = match body {
        Some(v) => full_body(Bytes::from(serde_json::to_vec(&v).unwrap())),
        None => empty_body(),
    };
    let (_abort_tx, abort_rx) = watch::channel(false);
    let req = RoutedRequest {
        method,
        url: url.to_owned(),
        headers,
        body: req_body,
        abort: abort_rx,
        session: SessionIdentity {
            identity: Some("work".to_owned()),
            ..SessionIdentity::default()
        },
        door_scoped: false,
    };
    let (resp, _, mut ended) = CollectingResponse::new();
    let sink: Arc<dyn RoutedResponse> = resp.clone();
    route.serve(req, sink).await;
    while !*ended.borrow() {
        if ended.changed().await.is_err() {
            break;
        }
    }
    let (status, json) = resp.take_json();
    let hdrs = resp.headers.lock().unwrap().clone();
    (status, json, hdrs)
}

fn spawn_stream_route(
    route: Arc<dyn FrontDoorRoute>,
    url: &str,
    auth: &str,
    extra: &[(&str, &str)],
) -> (
    watch::Sender<bool>,
    mpsc::UnboundedReceiver<Bytes>,
    watch::Receiver<bool>,
) {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, auth.parse().unwrap());
    for &(k, v) in extra {
        headers.insert(
            k.parse::<http::header::HeaderName>().unwrap(),
            v.parse().unwrap(),
        );
    }
    let (abort_tx, abort_rx) = watch::channel(false);
    let req = RoutedRequest {
        method: Method::GET,
        url: url.to_owned(),
        headers,
        body: empty_body(),
        abort: abort_rx,
        session: SessionIdentity::default(),
        door_scoped: false,
    };
    let (resp, chunks_rx, ended_rx) = CollectingResponse::new();
    let sink: Arc<dyn RoutedResponse> = resp;
    tokio::spawn(async move {
        route.serve(req, sink).await;
    });
    (abort_tx, chunks_rx, ended_rx)
}

async fn next_sse_envelopes(
    parser: &mut SseParser,
    rx: &mut mpsc::UnboundedReceiver<Bytes>,
) -> Vec<RcStreamEvent> {
    let chunk = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("sse chunk timeout")
        .expect("sse chunk present");
    parser
        .feed(&chunk)
        .into_iter()
        .filter_map(|ev| {
            let env = parse_rc_stream_envelope(&ev)?;
            Some(RcStreamEvent {
                session: String::new(),
                envelope: env,
            })
        })
        .collect()
}

#[tokio::test]
async fn mint_backfill_launch_ownership_and_local_surface_work_end_to_end() {
    let tmp = TempDir::new("ownership");
    let paths = LayoutPaths::build(&tmp.0.to_string_lossy());
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    fs.mkdir_private(PathBuf::from(&paths.identities_dir).join("work").as_path())
        .unwrap();
    fs.mkdir_private(PathBuf::from(&paths.identities_dir).join("other").as_path())
        .unwrap();
    fs.write_file_private(
        &PathBuf::from(&paths.identities_dir).join("work/identity.json"),
        r#"{"name":"work"}"#,
    )
    .unwrap();
    fs.write_file_private(
        &PathBuf::from(&paths.identities_dir).join("other/identity.json"),
        r#"{"name":"other"}"#,
    )
    .unwrap();

    mint_rc_self_host_credential(&RcSelfHostMintDeps {
        fs: Arc::clone(&fs),
        identities_dir: paths.identities_dir.clone(),
        frontdoor_dir: paths.frontdoor_dir.clone(),
        identity: "work".to_owned(),
        new_uuid: Arc::new(|| "org-acc-uuid".to_owned()),
        random_token: Arc::new(|| "secret-mint".to_owned()),
        force: false,
        now_ms: Arc::new(|| 1_700_000_000_000),
    })
    .unwrap();
    assert_eq!(
        rc_self_host_mint_facts(
            fs.as_ref(),
            PathBuf::from(&paths.identities_dir).as_path(),
            PathBuf::from(&paths.frontdoor_dir).as_path(),
        ),
        Some(RcSelfHostMintFacts {
            attributable: true,
            holders: None,
        })
    );
    assert_eq!(
        backfill_rc_self_host_identity(
            fs.as_ref(),
            PathBuf::from(&paths.identities_dir).as_path(),
            PathBuf::from(&paths.frontdoor_dir).as_path(),
        ),
        RcSelfHostBackfill::NotNeeded
    );

    let sessions_dir = PathBuf::from(&paths.frontdoor_sessions_dir);
    write_front_door_session(
        fs.as_ref(),
        &sessions_dir,
        &FrontDoorSession {
            pid: 100,
            started_at: 1,
            token: "cap-work".to_owned(),
            supervisor_pid: Some(10),
            session_id: None,
            identity: Some("work".to_owned()),
            models: None,
            config_dir: Some(
                PathBuf::from(&paths.identities_dir)
                    .join("work")
                    .to_string_lossy()
                    .into_owned(),
            ),
            claude_version: Some("2.1.319".to_owned()),
        },
    )
    .unwrap();
    write_front_door_session(
        fs.as_ref(),
        &sessions_dir,
        &FrontDoorSession {
            pid: 200,
            started_at: 2,
            token: "cap-other".to_owned(),
            supervisor_pid: Some(10),
            session_id: None,
            identity: Some("other".to_owned()),
            models: None,
            config_dir: Some(
                PathBuf::from(&paths.identities_dir)
                    .join("other")
                    .to_string_lossy()
                    .into_owned(),
            ),
            claude_version: None,
        },
    )
    .unwrap();

    // Parent tree: 101 -> 100 (selfhost), 201 -> 200 (other), 999 (door), 500 -> 1 (external)
    let parents = BTreeMap::from([
        (101, 100),
        (100, 1),
        (201, 200),
        (200, 1),
        (999, 1),
        (500, 1),
    ]);
    let check = create_rc_self_host_launch_check(RcSelfHostLaunchCheckDeps {
        fs: Arc::clone(&fs),
        sessions_dir,
        launches_dir: PathBuf::from(&paths.launches_dir),
        identities_dir: PathBuf::from(&paths.identities_dir),
        minted_record: {
            let f = Arc::clone(&fs);
            let d = PathBuf::from(&paths.frontdoor_dir);
            Arc::new(move || read_rc_self_host_record(f.as_ref(), &d))
        },
        peer_process_of: Arc::new(|port| {
            Box::pin(async move {
                match port {
                    4001 => Some(101),
                    4002 => Some(201),
                    4003 => Some(999),
                    4004 => Some(500),
                    _ => None, // unattributable -> fail closed (true)
                }
            })
        }),
        parent_table: Arc::new(move || {
            let p = parents.clone();
            Box::pin(async move { Some(p) })
        }),
        door_pid: 999,
    });

    assert!(check.owns_launch("cap-work"));
    assert!(!check.owns_launch("cap-other"));
    assert!(check.owns_launch("cap-unknown"));
    assert!(check.owns_peer(4001).await);
    assert!(!check.owns_peer(4002).await);
    assert!(!check.owns_peer(4003).await);
    assert!(!check.owns_peer(4004).await);
    assert!(check.owns_peer(4005).await);

    let f_rec = Arc::clone(&fs);
    let d_rec = PathBuf::from(&paths.frontdoor_dir);
    let check_launch = check.clone();
    let surface = create_rc_self_host_surface(RcSelfHostDeps {
        now_ms: Arc::new(|| 42_000),
        new_uuid: Arc::new(random_uuid_v4),
        random_token: Arc::new(default_random_token),
        credential_record: Arc::new(move || read_rc_self_host_record(f_rec.as_ref(), &d_rec)),
        web_fetch: Arc::new(|_| {
            Box::pin(async {
                RcWebFetchOutcome::Refused {
                    error_type: "none".to_owned(),
                    error_message: String::new(),
                }
            })
        }),
        web_search: None,
        owns_launch: Arc::new(move |c| check_launch.owns_launch(c)),
        owns_peer: Arc::new(move |p| check.owns_peer(p)),
        launch_version_of: Arc::new(|l| Some(format!("ver-{}", l.pid))),
        log: None,
        observer: None,
    });

    let eval_req = Request::builder()
        .method(Method::POST)
        .uri("/api/eval/abc")
        .body(empty_body())
        .unwrap();
    match surface.local.serve("api.anthropic.com", eval_req).await {
        LocalServeOutcome::Handled(resp) => {
            assert_eq!(resp.status(), 200);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                v["features"]["tengu_bridge_repl_v2"]["defaultValue"],
                json!(true)
            );
        }
        LocalServeOutcome::PassThrough(_) => panic!("expected eval answer"),
    }

    let profile_req = Request::builder()
        .method(Method::GET)
        .uri("/api/oauth/profile")
        .body(empty_body())
        .unwrap();
    match surface.local.serve("api.anthropic.com", profile_req).await {
        LocalServeOutcome::Handled(resp) => {
            assert_eq!(resp.status(), 200);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["account"]["email"], json!(RC_SELF_HOST_EMAIL));
        }
        LocalServeOutcome::PassThrough(_) => panic!("expected profile answer"),
    }

    let validate_req = Request::builder()
        .method(Method::POST)
        .uri("/api/oauth/validate")
        .body(empty_body())
        .unwrap();
    match surface.local.serve("api.anthropic.com", validate_req).await {
        LocalServeOutcome::Handled(resp) => {
            assert_eq!(resp.status(), 200);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["expiresAt"], Value::Null);
            assert_eq!(v["subscriptionType"], json!("max"));
        }
        LocalServeOutcome::PassThrough(_) => panic!("expected validate answer"),
    }

    // Unknown Anthropic endpoint returns 404 offline guard (never 401)
    assert_eq!(rc_self_host_offline_answer("/v1/artifacts").status, 404);
    assert!(surface.local.mint_generation().starts_with("identity:"));

    // Provider-header /v1/* passes through local surface
    let prov_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header(PROVIDER_HEADER, "openrouter")
        .body(empty_body())
        .unwrap();
    assert!(matches!(
        surface.local.serve("api.anthropic.com", prov_req).await,
        LocalServeOutcome::PassThrough(_)
    ));

    surface.close();
}

#[tokio::test]
async fn multi_session_conversation_streams_compat_webfetch_and_mirror_hub_work() {
    // Start a real loopback HTTP server for allowed web-fetch testing.
    let srv_handler: HttpServerHandler = Arc::new(|req, _peer, _cancel| {
        Box::pin(async move {
            let path = req.uri().path().to_owned();
            if path == "/doc" {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                    .body(full_body(Bytes::from("hello from loopback")))
                    .unwrap();
            }
            Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(empty_body())
                .unwrap()
        })
    });
    let target_srv = start_http_server(ListenSource::PreferredPort(None), None, srv_handler)
        .await
        .expect("start loopback target");
    let dialer = Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        Arc::new(DoorLookup::with_config(DnsConfig::default())),
    ));
    let client = Arc::new(PooledHttpClient::new(dialer));

    let clock = Arc::new(AtomicU64::new(100_000));
    let cl = Arc::clone(&clock);
    let rec = RcSelfHostCredentialRecord {
        access_token: concat!("sk-", "ant-oat-selfhost-test").to_owned(),
        refresh_token: "ref-selfhost".to_owned(),
        organization_uuid: "org-uuid".to_owned(),
        account_uuid: "acc-uuid".to_owned(),
        identity_id: Some("work".to_owned()),
    };

    let surface = create_rc_self_host_surface(RcSelfHostDeps {
        now_ms: Arc::new(move || cl.load(Ordering::SeqCst)),
        new_uuid: Arc::new(random_uuid_v4),
        random_token: Arc::new(default_random_token),
        credential_record: {
            let r = rec.clone();
            Arc::new(move || Some(r.clone()))
        },
        web_fetch: real_rc_web_fetch(false, Arc::clone(&client)),
        web_search: None,
        owns_launch: Arc::new(|_| true),
        owns_peer: Arc::new(|_| Box::pin(async { false })),
        launch_version_of: Arc::new(|_: &FrontDoorLaunch| Some("2.1.332".to_owned())),
        log: None,
        observer: None,
    });
    let auth = format!("Bearer {}", rec.access_token);

    // 1. Create session A (mints conversation) and session B joining same conversation
    let (s1, v1, _) = drive_route_json(
        &surface.route,
        Method::POST,
        "/v1/code/sessions",
        Some(&auth),
        &[],
        Some(json!({ "title": "Session A" })),
    )
    .await;
    assert_eq!(s1, 200);
    let sid_a = v1["session"]["id"].as_str().unwrap().to_owned();
    let conv_id = v1["session"]["conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(sid_a.starts_with("cse_"));
    assert!(conv_id.starts_with("conv_"));

    let (s2, v2, _) = drive_route_json(
        &surface.route,
        Method::POST,
        "/v1/code/sessions",
        Some(&auth),
        &[],
        Some(json!({ "title": "Session B", "conversation": conv_id })),
    )
    .await;
    assert_eq!(s2, 200);
    let sid_b = v2["session"]["id"].as_str().unwrap().to_owned();

    // Doubled Bearer refusal shape
    let (s_bad, v_bad, _) = drive_route_json(
        &surface.route,
        Method::GET,
        "/v1/code/sessions",
        Some(&format!("Bearer {auth}")),
        &[],
        None,
    )
    .await;
    assert_eq!(s_bad, 401);
    assert!(
        v_bad["error"]["message"]
            .as_str()
            .unwrap()
            .contains("twice")
    );

    // 2. Bridge both sessions -> mints worker JWTs; wrong worker_epoch returns 409 + header
    let (bs1, bv1, _) = drive_route_json(
        &surface.route,
        Method::POST,
        &format!("/v1/code/sessions/{sid_a}/bridge"),
        Some(&auth),
        &[],
        None,
    )
    .await;
    assert_eq!(bs1, 200);
    let jwt_a = format!("Bearer {}", bv1["worker_jwt"].as_str().unwrap());
    let (_, bv2, _) = drive_route_json(
        &surface.route,
        Method::POST,
        &format!("/v1/code/sessions/{sid_b}/bridge"),
        Some(&auth),
        &[],
        None,
    )
    .await;
    let jwt_b = format!("Bearer {}", bv2["worker_jwt"].as_str().unwrap());

    let (st_stale, _, stale_hdrs) = drive_route_json(
        &surface.route,
        Method::PUT,
        &format!("/v1/code/sessions/{sid_a}/worker"),
        Some(&jwt_a),
        &[],
        Some(json!({ "worker_epoch": 99 })),
    )
    .await;
    assert_eq!(st_stale, 409);
    assert_eq!(
        stale_hdrs.get("x-ccr-conflict-reason").map(String::as_str),
        Some("epoch_stale")
    );

    // 3. Open worker stream on A, worker stream on B, and conversation client stream
    let (ab_wa, mut rx_wa, _) = spawn_stream_route(
        Arc::clone(&surface.route),
        &format!("/v1/code/sessions/{sid_a}/worker/events/stream"),
        &jwt_a,
        &[],
    );
    let (ab_wb, mut rx_wb, _) = spawn_stream_route(
        Arc::clone(&surface.route),
        &format!("/v1/code/sessions/{sid_b}/worker/events/stream"),
        &jwt_b,
        &[],
    );
    let (ab_cc, mut rx_cc, _) = spawn_stream_route(
        Arc::clone(&surface.route),
        &format!("{RC_CONVERSATIONS_PATH_PREFIX}/{conv_id}/events/stream"),
        &auth,
        &[],
    );
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Worker A writes an event -> worker B and client stream receive it; worker A does NOT!
    let (ws, wv, _) = drive_route_json(
        &surface.route,
        Method::POST,
        &format!("/v1/code/sessions/{sid_a}/worker/events"),
        Some(&jwt_a),
        &[],
        Some(json!({ "events": [{ "payload": { "type": "assistant", "uuid": "w-1", "message": "from-A" } }] })),
    )
    .await;
    assert_eq!(ws, 200);
    assert_eq!(wv["results"][0]["sequence_num"], json!("1"));

    // Worker B writes an event -> worker A receives seq 2 (confirming worker A was skipped on seq 1!)
    let (cs, _, _) = drive_route_json(
        &surface.route,
        Method::POST,
        &format!("/v1/code/sessions/{sid_a}/events"),
        Some(&auth),
        &[("anthropic-client-platform", "web_claude_ai")],
        Some(json!({ "events": [{ "payload": { "type": "user", "uuid": "c-1", "client_platform": "spoof", "text": "hi" } }] })),
    )
    .await;
    assert_eq!(cs, 200);

    let mut p_wa = SseParser::new();
    let evs_wa = next_sse_envelopes(&mut p_wa, &mut rx_wa).await;
    assert_eq!(evs_wa[0].envelope["sequence_num"], json!(2));
    assert_eq!(
        evs_wa[0].envelope["payload"]["client_platform"],
        json!("web_claude_ai")
    );

    let mut p_wb = SseParser::new();
    let evs_wb1 = next_sse_envelopes(&mut p_wb, &mut rx_wb).await;
    assert_eq!(evs_wb1[0].envelope["sequence_num"], json!(1));

    let mut p_cc = SseParser::new();
    let evs_cc1 = next_sse_envelopes(&mut p_cc, &mut rx_cc).await;
    assert_eq!(evs_cc1[0].envelope["sequence_num"], json!(1));

    // Replay with from_sequence_num=1 skips seq 1 and sends seq 2 immediately
    let (ab_rep, mut rx_rep, _) = spawn_stream_route(
        Arc::clone(&surface.route),
        &format!("/v1/code/sessions/{sid_a}/events/stream?from_sequence_num=1"),
        &auth,
        &[],
    );
    let mut p_rep = SseParser::new();
    let replayed = next_sse_envelopes(&mut p_rep, &mut rx_rep).await;
    assert_eq!(replayed[0].envelope["sequence_num"], json!(2));
    let _ = ab_rep.send(true);

    // 4. Web-fetch SSRF block on loopback (since allow_private = false) + web-search refusal
    let (wf_st, wf_val, _) = drive_route_json(
        &surface.route,
        Method::POST,
        &format!("/v1/code/sessions/{sid_a}/worker/web-fetch"),
        Some(&jwt_a),
        &[],
        Some(json!({ "url": format!("http://127.0.0.1:{}/doc", target_srv.port()) })),
    )
    .await;
    assert_eq!(wf_st, 200);
    assert_eq!(
        wf_val["error"]["error_type"],
        json!("web_fetch_private_address")
    );

    let (wsrch_st, wsrch_val, _) = drive_route_json(
        &surface.route,
        Method::POST,
        &format!("/v1/code/sessions/{sid_a}/worker/web-search"),
        Some(&auth),
        &[],
        Some(json!({ "query": "rust" })),
    )
    .await;
    assert_eq!(wsrch_st, 200);
    assert_eq!(
        wsrch_val["error"]["error_type"],
        json!("web_search_unavailable")
    );

    // Also test real allow_private web fetch against target_srv directly
    let permissive_fetch = real_rc_web_fetch(true, Arc::clone(&client));
    let fetched = permissive_fetch(format!("http://127.0.0.1:{}/doc", target_srv.port())).await;
    assert_eq!(
        fetched,
        RcWebFetchOutcome::Fetched {
            url: format!("http://127.0.0.1:{}/doc", target_srv.port()),
            destination_url: format!("http://127.0.0.1:{}/doc", target_srv.port()),
            content_type: Some("text/plain; charset=utf-8".to_owned()),
            text: "hello from loopback".to_owned(),
        }
    );
    const { assert!(RC_WEB_FETCH_MAX_BYTES == 12_582_912) };

    // 5. Compat /v1/sessions bare UUID lookup + rename + archive keeps session B alive
    let bare_a = sid_a.strip_prefix("cse_").unwrap();
    let (cst, cv, _) = drive_route_json(
        &surface.route,
        Method::PATCH,
        &format!("/v1/sessions/{bare_a}"),
        Some(&auth),
        &[],
        Some(json!({ "title": "Renamed via compat" })),
    )
    .await;
    assert_eq!(cst, 200);
    assert_eq!(cv["title"], json!("Renamed via compat"));

    let (ast, _, _) = drive_route_json(
        &surface.route,
        Method::POST,
        &format!("/v1/sessions/{bare_a}/archive"),
        Some(&auth),
        &[],
        None,
    )
    .await;
    assert_eq!(ast, 200);

    // Session B is still listed in conversation
    let (conv_st, conv_v, _) = drive_route_json(
        &surface.route,
        Method::GET,
        &format!("{RC_CONVERSATIONS_PATH_PREFIX}/{conv_id}"),
        Some(&auth),
        &[],
        None,
    )
    .await;
    assert_eq!(conv_st, 200);
    assert_eq!(conv_v["conversation"]["sessions"], json!([sid_b]));

    let _ = ab_wa.send(true);
    let _ = ab_wb.send(true);
    let _ = ab_cc.send(true);
    surface.close();
}

struct StubMirrorPorts {
    archived: Arc<Mutex<Vec<String>>>,
    created: Arc<Mutex<Vec<String>>>,
}

impl RcUpstreamPorts for StubMirrorPorts {
    fn request<'a>(
        &'a self,
        req: RcUpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<RcUpstreamHttpResponse, String>> + Send + 'a>> {
        let cr = Arc::clone(&self.created);
        let ar = Arc::clone(&self.archived);
        Box::pin(async move {
            if req.method == "POST" && req.path == "/v1/code/sessions" {
                let id = format!("cse_up_{}", cr.lock().unwrap().len() + 1);
                cr.lock().unwrap().push(id.clone());
                return Ok(RcUpstreamHttpResponse {
                    status: 200,
                    body: json!({ "session": { "id": id } }).to_string(),
                    retry_after_seconds: None,
                });
            }
            if req.path.ends_with("/bridge") {
                return Ok(RcUpstreamHttpResponse {
                    status: 200,
                    body: r#"{"worker_jwt":"jwt-up","worker_epoch":1,"expires_in":3600}"#
                        .to_owned(),
                    retry_after_seconds: None,
                });
            }
            if let Some(rest) = req.path.strip_prefix("/v1/code/sessions/")
                && let Some(id) = rest.strip_suffix("/archive")
            {
                ar.lock().unwrap().push(id.to_owned());
                return Ok(RcUpstreamHttpResponse {
                    status: 200,
                    body: "{}".to_owned(),
                    retry_after_seconds: None,
                });
            }
            Ok(RcUpstreamHttpResponse {
                status: 200,
                body: "{}".to_owned(),
                retry_after_seconds: None,
            })
        })
    }

    fn open_stream<'a>(
        &'a self,
        _path: &'a str,
        _headers: &'a BTreeMap<String, String>,
        mut cancel: watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Result<RcOpenStreamAnswer, String>> + Send + 'a>> {
        Box::pin(async move {
            while !*cancel.borrow() {
                if cancel.changed().await.is_err() {
                    break;
                }
            }
            Err("cancelled".to_owned())
        })
    }
}

#[tokio::test]
async fn tap_mirror_and_hub_reconcile_grants_and_ignore_idle_expiry() {
    let archived = Arc::new(Mutex::new(Vec::new()));
    let created = Arc::new(Mutex::new(Vec::new()));
    let grants_enabled = Arc::new(Mutex::new(true));
    let ge = Arc::clone(&grants_enabled);
    let unreadable = Arc::new(Mutex::new(false));
    let cannot_read = Arc::clone(&unreadable);

    let ports = Arc::new(StubMirrorPorts {
        archived: Arc::clone(&archived),
        created: Arc::clone(&created),
    });

    let hub = RcMirrorHub::new(RcMirrorHubDeps {
        identities: Arc::new(move || {
            if *cannot_read.lock().unwrap() {
                return Err("no listing".to_owned());
            }
            let mut grants = Vec::new();
            if *ge.lock().unwrap() {
                grants.push(IdentityGrant {
                    to: "borrower".to_owned(),
                    features: vec!["remote-control".to_owned()],
                    sessions: Some(GrantSessions::All),
                });
            }
            Ok(vec![
                LendingIdentity {
                    id: "controller".to_owned(),
                    name: "ctrl".to_owned(),
                    grants,
                    tool_logins: BTreeMap::new(),
                },
                LendingIdentity {
                    id: "borrower".to_owned(),
                    name: "borrow".to_owned(),
                    grants: Vec::new(),
                    tool_logins: BTreeMap::new(),
                },
            ])
        }),
        controller_headers: Arc::new(|_| {
            Box::pin(async {
                Some(RcControllerHeaders {
                    login: BTreeMap::from([("authorization".to_owned(), "Bearer ctrl".to_owned())]),
                    client: BTreeMap::new(),
                })
            })
        }),
        ports,
        inject_client_event: Arc::new(|_, _| {}),
        sleep: Arc::new(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms)))),
        retry_ms: 10,
        now_ms: Arc::new(|| 1_000),
        title_of: Arc::new(|_| Some("Tap Session".to_owned())),
        log: None,
        worker_for: None,
    });

    let tap = RcTapMirror::new(Arc::clone(&hub));
    let tap_w = Arc::clone(&tap);
    let tap_t = Arc::clone(&tap);
    let tracker = RcSessionTracker::new(RcTrackerConfig {
        hooks: RcTrackerHooks {
            on_worker_event: Some(Arc::new(move |sid, ident, payload| {
                tap_w.worker_event(sid, ident, payload);
            })),
            on_transition: Some(Arc::new(move |t| {
                tap_t.transition(t);
            })),
        },
        ..RcTrackerConfig::default()
    });

    let mut hdrs = BTreeMap::new();
    hdrs.insert("authorization".to_owned(), "Bearer jwt-1".to_owned());
    let obs = tracker
        .observe_exchange(&ObservedRcExchangeInput {
            method: "POST".to_owned(),
            url: "https://api.anthropic.com/v1/code/sessions/cse_tap_1/worker/events".to_owned(),
            headers: hdrs,
            identity: Some("borrower".to_owned()),
        })
        .unwrap();
    obs.on_request_chunk(br#"{"events":[{"payload":{"type":"assistant","uuid":"a1"}}]}"#);
    obs.on_request_end();
    obs.on_response(200, &BTreeMap::new());
    obs.on_body_chunk(br#"{"results":[{"sequence_num":"1"}]}"#);
    obs.on_end();

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(created.lock().unwrap().as_slice(), &["cse_up_1".to_owned()]);
    assert!(archived.lock().unwrap().is_empty());

    // Idle expiry must NOT end tap mirrors
    tap.transition(&RcSessionTransition::SessionEnded {
        session: "cse_tap_1".to_owned(),
        reason: RcSessionEndReason::Expired,
        at: 2_000.0,
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(archived.lock().unwrap().is_empty());

    // Grants that cannot be read are no revocation
    let payload: Map<String, Value> = serde_json::from_str(r#"{"type":"assistant"}"#).unwrap();
    *unreadable.lock().unwrap() = true;
    tap.worker_event("cse_tap_1", Some("borrower"), &payload);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(archived.lock().unwrap().is_empty());
    *unreadable.lock().unwrap() = false;

    // Grant revocation archives the mirror on next worker event
    *grants_enabled.lock().unwrap() = false;
    tap.worker_event("cse_tap_1", Some("borrower"), &payload);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        archived.lock().unwrap().as_slice(),
        &["cse_up_1".to_owned()]
    );

    // Re-grant & archive stops cleanly inside budget
    *grants_enabled.lock().unwrap() = true;
    tap.worker_event("cse_tap_1", Some("borrower"), &payload);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(created.lock().unwrap().len(), 2);

    stop_mirrors_within(
        vec![Box::pin(async move {
            tap.stop_all().await;
        })],
        1_000,
    )
    .await;
    assert_eq!(archived.lock().unwrap().len(), 2);
}
