//! Whose login a borrowed artifact or connector call goes out on, over stand-ins for the service and the stored logins.
#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use agent_shim_core::credentials::lending::{
    ARTIFACTS_MCP_PATH, ArtifactRoute, ConnectorOwner, LenderLoginPort, McpCall, artifact_route_of,
    mcp_call_of, slug_of_frame_body,
};
use agent_shim_core::stores::identities::IdentityGrant;
use agent_shim_door::lending::{
    ARTIFACT_BODY_CAP_BYTES, ArtifactHttp, ArtifactHttpRequest, ArtifactHttpResponse,
    ArtifactLender, ArtifactLendingDeps, ConnectorHttpGetFn, ConnectorListMergeDeps,
    ConnectorProxyAuthDeps, IdentitiesFn, LendingIdentity, SharedConnectorOwners,
    ToolSurfaceAuthDeps, artifact_authorization_rewriter, connector_proxy_authorization_rewriter,
    create_lender_connector_id_lookup, tool_surface_authorization_rewriter, wired_lend_web_search,
    wired_merge_connector_list,
};
use agent_shim_net::connect::{
    CONNECT_CONNECTOR_PROXY_HOST, CONNECT_INTERCEPT_HOST, ForwardRewriteOutcome, RewriteForwardedFn,
};
use agent_shim_net::http_client::full_body;
use http::Request;
use http_body_util::BodyExt;
use serde_json::{Value, json};

const TOKEN: &str = "work-token";
const OWN: &str = "Bearer own-tok";
const HOME: &str = "Bearer home-tok";
const AWAY: &str = "Bearer away-tok";

type Lines = Arc<Mutex<Vec<String>>>;

/// The artifact service, answering each login's list call with the list it holds.
#[derive(Default)]
struct Service {
    lists: Mutex<BTreeMap<String, (u16, String)>>,
    calls: Mutex<Vec<ArtifactHttpRequest>>,
    underway: AtomicUsize,
    most_at_once: AtomicUsize,
}

impl ArtifactHttp for Service {
    fn call<'a>(
        &'a self,
        request: ArtifactHttpRequest,
        _: Duration,
    ) -> Pin<Box<dyn Future<Output = Option<ArtifactHttpResponse>> + Send + 'a>> {
        Box::pin(async move {
            let underway = self.underway.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_at_once.fetch_max(underway, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.underway.fetch_sub(1, Ordering::SeqCst);
            let answer = self.lists.lock().unwrap()[&request.headers["authorization"]].clone();
            self.calls.lock().unwrap().push(request);
            Some(ArtifactHttpResponse {
                status: answer.0,
                headers: BTreeMap::from([(
                    "content-type".to_owned(),
                    "application/json".to_owned(),
                )]),
                text: answer.1,
            })
        })
    }
}

/// A list as the service sends it: a banner, then a block of text holding the list as JSON.
fn list(frames: &[(&str, &str)]) -> (u16, String) {
    let frames: Vec<Value> = frames
        .iter()
        .map(|(slug, rel)| json!({ "slug": slug, "rel": rel }))
        .collect();
    let held = json!({ "artifacts": frames, "note": "kept" }).to_string();
    let content = json!([{ "type": "text", "text": "a banner" }, { "type": "text", "text": held }]);
    let answer = json!({ "jsonrpc": "2.0", "id": 7, "result": { "content": content } });
    (200, answer.to_string())
}

struct World {
    rewriter: RewriteForwardedFn,
    service: Arc<Service>,
    lenders: Arc<Mutex<Vec<&'static str>>>,
    unreadable: Arc<Mutex<Vec<&'static str>>>,
    lent: Lines,
    said: Lines,
}

impl World {
    /// The launch of `work`, which `home` and `away` lend their artifacts to, with each login's own list.
    fn new(own: &[(&str, &str)], home: &[(&str, &str)], away: &[(&str, &str)]) -> Self {
        let service = Arc::new(Service::default());
        *service.lists.lock().unwrap() = [(OWN, own), (HOME, home), (AWAY, away)]
            .map(|(login, frames)| (login.to_owned(), list(frames)))
            .into();
        let lenders = Arc::new(Mutex::new(vec!["home", "away"]));
        let unreadable = Arc::new(Mutex::new(Vec::new()));
        let (lent, said) = (Lines::default(), Lines::default());
        let rewriter = artifact_authorization_rewriter(Arc::new(ArtifactLendingDeps {
            identity_of_token: Arc::new(|token| Ok((token == TOKEN).then(|| "work".to_owned()))),
            lenders: {
                let lenders = Arc::clone(&lenders);
                Arc::new(move |_| {
                    let lenders = lenders.lock().unwrap();
                    Ok(lenders
                        .iter()
                        .map(|id| ArtifactLender {
                            id: (*id).to_owned(),
                            name: format!("{id}-name"),
                        })
                        .collect())
                })
            },
            bearer_of: {
                let unreadable = Arc::clone(&unreadable);
                Arc::new(move |id| {
                    let held = !unreadable.lock().unwrap().contains(&id.as_str());
                    Box::pin(async move { held.then(|| format!("{id}-tok")) })
                })
            },
            http: Arc::clone(&service) as Arc<dyn ArtifactHttp>,
            name_of: Arc::new(|id| format!("{id}-name")),
            on_lent: {
                let lent = Arc::clone(&lent);
                Some(Arc::new(move |event| {
                    let line = format!("{} {} {}", event.surface, event.borrower, event.lender);
                    lent.lock().unwrap().push(line);
                }))
            },
            log: {
                let said = Arc::clone(&said);
                Some(Arc::new(move |line| {
                    said.lock().unwrap().push(line.to_owned())
                }))
            },
        }));
        Self {
            rewriter,
            service,
            lenders,
            unreadable,
            lent,
            said,
        }
    }

    async fn send(&self, method: &str, target: &str, body: &str) -> Outcome {
        self.send_to(CONNECT_INTERCEPT_HOST, TOKEN, method, target, body)
            .await
    }

    async fn send_to(
        &self,
        host: &str,
        token: &str,
        method: &str,
        target: &str,
        body: &str,
    ) -> Outcome {
        let request = Request::builder()
            .method(method)
            .uri(target)
            .header("authorization", OWN)
            .header("content-type", "application/json")
            .header("x-frame-client", "cli")
            .header("mcp-protocol-version", "2025-11-25")
            .header("mcp-session-id", "the borrower's")
            .header("cookie", "private")
            .body(full_body(body.to_owned()))
            .unwrap();
        outcome_of((self.rewriter)(host.to_owned(), request, Some(token.to_owned())).await).await
    }

    fn calls(&self) -> usize {
        self.service.calls.lock().unwrap().len()
    }

    fn said(&self, part: &str) -> bool {
        self.said
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains(part))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Left as the client sent it.
    Untouched,
    /// Sent on under a login, with a body.
    Under(String, String),
    Answered(u16, String),
}

fn under(login: &str, body: &str) -> Outcome {
    Outcome::Under(login.to_owned(), body.to_owned())
}

async fn outcome_of(outcome: ForwardRewriteOutcome) -> Outcome {
    let text = |bytes: bytes::Bytes| String::from_utf8(bytes.to_vec()).unwrap();
    match outcome {
        ForwardRewriteOutcome::Pass(_) => Outcome::Untouched,
        ForwardRewriteOutcome::Rewrite {
            authorization, req, ..
        } => {
            let body = req.into_body().collect().await.unwrap().to_bytes();
            Outcome::Under(authorization, text(body))
        }
        ForwardRewriteOutcome::Answer(answer) => {
            let status = answer.status().as_u16();
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            Outcome::Answered(status, text(body))
        }
        ForwardRewriteOutcome::Failed(reason) => panic!("{reason}"),
    }
}

fn mcp(tool: &str, arguments: &Value) -> String {
    json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": tool, "arguments": arguments } }).to_string()
}

/// The slugs of a merged list, in order.
fn slugs(answer: &str) -> Vec<String> {
    let answer: Value = serde_json::from_str(answer).unwrap();
    let held = answer["result"]["content"][1]["text"].as_str().unwrap();
    let held: Value = serde_json::from_str(held).unwrap();
    assert_eq!(held["note"], "kept");
    let frames = held["artifacts"].as_array().unwrap();
    frames
        .iter()
        .map(|frame| frame["slug"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_request_that_borrows_nothing_is_left_as_it_came() {
    let world = World::new(&[], &[("h", "mine")], &[]);
    let (api, frame) = (CONNECT_INTERCEPT_HOST, "/api/frame/h");
    let elsewhere = world
        .send_to("platform.claude.com", TOKEN, "GET", frame, "")
        .await;
    let unknown = world.send_to(api, "another-token", "GET", frame, "").await;
    let no_artifact = world.send("GET", "/api/frame/contract/latest", "").await;
    world.lenders.lock().unwrap().clear();
    let no_lender = world.send("GET", frame, "").await;
    for outcome in [elsewhere, unknown, no_artifact, no_lender] {
        assert_eq!(outcome, Outcome::Untouched);
    }
    assert_eq!(world.calls(), 0);
}

#[tokio::test]
async fn an_artifact_goes_out_on_its_owners_login_and_its_owner_is_asked_for_once() {
    let world = World::new(&[("o", "mine")], &[("h", "mine")], &[]);
    assert_eq!(world.send("GET", "/api/frame/h", "").await, under(HOME, ""));
    assert_eq!(
        *world.lent.lock().unwrap(),
        ["artifacts work-name home-name"]
    );
    for own in ["o", "a-type-no-list-names"] {
        let target = format!("/api/frame/{own}");
        assert_eq!(
            world.send("GET", &target, "").await,
            Outcome::Untouched,
            "{own}"
        );
    }
    let asked = world.calls();
    for slug in ["h", "o", "a-type-no-list-names"] {
        world.send("GET", &format!("/api/frame/{slug}"), "").await;
    }
    assert_eq!(world.calls(), asked, "each owner is remembered");
    let calls = world.service.calls.lock().unwrap();
    assert!(calls.iter().all(|call| call.path == ARTIFACTS_MCP_PATH));
}

#[tokio::test]
async fn a_lender_whose_grant_is_gone_lends_nothing_it_was_remembered_for() {
    let world = World::new(&[], &[("h", "mine")], &[]);
    assert_eq!(world.send("GET", "/api/frame/h", "").await, under(HOME, ""));
    *world.lenders.lock().unwrap() = vec!["away"];
    assert_eq!(
        world.send("GET", "/api/frame/h", "").await,
        Outcome::Untouched
    );
}

#[tokio::test]
async fn the_login_that_owns_an_artifact_is_preferred_to_one_it_is_shared_with() {
    let world = World::new(
        &[("listed-by-both", "shared")],
        &[
            ("owned-away", "shared"),
            ("only-shared", "shared"),
            ("listed-by-both", "mine"),
        ],
        &[("owned-away", "mine")],
    );
    for (slug, outcome) in [
        ("listed-by-both", Outcome::Untouched),
        ("owned-away", under(AWAY, "")),
        ("only-shared", under(HOME, "")),
    ] {
        assert_eq!(
            world.send("GET", &format!("/api/frame/{slug}"), "").await,
            outcome
        );
    }
}

#[tokio::test]
async fn a_request_for_an_artifact_whose_owners_login_cannot_be_read_is_refused_by_name() {
    let world = World::new(&[], &[("h", "mine")], &[]);
    world.send("GET", "/api/frame/h", "").await;
    world.unreadable.lock().unwrap().push("home");
    let Outcome::Answered(502, body) = world.send("GET", "/api/frame/h", "").await else {
        panic!("not refused");
    };
    assert!(
        body.contains("(home-name) cannot be read right now"),
        "{body}"
    );
    assert!(world.said("home-name owns an artifact work-name asked for"));
}

#[tokio::test]
async fn a_body_that_names_an_artifact_is_read_and_handed_on_whole() {
    let world = World::new(&[("o", "mine")], &[("h", "mine")], &[]);
    let frame = |slug: &str| json!({ "slug": slug, "verb": "read" }).to_string();
    let publish = mcp("publish_version", &json!({ "content": "new" }));
    for (target, body, login) in [
        ("/api/frame/track", frame("h"), HOME),
        ("/api/frame/track", frame("o"), OWN),
        ("/api/frame/track", r#"{"verb":"read"}"#.to_owned(), OWN),
        (
            ARTIFACTS_MCP_PATH,
            mcp("any_tool", &json!({ "slug": "h" })),
            HOME,
        ),
        (
            ARTIFACTS_MCP_PATH,
            mcp("any_tool", &json!({ "slug": "o" })),
            OWN,
        ),
        (ARTIFACTS_MCP_PATH, publish, OWN),
    ] {
        assert_eq!(
            world.send("POST", target, &body).await,
            under(login, &body),
            "{body}"
        );
    }
    let too_long = " ".repeat(ARTIFACT_BODY_CAP_BYTES + 1);
    let refused = world.send("POST", "/api/frame/track", &too_long).await;
    assert!(matches!(refused, Outcome::Answered(413, _)), "{refused:?}");
}

#[tokio::test]
async fn a_list_holds_every_lenders_artifacts_and_remembers_who_owns_each() {
    let world = World::new(
        &[("o", "mine"), ("twice", "mine")],
        &[("h", "mine"), ("twice", "mine")],
        &[("a", "mine")],
    );
    let call = mcp("list_artifacts", &json!({ "limit": 5 }));
    let Outcome::Answered(200, body) = world.send("POST", ARTIFACTS_MCP_PATH, &call).await else {
        panic!("not answered");
    };
    assert_eq!(slugs(&body), ["o", "twice", "h", "a"]);
    assert_eq!(
        world.service.most_at_once.load(Ordering::SeqCst),
        2,
        "the lenders are asked together"
    );
    {
        let calls = world.service.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        for sent in calls.iter() {
            assert_eq!(sent.body.as_deref(), Some(call.as_str()));
            assert_eq!(sent.headers["x-frame-client"], "cli");
            assert_eq!(sent.headers["mcp-protocol-version"], "2025-11-25");
            assert!(!sent.headers.contains_key("mcp-session-id"));
            assert!(!sent.headers.contains_key("cookie"));
        }
    }
    for (slug, outcome) in [
        ("h", under(HOME, "")),
        ("a", under(AWAY, "")),
        ("twice", Outcome::Untouched),
    ] {
        assert_eq!(
            world.send("GET", &format!("/api/frame/{slug}"), "").await,
            outcome
        );
    }
    assert_eq!(world.calls(), 3, "no owner is asked for again");
}

#[tokio::test]
async fn a_lender_that_cannot_be_listed_is_left_out_and_named() {
    let world = World::new(&[("o", "mine")], &[("h", "mine")], &[("a", "mine")]);
    world.unreadable.lock().unwrap().push("home");
    let strange = (200, r#"{"unexpected":true}"#.to_owned());
    world
        .service
        .lists
        .lock()
        .unwrap()
        .insert(AWAY.to_owned(), strange);
    let call = mcp("list_artifacts", &json!({}));
    let Outcome::Answered(200, body) = world.send("POST", ARTIFACTS_MCP_PATH, &call).await else {
        panic!("not answered");
    };
    assert_eq!(slugs(&body), ["o"]);
    assert!(
        world.said("home-name's login cannot be read right now, so its artifacts are left out")
    );
    assert!(world.said("away-name's artifact list answered 200 in a shape the door cannot read"));

    assert_eq!(
        world.send("GET", "/api/frame/h", "").await,
        Outcome::Untouched
    );
    assert!(
        world.said(
            "home-name's login cannot be read right now, so its artifacts are not looked for"
        )
    );
    assert!(
        world.said(
            "away-name's artifact list could not be read, so its artifacts are not looked for"
        )
    );
}

#[tokio::test]
async fn a_list_of_the_sessions_own_that_cannot_be_read_is_answered_as_it_came() {
    let world = World::new(&[], &[("h", "mine")], &[]);
    let strange = (403, r#"{"error":"no"}"#.to_owned());
    world
        .service
        .lists
        .lock()
        .unwrap()
        .insert(OWN.to_owned(), strange);
    let call = mcp("list_artifacts", &json!({}));
    assert_eq!(
        world.send("POST", ARTIFACTS_MCP_PATH, &call).await,
        Outcome::Answered(403, r#"{"error":"no"}"#.to_owned())
    );
    assert_eq!(
        world.send("GET", "/api/frame/h", "").await,
        Outcome::Untouched
    );
    assert!(world.said("work-name's own artifact list could not be read"));
}

#[tokio::test]
async fn requests_that_arrive_together_look_for_their_owners_once() {
    let world = World::new(&[], &[("h", "mine")], &[("a", "mine")]);
    let (one, two, three) = tokio::join!(
        world.send("GET", "/api/frame/h", ""),
        world.send("GET", "/api/frame/a", ""),
        world.send("GET", "/api/frame/unknown", ""),
    );
    assert_eq!(
        (one, two, three),
        (under(HOME, ""), under(AWAY, ""), Outcome::Untouched)
    );
    assert_eq!(world.calls(), 3, "one list from each login");
}

#[test]
fn a_request_names_its_artifact_by_path_by_body_or_by_tool() {
    let path = |slug: &str| {
        Some(ArtifactRoute::Path {
            slug: slug.to_owned(),
        })
    };
    for (method, target, route) in [
        ("GET", "/api/frame/abc123?via=cli", path("abc123")),
        ("GET", "/api/frame/read/abc123", path("abc123")),
        (
            "GET",
            "/api/frame/content/abc123/index.html",
            path("abc123"),
        ),
        ("PUT", "/api/frame/perm/abc123", path("abc123")),
        ("GET", "/api/frame/a%2Db", path("a-b")),
        (
            "POST",
            "/api/frame/deploy/direct?attempt_id=1",
            Some(ArtifactRoute::Body),
        ),
        ("POST", "/api/frame/db/agent", Some(ArtifactRoute::Body)),
        ("POST", "/api/frame/track", Some(ArtifactRoute::Body)),
        ("POST", "/api/artifacts/mcp", Some(ArtifactRoute::Mcp)),
        ("GET", "/api/artifacts/mcp", None),
        ("GET", "/api/frame/contract/latest", None),
        ("GET", "/api/frame/contract/2/db.d.ts", None),
        ("POST", "/api/frame/deploy/prepare", None),
        ("GET", "/api/frame/sync?slug=abc&vn=passive", None),
        ("GET", "/api/frame/deploy/direct", None),
        ("GET", "/api/frame/", None),
        ("GET", "/api/frame/read/", None),
        ("GET", "/api/frame/%E0%A4%A", None),
        ("GET", "/v1/messages", None),
    ] {
        assert_eq!(
            artifact_route_of(Some(method), Some(target)),
            route,
            "{method} {target}"
        );
    }
    assert_eq!(artifact_route_of(Some("GET"), None), None);

    for (body, slug) in [
        (r#"{"slug":"abc","verb":"read"}"#, Some("abc")),
        (r#"{"slug":3}"#, None),
        (r#"{"slug":""}"#, None),
        ("not json", None),
    ] {
        assert_eq!(slug_of_frame_body(body).as_deref(), slug, "{body}");
    }

    let named = McpCall::Slug("abc".to_owned());
    for tool in [
        "publish_version",
        "pin_artifact",
        "read_artifact",
        "db_write",
        "a_tool_to_come",
    ] {
        assert_eq!(
            mcp_call_of(&mcp(tool, &json!({ "slug": "abc" }))),
            named,
            "{tool}"
        );
    }
    assert_eq!(
        mcp_call_of(&mcp("list_artifacts", &json!({ "limit": 5 }))),
        McpCall::List
    );
    for other in [
        mcp("publish_version", &json!({ "content": "x" })),
        mcp("list_types", &json!({})),
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
        "nope".to_owned(),
    ] {
        assert_eq!(mcp_call_of(&other), McpCall::Other, "{other}");
    }
}

/// The connector service and two lenders, `home` and `away`, of the identity `work`.
struct Connectors {
    lists: Arc<Mutex<BTreeMap<String, (u16, String)>>>,
    fetched: Lines,
    owners: SharedConnectorOwners,
    unreadable: Arc<Mutex<Vec<&'static str>>>,
    lenders: Arc<Mutex<Vec<&'static str>>>,
    now: Arc<Mutex<f64>>,
    said: Lines,
}

struct Logins(Arc<Mutex<Vec<&'static str>>>);

impl LenderLoginPort for Logins {
    fn read_credentials_file(&self, identity_dir: &str) -> Option<String> {
        let id = Path::new(identity_dir).file_name()?.to_str()?;
        let held = !self.0.lock().unwrap().contains(&id);
        held.then(|| {
            let login = json!({ "accessToken": format!("{id}-tok"), "expiresAt": u64::MAX / 2 });
            json!({ "claudeAiOauth": login }).to_string()
        })
    }
    fn read_keychain_login(&self, _: &str) -> Option<String> {
        None
    }
}

/// A login of every lender, and the threads it was read on.
#[derive(Default)]
struct Threads(Mutex<Vec<ThreadId>>);

impl LenderLoginPort for Threads {
    fn read_credentials_file(&self, _: &str) -> Option<String> {
        None
    }
    fn read_keychain_login(&self, _: &str) -> Option<String> {
        self.0.lock().unwrap().push(std::thread::current().id());
        Some(json!({ "accessToken": "home-tok" }).to_string())
    }
}

fn connector(id: &str) -> Value {
    json!({ "id": id, "display_name": id, "type": "mcp_server" })
}

impl Connectors {
    fn new() -> Self {
        let held = |id: &str| (200, json!({ "data": [connector(id)] }).to_string());
        Self {
            lists: Arc::new(Mutex::new(BTreeMap::from([
                (HOME.to_owned(), held("srv-home")),
                (AWAY.to_owned(), held("srv-away")),
            ]))),
            fetched: Lines::default(),
            owners: Arc::default(),
            unreadable: Arc::default(),
            lenders: Arc::new(Mutex::new(vec!["home", "away"])),
            now: Arc::new(Mutex::new(1_000.0)),
            said: Lines::default(),
        }
    }

    fn http_get(&self) -> ConnectorHttpGetFn {
        let (lists, fetched) = (Arc::clone(&self.lists), Arc::clone(&self.fetched));
        Arc::new(move |_, headers, _| {
            let login = headers["authorization"].clone();
            let answer = lists.lock().unwrap().get(&login).cloned();
            fetched.lock().unwrap().push(login);
            Box::pin(async move { answer })
        })
    }

    fn bearer_of(&self) -> agent_shim_door::lending::BearerOfFn {
        let unreadable = Arc::clone(&self.unreadable);
        Arc::new(move |id| {
            let held = !unreadable.lock().unwrap().contains(&id.as_str());
            Box::pin(async move { held.then(|| format!("{id}-tok")) })
        })
    }

    async fn merge(&self, identity: Option<&str>, body: &str) -> String {
        let (lenders, said) = (Arc::clone(&self.lenders), Arc::clone(&self.said));
        let merge = wired_merge_connector_list(Arc::new(ConnectorListMergeDeps {
            http_get: self.http_get(),
            api_base: "https://api.test".to_owned(),
            connector_lenders: Arc::new(move |_| {
                let lenders = lenders.lock().unwrap();
                Ok(lenders
                    .iter()
                    .map(|id| ((*id).to_owned(), format!("{id}-name")))
                    .collect())
            }),
            lender_bearer: self.bearer_of(),
            name_of: Arc::new(|id| format!("{id}-name")),
            owners: Arc::clone(&self.owners),
            log: Some(Arc::new(move |line| {
                said.lock().unwrap().push(line.to_owned())
            })),
        }));
        merge(identity.map(str::to_owned), body.to_owned())
            .await
            .unwrap()
    }

    fn proxy(&self) -> RewriteForwardedFn {
        self.proxy_over(Arc::new(Logins(Arc::clone(&self.unreadable))))
    }

    fn proxy_over(&self, login_port: Arc<dyn LenderLoginPort + Send + Sync>) -> RewriteForwardedFn {
        let (lenders, clock) = (Arc::clone(&self.lenders), Arc::clone(&self.now));
        connector_proxy_authorization_rewriter(Arc::new(ConnectorProxyAuthDeps {
            identity_of_token: Arc::new(|token| Ok((token == TOKEN).then(|| "work".to_owned()))),
            identities: Arc::new(move || {
                let lenders = lenders.lock().unwrap();
                Ok(lenders
                    .iter()
                    .map(|id| LendingIdentity {
                        id: (*id).to_owned(),
                        name: format!("{id}-name"),
                        grants: vec![IdentityGrant {
                            to: "work".to_owned(),
                            features: vec!["connectors".to_owned()],
                            sessions: None,
                        }],
                        tool_logins: BTreeMap::new(),
                    })
                    .collect())
            }),
            identities_dir: "/ids".to_owned(),
            login_port,
            now_ms: Arc::new(|| 1_000),
            owners: Arc::clone(&self.owners),
            lender_connector_ids: create_lender_connector_id_lookup(
                self.http_get(),
                "https://api.test".to_owned(),
                self.bearer_of(),
                Arc::new(move || *clock.lock().unwrap()),
            ),
        }))
    }

    fn owner(&self, id: &str) -> Option<ConnectorOwner> {
        self.owners.lock().unwrap().lookup("work", id).cloned()
    }

    fn said(&self, part: &str) -> bool {
        self.said
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains(part))
    }
}

async fn call(proxy: &RewriteForwardedFn, host: &str, token: Option<&str>, id: &str) -> Outcome {
    let request = Request::builder()
        .uri(format!("/v1/mcp/{id}/tools/call"))
        .body(full_body("{}"))
        .unwrap();
    outcome_of(proxy(host.to_owned(), request, token.map(str::to_owned)).await).await
}

#[tokio::test]
async fn a_connector_list_gains_each_lenders_connectors_and_says_who_owns_each() {
    let world = Connectors::new();
    let own = json!({ "data": [connector("srv-own"), connector("srv-away")], "next": null });
    let merged: Value =
        serde_json::from_str(&world.merge(Some("work"), &own.to_string()).await).unwrap();
    let names: Vec<_> = merged["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["id"].as_str().unwrap(),
                entry["display_name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            ("srv-own", "srv-own"),
            ("srv-away", "srv-away"),
            ("srv-home", "srv-home (home-name)"),
        ]
    );
    assert_eq!(merged["next"], Value::Null);
    assert_eq!(
        world.owner("srv-away"),
        Some(ConnectorOwner::Own),
        "an id has one owner, the borrower first"
    );
    let lent = ConnectorOwner::Lent {
        lender_id: "home".to_owned(),
    };
    assert_eq!(world.owner("srv-home"), Some(lent));

    *world.lenders.lock().unwrap() = vec!["away"];
    world.merge(Some("work"), &own.to_string()).await;
    assert_eq!(
        world.owner("srv-home"),
        None,
        "a later list replaces what was known"
    );
}

#[tokio::test]
async fn a_connector_list_that_gains_nothing_is_passed_on_as_it_came_with_the_reason() {
    let world = Connectors::new();
    let own = json!({ "data": [connector("srv-own")] }).to_string();
    assert_eq!(world.merge(None, &own).await, own);
    assert!(world.fetched.lock().unwrap().is_empty());
    for strange in ["not json", r#"{"data":3}"#] {
        assert_eq!(world.merge(Some("work"), strange).await, strange);
    }
    assert!(world.said("work-name's own connector list is not JSON"));
    assert!(world.said("work-name's own connector list has no data array"));

    world
        .lists
        .lock()
        .unwrap()
        .insert(HOME.to_owned(), (500, "{}".to_owned()));
    world.unreadable.lock().unwrap().push("away");
    let merged: Value = serde_json::from_str(&world.merge(Some("work"), &own).await).unwrap();
    assert_eq!(merged["data"].as_array().unwrap().len(), 1);
    assert!(world.said("home-name's connector list could not be read or is empty"));
    assert!(world.said("away-name's login cannot be read right now"));

    world.lenders.lock().unwrap().clear();
    assert_eq!(world.merge(Some("work"), &own).await, own);
}

#[tokio::test]
async fn a_lent_connectors_call_goes_out_on_its_lenders_login_while_the_grant_stands() {
    let world = Connectors::new();
    let proxy = world.proxy();
    let host = CONNECT_CONNECTOR_PROXY_HOST;
    assert_eq!(
        call(&proxy, host, Some(TOKEN), "srv-home").await,
        under(HOME, "{}")
    );
    let asked = world.fetched.lock().unwrap().len();
    assert_eq!(
        call(&proxy, host, Some(TOKEN), "srv-home").await,
        under(HOME, "{}")
    );
    assert_eq!(
        world.fetched.lock().unwrap().len(),
        asked,
        "the lender is remembered"
    );
    for (host, token) in [
        (CONNECT_INTERCEPT_HOST, Some(TOKEN)),
        (host, None),
        (host, Some("another-token")),
    ] {
        assert_eq!(
            call(&proxy, host, token, "srv-home").await,
            Outcome::Untouched
        );
    }
    *world.lenders.lock().unwrap() = vec!["away"];
    assert_eq!(
        call(&proxy, host, Some(TOKEN), "srv-home").await,
        Outcome::Untouched
    );
}

#[tokio::test]
async fn a_connector_no_lender_lists_is_the_borrowers_own_once_every_list_was_read() {
    let world = Connectors::new();
    let (proxy, host) = (world.proxy(), CONNECT_CONNECTOR_PROXY_HOST);
    world.unreadable.lock().unwrap().push("away");
    assert_eq!(
        call(&proxy, host, Some(TOKEN), "srv-own").await,
        Outcome::Untouched
    );
    assert_eq!(
        world.owner("srv-own"),
        None,
        "a list that was not read may hold it"
    );
    world.unreadable.lock().unwrap().clear();
    assert_eq!(
        call(&proxy, host, Some(TOKEN), "srv-own").await,
        Outcome::Untouched
    );
    assert_eq!(world.owner("srv-own"), Some(ConnectorOwner::Own));
    let asked = world.fetched.lock().unwrap().len();
    assert_eq!(asked, 2, "home's list was kept from the first call");

    const KEPT_MS: f64 = 60_000.0;
    *world.now.lock().unwrap() += KEPT_MS;
    call(&proxy, host, Some(TOKEN), "srv-unseen").await;
    assert_eq!(
        world.fetched.lock().unwrap().len(),
        asked + 2,
        "a kept list is read again in time"
    );
}

#[tokio::test]
async fn a_lenders_login_is_never_read_on_the_event_loop() {
    let logins = Arc::new(Threads::default());
    let host = CONNECT_CONNECTOR_PROXY_HOST;
    let proxy = Connectors::new().proxy_over(Arc::clone(&logins) as _);
    assert_eq!(
        call(&proxy, host, Some(TOKEN), "srv-home").await,
        under(HOME, "{}")
    );

    let identity = |id: &str, lends: &str, tools: &[&str]| LendingIdentity {
        id: id.to_owned(),
        name: id.to_owned(),
        grants: vec![IdentityGrant {
            to: lends.to_owned(),
            features: vec!["server-tools".to_owned()],
            sessions: None,
        }],
        tool_logins: tools
            .iter()
            .map(|tool| ((*tool).to_owned(), "home".to_owned()))
            .collect(),
    };
    let stored = vec![
        identity("home", "work", &[]),
        identity("work", "nobody", &["design", "web-search"]),
    ];
    let identities: IdentitiesFn = Arc::new(move || Ok(stored.clone()));
    let surface = tool_surface_authorization_rewriter(Arc::new(ToolSurfaceAuthDeps {
        identity_of_token: Arc::new(|_| Ok(Some("work".to_owned()))),
        identities: Arc::clone(&identities),
        identities_dir: "/ids".to_owned(),
        login_port: Arc::clone(&logins) as _,
        now_ms: Arc::new(|| 1_000),
        on_lent: None,
    }));
    let request = Request::builder()
        .uri("/v1/design")
        .body(full_body("{}"))
        .unwrap();
    let outcome = surface(
        CONNECT_INTERCEPT_HOST.to_owned(),
        request,
        Some(TOKEN.to_owned()),
    );
    assert_eq!(outcome_of(outcome.await).await, under(HOME, "{}"));

    let search = wired_lend_web_search(
        identities,
        "/ids".to_owned(),
        Arc::clone(&logins) as _,
        Arc::new(|| 1_000),
        None,
    );
    assert_eq!(search("work").await, Ok(Some("home-tok".to_owned())));

    let read_on = logins.0.lock().unwrap();
    let here = std::thread::current().id();
    assert_eq!(read_on.len(), 3);
    let on_the_loop = read_on.iter().filter(|&&thread| thread == here).count();
    assert_eq!(
        on_the_loop, 0,
        "reads of a login that held up the event loop"
    );
}
