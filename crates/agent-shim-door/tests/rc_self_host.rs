//! The self-hosted Remote Control surface as Claude Code's worker, its clients and its own half of the door each see it.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_door::rc_self_host::{
    LocalServeOutcome, RC_SELF_HOST_KEEPALIVE_MS, RcSelfHostCredentialRecord, RcSelfHostDeps,
    RcSelfHostObserver, RcSelfHostSurface, RcWebSearchAnswer, RcWebSearchBackend,
    RcWebSearchRequest, RcWebSearchResult, create_rc_self_host_surface,
};
use agent_shim_door::rc_web_fetch::{RC_WEB_FETCH_MAX_BYTES, RcWebFetchOutcome};
use agent_shim_door::route::{RoutedRequest, RoutedResponse, SessionIdentity};
use agent_shim_door::state::FrontDoorLaunch;
use agent_shim_net::http_client::{empty_body, full_body};
use bytes::Bytes;
use http::{HeaderMap, Method, Request};
use http_body_util::BodyExt as _;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

const TOKEN: &str = "minted-token";
const SESSIONS: &str = "/v1/code/sessions";
const CONVERSATIONS: &str = "/v1/code/conversations";

fn record() -> RcSelfHostCredentialRecord {
    RcSelfHostCredentialRecord {
        access_token: TOKEN.to_owned(),
        refresh_token: "minted-refresh".to_owned(),
        organization_uuid: "org".to_owned(),
        account_uuid: "account".to_owned(),
        identity_id: Some("work".to_owned()),
    }
}

/// What a client receives, as it arrives.
struct Received {
    status: watch::Sender<Option<u16>>,
    headers: Mutex<BTreeMap<String, String>>,
    text: watch::Sender<String>,
    ended: watch::Sender<bool>,
}

impl Default for Received {
    fn default() -> Self {
        Self {
            status: watch::Sender::new(None),
            headers: Mutex::default(),
            text: watch::Sender::new(String::new()),
            ended: watch::Sender::new(false),
        }
    }
}

impl RoutedResponse for Received {
    fn headers_sent(&self) -> bool {
        self.status.borrow().is_some()
    }
    fn start(&self, status: u16, headers: BTreeMap<String, String>) {
        *self.headers.lock().unwrap() = headers;
        self.status.send_replace(Some(status));
    }
    fn flush(&self) {}
    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let chunk = String::from_utf8(chunk.to_vec()).unwrap();
        self.text.send_modify(|text| text.push_str(&chunk));
        Box::pin(async {})
    }
    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.ended.send_replace(true);
        Box::pin(async {})
    }
    fn destroy(&self) {
        self.ended.send_replace(true);
    }
}

async fn soon<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("the surface answers")
}

struct Answer {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Value,
}

impl Answer {
    fn message(&self) -> &str {
        self.body["error"]["message"].as_str().unwrap()
    }

    /// The payload uuid of each row.
    fn uuids(&self) -> Vec<&str> {
        let rows = self.body["data"].as_array().unwrap().iter();
        rows.map(|row| row["payload"]["uuid"].as_str().unwrap())
            .collect()
    }
}

/// An open event stream, closed when dropped.
struct Events {
    received: Arc<Received>,
    client: watch::Sender<bool>,
}

impl Drop for Events {
    fn drop(&mut self) {
        self.client.send_replace(true);
    }
}

impl Events {
    /// The first `count` events, as `(id, envelope)`.
    async fn first(&self, count: usize) -> Vec<(String, Value)> {
        let mut text = self.received.text.subscribe();
        let arrived = text.wait_for(|text| Self::parse(text).len() >= count);
        drop(soon(arrived).await.unwrap());
        self.seen()
    }

    fn seen(&self) -> Vec<(String, Value)> {
        Self::parse(&self.received.text.borrow())
    }

    fn parse(text: &str) -> Vec<(String, Value)> {
        // A frame is whole once its blank line has arrived.
        let whole = text.rfind("\n\n").map_or("", |end| &text[..end]);
        let frames = whole
            .split("\n\n")
            .filter(|frame| frame.starts_with("event: client_event"));
        let field = |frame: &str, name: &str| {
            let line = frame.lines().find_map(|line| line.strip_prefix(name));
            line.unwrap().to_owned()
        };
        frames
            .map(|frame| {
                let data = serde_json::from_str(&field(frame, "data: ")).unwrap();
                (field(frame, "id: "), data)
            })
            .collect()
    }
}

fn each<'a>(events: &'a [(String, Value)], name: &str) -> Vec<&'a str> {
    let envelopes = events.iter().map(|(_, envelope)| envelope);
    envelopes.map(|e| e[name].as_str().unwrap()).collect()
}

fn ids(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(id, _)| id.as_str()).collect()
}

/// A session, the bearer its worker was given and the conversation it is attached to.
struct Session {
    id: String,
    worker: String,
    conversation: String,
}

impl Session {
    fn path(&self, rest: &str) -> String {
        format!("{SESSIONS}/{}{rest}", self.id)
    }
}

#[derive(Default)]
struct Seen(Mutex<Vec<String>>);

impl RcSelfHostObserver for Seen {
    fn session_started(&self, session: &str, identity: &str, _: Option<&str>) {
        let started = format!("started {session} {identity}");
        self.0.lock().unwrap().push(started);
    }
    fn worker_event(&self, _: &str, payload: &Map<String, Value>) {
        let event = format!("worker {}", Value::Object(payload.clone()));
        self.0.lock().unwrap().push(event);
    }
    fn session_ended(&self, session: &str) {
        self.0.lock().unwrap().push(format!("ended {session}"));
    }
}

struct World {
    surface: Arc<RcSelfHostSurface>,
    logs: Arc<Mutex<Vec<String>>>,
    fetched: Arc<Mutex<Vec<String>>>,
    asked_versions: Arc<Mutex<Vec<FrontDoorLaunch>>>,
    seen: Arc<Seen>,
    identity: Option<String>,
    launch: Option<FrontDoorLaunch>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.surface.close();
    }
}

impl World {
    fn new() -> Self {
        Self::with(Some(record()), None, |url| RcWebFetchOutcome::Fetched {
            url: url.clone(),
            destination_url: url,
            content_type: Some("text/html".to_owned()),
            text: "the page".to_owned(),
        })
    }

    fn with(
        minted: Option<RcSelfHostCredentialRecord>,
        web_search: Option<RcWebSearchBackend>,
        page: impl Fn(String) -> RcWebFetchOutcome + Send + Sync + 'static,
    ) -> Self {
        let (logs, fetched) = (Arc::<Mutex<Vec<String>>>::default(), Arc::default());
        let (asked_versions, seen) = (Arc::default(), Arc::<Seen>::default());
        let clock = AtomicU64::new(1_000_000);
        let uuids = AtomicU64::new(0);
        let tokens = AtomicU64::new(0);
        let surface = create_rc_self_host_surface(RcSelfHostDeps {
            now_ms: Arc::new(move || clock.fetch_add(1, Ordering::SeqCst)),
            new_uuid: Arc::new(move || {
                let next = uuids.fetch_add(1, Ordering::SeqCst);
                format!("00000000-0000-4000-8000-{next:012}")
            }),
            random_token: Arc::new(move || {
                format!("worker-token-{}", tokens.fetch_add(1, Ordering::SeqCst))
            }),
            credential_record: Arc::new(move || minted.clone()),
            web_fetch: {
                let fetched: Arc<Mutex<Vec<String>>> = Arc::clone(&fetched);
                Arc::new(move |url| {
                    fetched.lock().unwrap().push(url.clone());
                    let page = page(url);
                    Box::pin(async { page })
                })
            },
            web_search,
            owns_launch: Arc::new(|_| true),
            owns_peer: Arc::new(|_| Box::pin(async { true })),
            launch_version_of: {
                let asked: Arc<Mutex<Vec<FrontDoorLaunch>>> = Arc::clone(&asked_versions);
                Arc::new(move |launch| {
                    asked.lock().unwrap().push(*launch);
                    Some("2.1.319".to_owned())
                })
            },
            log: {
                let logs = Arc::clone(&logs);
                Some(Arc::new(move |line: &str| {
                    logs.lock().unwrap().push(line.to_owned());
                }))
            },
            observer: Some(Arc::clone(&seen) as Arc<dyn RcSelfHostObserver>),
        });
        Self {
            surface,
            logs,
            fetched,
            asked_versions,
            seen,
            identity: Some("work".to_owned()),
            launch: None,
        }
    }

    /// Starts a request and returns what its client receives and the means to leave.
    fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&'static str, &str)],
        body: Option<&Value>,
    ) -> Events {
        let client = watch::Sender::new(false);
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(*name, value.parse().unwrap());
        }
        let request = RoutedRequest {
            method,
            url: url.to_owned(),
            headers: map,
            body: body.map_or_else(empty_body, |body| full_body(body.to_string())),
            abort: client.subscribe(),
            session: SessionIdentity {
                identity: self.identity.clone(),
                launch: self.launch,
                ..SessionIdentity::default()
            },
            door_scoped: false,
        };
        let received = Arc::new(Received::default());
        let response = Arc::clone(&received) as Arc<dyn RoutedResponse>;
        let route = Arc::clone(&self.surface.route);
        tokio::spawn(async move { route.serve(request, response).await });
        Events { received, client }
    }

    async fn call_with(
        &self,
        method: Method,
        url: &str,
        headers: &[(&'static str, &str)],
        body: Option<&Value>,
    ) -> Answer {
        let sent = self.send(method, url, headers, body);
        let mut ended = sent.received.ended.subscribe();
        drop(soon(ended.wait_for(|ended| *ended)).await.unwrap());
        let text = sent.received.text.borrow().clone();
        Answer {
            status: sent.received.status.borrow().unwrap(),
            headers: sent.received.headers.lock().unwrap().clone(),
            body: serde_json::from_str(&text).unwrap_or(Value::Null),
        }
    }

    async fn call(&self, method: Method, url: &str, bearer: &str, body: Value) -> Answer {
        let bearer = format!("Bearer {bearer}");
        let body = (!body.is_null()).then_some(&body);
        self.call_with(method, url, &[("authorization", &bearer)], body)
            .await
    }

    async fn get(&self, url: &str, bearer: &str) -> Answer {
        self.call(Method::GET, url, bearer, Value::Null).await
    }

    async fn post(&self, url: &str, bearer: &str, body: Value) -> Answer {
        self.call(Method::POST, url, bearer, body).await
    }

    /// Posts and returns the results of an accepted write.
    async fn write(&self, url: &str, bearer: &str, body: Value) -> Value {
        let answer = self.post(url, bearer, body).await;
        assert_eq!(answer.status, 200, "{url}: {}", answer.body);
        answer.body["results"].clone()
    }

    /// Opens an event stream and waits until it is open.
    async fn stream(&self, url: &str, bearer: &str) -> Events {
        let bearer = format!("Bearer {bearer}");
        let events = self.send(Method::GET, url, &[("authorization", &bearer)], None);
        let mut status = events.received.status.subscribe();
        let opened = *soon(status.wait_for(Option::is_some)).await.unwrap();
        assert_eq!(opened, Some(200));
        events
    }

    async fn session_in(&self, conversation: Option<&str>) -> Session {
        let mut body = json!({"title": "test", "bridge": {}});
        if let Some(conversation) = conversation {
            body["conversation"] = json!(conversation);
        }
        let created = self.post(SESSIONS, TOKEN, body).await;
        assert_eq!(created.status, 200, "{}", created.body);
        let text = |name: &str| created.body["session"][name].as_str().unwrap().to_owned();
        let id = text("id");
        let bridged = self
            .post(&format!("{SESSIONS}/{id}/bridge"), TOKEN, json!({}))
            .await;
        assert_eq!(bridged.status, 200);
        assert_eq!(bridged.body["api_base_url"], "https://api.anthropic.com");
        assert_eq!(bridged.body["worker_epoch"], 1);
        assert!(bridged.body["expires_in"].is_number());
        Session {
            id,
            worker: bridged.body["worker_jwt"].as_str().unwrap().to_owned(),
            conversation: text("conversation_id"),
        }
    }

    async fn session(&self) -> Session {
        self.session_in(None).await
    }
}

fn client_event(uuid: &str) -> Value {
    json!({"events": [{"payload": {"type": "user", "uuid": uuid}}]})
}

fn worker_event(uuid: &str) -> Value {
    json!({"worker_epoch": 1, "events": [{"payload": {"type": "assistant", "uuid": uuid}}]})
}

// Who may call.

#[tokio::test]
async fn a_session_is_created_for_the_minted_credential_and_a_refusal_says_what_was_wrong() {
    let world = World::new();
    let created = world
        .post(SESSIONS, TOKEN, json!({"title": "rig", "bridge": {}}))
        .await;
    assert_eq!(created.status, 200);
    let session = &created.body["session"];
    assert!(session["id"].as_str().unwrap().starts_with("cse_"));
    assert_eq!(session["title"], "rig");

    let twice = format!("Bearer Bearer {TOKEN}");
    for (presented, naming) in [
        (Some(twice.as_str()), "carried it twice"),
        (Some(TOKEN), "did not carry the Bearer scheme word"),
        (None, "carried none"),
        (
            Some("Bearer someone-else"),
            "did not recognise the presented credential",
        ),
    ] {
        let headers: Vec<_> = presented.iter().map(|p| ("authorization", *p)).collect();
        let body = json!({"bridge": {}});
        let refused = world
            .call_with(Method::POST, SESSIONS, &headers, Some(&body))
            .await;
        assert_eq!(refused.status, 401);
        assert!(refused.message().contains(naming), "{}", refused.message());
    }

    let unminted = World::with(None, None, |_| panic!("nothing is fetched"));
    let refused = unminted.post(SESSIONS, TOKEN, json!({"bridge": {}})).await;
    assert_eq!(refused.status, 503);
}

#[tokio::test]
async fn a_worker_is_served_by_its_own_token_and_its_state_is_kept() {
    let world = World::new();
    let session = world.session().await;
    let (worker, path) = (session.worker.as_str(), session.path("/worker"));
    let running = json!({"worker_status": "running", "worker_epoch": 1, "external_metadata": {"task_summary": null}});
    let refused = world.call(Method::PUT, &path, TOKEN, running.clone()).await;
    assert_eq!(refused.status, 401);

    let registered = world
        .post(&format!("{path}/register"), worker, json!({}))
        .await;
    assert_eq!(
        (registered.status, &registered.body["worker_epoch"]),
        (200, &json!(1))
    );
    let put = world.call(Method::PUT, &path, worker, running).await;
    assert_eq!(put.status, 200);
    let read = world.get(&path, worker).await;
    assert_eq!(
        read.body["worker"]["external_metadata"],
        json!({"task_summary": null})
    );
    let beat = json!({"session_id": session.id, "worker_epoch": 1, "idle_seconds": 3});
    let beat = world.post(&format!("{path}/heartbeat"), worker, beat).await;
    assert_eq!(beat.status, 200);

    let stale = json!({"worker_epoch": 2, "events": [{"payload": {"type": "assistant"}}]});
    let stale = world.post(&format!("{path}/events"), worker, stale).await;
    assert_eq!(stale.status, 409);
    assert_eq!(stale.headers["x-ccr-conflict-reason"], "epoch_stale");
}

// Events.

#[tokio::test]
async fn events_are_numbered_in_one_sequence_whoever_writes_them() {
    let world = World::new();
    let first = world.session().await;
    let second = world.session_in(Some(&first.conversation)).await;
    let by_worker = world
        .write(
            &first.path("/worker/events"),
            &first.worker,
            worker_event("w1"),
        )
        .await;
    assert_eq!(by_worker, json!([{"event_id": "w1", "sequence_num": "1"}]));
    let conversation = format!("{CONVERSATIONS}/{}/events", first.conversation);
    for (url, uuid, number, duplicate) in [
        (second.path("/events"), "c1", "2", false),
        (conversation, "k1", "3", false),
        (second.path("/events"), "w1", "4", true),
        (first.path("/events"), "c1", "5", true),
    ] {
        let results = world.write(&url, TOKEN, client_event(uuid)).await;
        assert_eq!(
            results,
            json!([{"sequence_num": number, "duplicate": duplicate}])
        );
    }
    for session in [&first, &second] {
        let rows = world.get(&session.path("/events"), TOKEN).await;
        assert_eq!(rows.uuids(), ["w1", "c1", "k1", "w1", "c1"]);
    }

    let stranger = world.session().await;
    assert_ne!(stranger.conversation, first.conversation);
    let results = world
        .write(&stranger.path("/events"), TOKEN, client_event("s1"))
        .await;
    assert_eq!(results[0]["sequence_num"], "1");
}

#[tokio::test]
async fn a_batch_that_is_not_the_protocols_shape_is_refused() {
    let world = World::new();
    let session = world.session().await;
    for (path, bearer, body) in [
        (
            "/worker/events",
            session.worker.as_str(),
            json!({"worker_epoch": 1, "events": []}),
        ),
        ("/events", TOKEN, json!({"events": ["not an event"]})),
        (
            "/worker/internal-events",
            session.worker.as_str(),
            json!({"worker_epoch": 1, "events": [{"type": "transcript"}]}),
        ),
    ] {
        let refused = world.post(&session.path(path), bearer, body).await;
        assert_eq!(refused.status, 400, "{path}");
    }
}

#[tokio::test]
async fn a_worker_streams_what_others_write_and_a_client_streams_everything() {
    let world = World::new();
    let first = world.session().await;
    let second = world.session_in(Some(&first.conversation)).await;
    let stream = "/worker/events/stream";
    let of_first = world.stream(&first.path(stream), &first.worker).await;
    let of_second = world.stream(&second.path(stream), &second.worker).await;
    let client = world.stream(&second.path("/events/stream"), TOKEN).await;

    for (session, uuid) in [(&first, "wa"), (&second, "wb")] {
        world
            .write(
                &session.path("/worker/events"),
                &session.worker,
                worker_event(uuid),
            )
            .await;
    }
    let body = json!({"events": [{"payload": {"type": "user", "uuid": "c", "message": {"content": "hello"}}}]});
    world.write(&first.path("/events"), TOKEN, body).await;

    let of_first = of_first.first(2).await;
    assert_eq!(ids(&of_first), ["2", "3"]);
    assert_eq!(each(&of_first, "event_type"), ["assistant", "user"]);
    let payload = &of_first[1].1["payload"];
    assert_eq!(payload["message"]["content"], "hello");
    assert!(payload["server_received_wall_ms"].is_number());
    assert_eq!(ids(&of_second.first(2).await), ["1", "3"]);
    let client = client.first(3).await;
    assert_eq!(ids(&client), ["1", "2", "3"]);
    assert_eq!(each(&client, "source"), ["worker", "worker", "client"]);
}

#[tokio::test]
async fn only_the_header_says_which_platform_wrote_an_event() {
    let world = World::new();
    let session = world.session().await;
    let worker = world
        .stream(&session.path("/worker/events/stream"), &session.worker)
        .await;
    let bearer = format!("Bearer {TOKEN}");
    let web = ("anthropic-client-platform", "web_claude_ai");
    for (claimed, header) in [(true, true), (false, false), (true, false)] {
        let mut body = client_event(&format!("{claimed}-{header}"));
        if claimed {
            body["events"][0]["payload"]["client_platform"] = json!("claude_code_cli");
        }
        let mut headers = vec![("authorization", bearer.as_str())];
        headers.extend(header.then_some(web));
        let path = session.path("/events");
        let written = world
            .call_with(Method::POST, &path, &headers, Some(&body))
            .await;
        assert_eq!(written.status, 200);
    }
    let events = worker.first(3).await;
    let platforms: Vec<_> = events
        .iter()
        .map(|(_, envelope)| envelope["payload"].get("client_platform"))
        .collect();
    assert_eq!(platforms, [Some(&json!("web_claude_ai")), None, None]);
}

#[tokio::test]
async fn a_stream_resumes_after_the_event_it_names() {
    let world = World::new();
    let session = world.session().await;
    let two = json!({"worker_epoch": 1, "events": [{"payload": {"type": "assistant", "uuid": "w1"}}, {"payload": {"type": "assistant", "uuid": "w2"}}]});
    world
        .write(&session.path("/worker/events"), &session.worker, two)
        .await;
    for uuid in ["c1", "c2"] {
        world
            .write(&session.path("/events"), TOKEN, client_event(uuid))
            .await;
    }
    for (path, bearer, expected) in [
        ("/events/stream?from_sequence_num=2", TOKEN, vec!["3", "4"]),
        (
            "/worker/events/stream?from_sequence_num=3",
            session.worker.as_str(),
            vec!["4"],
        ),
    ] {
        let stream = world.stream(&session.path(path), bearer).await;
        assert_eq!(ids(&stream.first(expected.len()).await), expected);
    }
    let conversation = format!(
        "{CONVERSATIONS}/{}/events/stream?from_sequence_num=3",
        session.conversation
    );
    let stream = world.stream(&conversation, TOKEN).await;
    assert_eq!(ids(&stream.first(1).await), ["4"]);
}

#[tokio::test(start_paused = true)]
async fn a_quiet_stream_is_kept_alive() {
    let world = World::new();
    let session = world.session().await;
    let path = session.path("/worker/events/stream");
    let stream = world.stream(&path, &session.worker).await;
    tokio::time::sleep(Duration::from_millis(RC_SELF_HOST_KEEPALIVE_MS * 3 / 2)).await;
    let text = stream.received.text.borrow().clone();
    assert!(text.split("\n\n").any(|frame| frame.starts_with(':')));
}

// Presence, receipts and the teleport and internal logs.

#[tokio::test]
async fn each_client_is_announced_until_it_alone_clears() {
    let world = World::new();
    let session = world.session().await;
    let path = session.path("/client/presence");
    let counted = || {
        let logs = world.logs.lock().unwrap();
        let counted = logs
            .iter()
            .filter(|l| l.ends_with("(2 clients now announced)"));
        counted.count()
    };
    let pulse = async |client: &str, clear: bool| {
        let mut body = json!({"client_id": client});
        if clear {
            body["clear"] = json!(true);
        }
        let answer = world.post(&path, TOKEN, body).await;
        assert_eq!(answer.status, 200);
        answer.body
    };
    let refresh = json!({"refresh_after_seconds": 60});
    assert_eq!(pulse("web-1", false).await, refresh);
    pulse("tui-2", false).await;
    assert_eq!(pulse("web-1", false).await, refresh);
    assert_eq!(counted(), 2);
    pulse("web-1", true).await;
    pulse("tui-2", false).await;
    assert_eq!(counted(), 2);
    pulse("web-1", false).await;
    assert_eq!(counted(), 3);
    let nameless = world.post(&path, TOKEN, json!({"clear": true})).await;
    assert_eq!(nameless.status, 400);
}

#[tokio::test]
async fn a_read_receipt_reaches_the_worker_from_the_client_that_read() {
    let world = World::new();
    let session = world.session().await;
    let stream = session.path("/worker/events/stream");
    let stream = world.stream(&stream, &session.worker).await;
    let path = session.path("/mark_read");
    for receipt in [
        json!({"event_id": "e", "client_id": "web-1"}),
        json!({"event_id": "e", "client_id": "tui-2"}),
        json!({}),
    ] {
        assert_eq!(world.post(&path, TOKEN, receipt).await.status, 200);
    }
    let seen = stream.first(3).await;
    assert_eq!(each(&seen, "source"), ["web-1", "tui-2", "client"]);
    let receipts: Vec<Value> = seen
        .iter()
        .map(|(_, envelope)| {
            let mut payload = envelope["payload"].clone();
            let stamp = payload.as_object_mut().unwrap();
            assert!(stamp.remove("server_received_wall_ms").is_some());
            payload
        })
        .collect();
    assert_eq!(
        receipts,
        [
            json!({"type": "mark_read", "event_id": "e", "client_id": "web-1"}),
            json!({"type": "mark_read", "event_id": "e", "client_id": "tui-2"}),
            json!({"type": "mark_read"}),
        ]
    );
    let refused = world.post(&path, TOKEN, json!({"event_id": ""})).await;
    assert_eq!(refused.status, 400);
}

#[tokio::test]
async fn teleport_events_join_the_session_and_are_read_a_page_at_a_time() {
    let world = World::new();
    let session = world.session().await;
    let stream = session.path("/worker/events/stream");
    let stream = world.stream(&stream, &session.worker).await;
    let path = session.path("/teleport-events");
    let marker = json!({"events": [{"payload": {"type": "user", "uuid": "marker", "client_platform": "web_claude_ai"}}]});
    let results = world.write(&path, TOKEN, marker).await;
    assert_eq!(results, json!([{"sequence_num": "1", "duplicate": false}]));
    let seen = stream.first(1).await;
    assert_eq!(seen[0].1["payload"].get("client_platform"), None);
    world
        .write(&session.path("/events"), TOKEN, client_event("after"))
        .await;

    let first = world.get(&format!("{path}?limit=1"), TOKEN).await;
    assert_eq!(first.uuids(), ["marker"]);
    let cursor = first.body["next_cursor"].as_str().unwrap();
    assert_eq!(cursor, first.body["data"][0]["event_id"]);
    let second = world.get(&format!("{path}?cursor={cursor}"), TOKEN).await;
    assert_eq!(second.uuids(), ["after"]);
    let cursor = second.body["data"][0]["event_id"].as_str().unwrap();
    let last = world.get(&format!("{path}?cursor={cursor}"), TOKEN).await;
    assert_eq!(last.body, json!({"data": []}));
    let unknown = world.get(&format!("{path}?cursor=none"), TOKEN).await;
    assert_eq!(unknown.status, 400);
}

#[tokio::test]
async fn a_workers_own_log_keeps_its_subagents_apart() {
    let world = World::new();
    let session = world.session().await;
    let (worker, path) = (&session.worker, session.path("/worker/internal-events"));
    let filed = json!({"worker_epoch": 1, "events": [
        {"payload": {"type": "transcript", "uuid": "first"}},
        {"payload": {"type": "transcript", "uuid": "second"}, "is_compaction": true},
        {"payload": {"type": "transcript", "uuid": "one"}, "session_agent_id": "agent-one"},
        {"payload": {"type": "transcript", "uuid": "two"}, "session_agent_id": "agent-two"},
    ]});
    assert_eq!(world.post(&path, worker, filed).await.status, 200);

    let page = world.get(&format!("{path}?limit=1"), worker).await;
    let row = page.body["data"][0].as_object().unwrap();
    let names: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "event_id",
            "event_type",
            "payload",
            "is_compaction",
            "created_at"
        ]
    );
    assert_eq!(
        (&row["event_type"], &row["is_compaction"]),
        (&json!("transcript"), &json!(false))
    );
    let after = row["event_id"].as_str().unwrap();
    let rest = world
        .get(&format!("{path}?after_event_id={after}"), worker)
        .await;
    assert_eq!(rest.uuids(), ["second"]);
    assert_eq!(rest.body["data"][0]["is_compaction"], true);

    let subagents = world.get(&format!("{path}?subagents=true"), worker).await;
    assert_eq!(subagents.uuids(), ["one", "two"]);
    assert_eq!(subagents.body["data"][0]["session_agent_id"], "agent-one");
    let two = format!("{path}?session_agent_id=agent-two");
    assert_eq!(world.get(&two, worker).await.uuids(), ["two"]);

    let stale = format!("{path}?after_event_id=never-filed");
    let stale = world.get(&stale, worker).await;
    assert_eq!(stale.status, 400);
    assert_eq!(stale.body["error"]["type"], "after_event_id_not_found");
}

// Sessions by their other address, and conversations.

#[tokio::test]
async fn sessions_are_listed_read_renamed_and_archived_by_either_address() {
    let world = World::new();
    let (first, second) = (world.session().await, world.session().await);
    let listed = world.get("/v1/sessions", TOKEN).await;
    let rows = listed.body["data"].as_array().unwrap();
    let mut listed: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    listed.sort_unstable();
    let mut both = [first.id.as_str(), second.id.as_str()];
    both.sort_unstable();
    assert_eq!(listed, both);
    assert!(rows.iter().all(|row| row["session_status"] == "active"));

    let bare = first.id.strip_prefix("cse_").unwrap();
    for address in [bare, &first.id] {
        let read = world.get(&format!("/v1/sessions/{address}"), TOKEN).await;
        assert_eq!(read.body["id"], first.id);
    }
    let unknown = world.get("/v1/sessions/unknown", TOKEN).await;
    assert_eq!(unknown.status, 404);

    let renamed = json!({"title": "renamed"});
    for (method, path, session) in [
        (Method::PATCH, format!("/v1/sessions/{bare}"), &first),
        (Method::PUT, second.path(""), &second),
    ] {
        let answer = world.call(method, &path, TOKEN, renamed.clone()).await;
        assert_eq!(answer.status, 200);
        let read = world.get(&session.path(""), TOKEN).await;
        assert_eq!(read.body["session"]["title"], "renamed");
    }

    for verb in ["unarchive", "archive"] {
        let path = format!("/v1/sessions/{}/{verb}", second.id);
        assert_eq!(world.post(&path, TOKEN, json!({})).await.status, 200);
    }
    let left = world.get("/v1/sessions", TOKEN).await;
    assert_eq!(left.body["data"].as_array().unwrap().len(), 1);
    let gone = world
        .get(&format!("/v1/sessions/{}", second.id), TOKEN)
        .await;
    assert_eq!(gone.status, 404);
}

#[tokio::test]
async fn a_conversation_is_joined_by_name_and_outlives_a_session_of_it() {
    let world = World::new();
    let first = world.session().await;
    let unknown = json!({"bridge": {}, "conversation": "conv_none"});
    assert_eq!(world.post(SESSIONS, TOKEN, unknown).await.status, 404);
    let second = world.session_in(Some(&first.conversation)).await;
    assert_eq!(second.conversation, first.conversation);
    let path = format!("{CONVERSATIONS}/{}", first.conversation);
    let sessions = async || {
        let read = world.get(&path, TOKEN).await;
        let sessions = read.body["conversation"]["sessions"].as_array().unwrap();
        let mut ids: Vec<String> = sessions
            .iter()
            .map(|id| id.as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(sessions().await.len(), 2);
    let listed = world.get(SESSIONS, TOKEN).await;
    let rows = listed.body["data"].as_array().unwrap();
    assert!(
        rows.iter()
            .all(|row| row["conversation_id"] == first.conversation)
    );

    let stream = world.stream(&second.path("/events/stream"), TOKEN).await;
    world
        .write(
            &first.path("/worker/events"),
            &first.worker,
            worker_event("w1"),
        )
        .await;
    let archived = world.post(&first.path("/archive"), TOKEN, json!({})).await;
    assert_eq!(archived.status, 200);
    let results = world
        .write(&second.path("/events"), TOKEN, client_event("c1"))
        .await;
    assert_eq!(results[0]["sequence_num"], "2");
    assert_eq!(ids(&stream.first(2).await), ["1", "2"]);
    assert_eq!(sessions().await, [second.id]);
}

#[tokio::test]
async fn a_client_with_no_session_joins_through_the_conversation() {
    let world = World::new();
    let session = world.session().await;
    let path = format!("{CONVERSATIONS}/{}", session.conversation);
    let worker = session.path("/worker/events/stream");
    let worker = world.stream(&worker, &session.worker).await;
    let client = world.stream(&format!("{path}/events/stream"), TOKEN).await;
    let presence = json!({"client_id": "web-9"});
    let presence = world
        .post(&format!("{path}/client/presence"), TOKEN, presence)
        .await;
    assert_eq!(presence.body, json!({"refresh_after_seconds": 60}));
    world
        .write(&format!("{path}/events"), TOKEN, client_event("k"))
        .await;
    let receipt = json!({"event_id": "k", "client_id": "web-9"});
    let receipt = world
        .post(&format!("{path}/mark_read"), TOKEN, receipt)
        .await;
    assert_eq!(receipt.status, 200);
    for stream in [&worker, &client] {
        let seen = stream.first(2).await;
        assert_eq!(each(&seen, "source"), ["client", "web-9"]);
        assert_eq!(each(&seen, "event_type"), ["user", "mark_read"]);
    }
    let listed = world.get(CONVERSATIONS, TOKEN).await;
    assert_eq!(listed.body["data"][0]["id"], session.conversation);
    let unknown = world
        .get(&format!("{CONVERSATIONS}/conv_none"), TOKEN)
        .await;
    assert_eq!(unknown.status, 404);
    let created = world.post(CONVERSATIONS, TOKEN, json!({})).await;
    assert_eq!(created.status, 405);
}

// What the door answers in place of the API host.

#[tokio::test]
async fn the_calls_a_self_hosted_session_starts_with_are_answered_here() {
    let world = World::new();
    let serve = async |host: &str, method: Method, path: &str, body: Value| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(full_body(body.to_string()))
            .unwrap();
        match world.surface.local.serve(host, request).await {
            LocalServeOutcome::Handled(response) => {
                let status = response.status().as_u16();
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                (status, body)
            }
            LocalServeOutcome::PassThrough(_) => panic!("{path} was left to be forwarded"),
        }
    };
    let api = "api.anthropic.com";
    let (status, eval) = serve(api, Method::POST, "/api/eval/sdk-anything", json!({})).await;
    assert_eq!(status, 200);
    let bridge = &eval["features"]["tengu_ccr_bridge"];
    assert_eq!(bridge, &json!({"defaultValue": true}));
    let (_, login) = serve(api, Method::POST, "/api/oauth/validate", Value::Null).await;
    let scopes = login["scopes"].as_array().unwrap();
    assert!(scopes.contains(&json!("user:inference")) && scopes.contains(&json!("user:profile")));
    assert_eq!(login.get("expiresAt"), Some(&Value::Null));
    let (_, profile) = serve(api, Method::GET, "/api/oauth/profile", Value::Null).await;
    assert_eq!(profile["account"]["email"], "selfhost@agent-shim.invalid");
    assert_eq!(profile["organization"]["uuid"], "org");
    for (method, path) in [
        (Method::GET, "/api/claude_code/policy_limits"),
        (Method::GET, "/api/hello"),
        (Method::POST, "/api/event_logging/v2/batch"),
    ] {
        assert_eq!(serve(api, method, path, json!([])).await.0, 200, "{path}");
    }
    let refresh = json!({"grant_type": "refresh_token", "refresh_token": "minted-refresh"});
    let console = "platform.claude.com";
    let (status, renewed) = serve(console, Method::POST, "/v1/oauth/token", refresh).await;
    assert_eq!((status, &renewed["access_token"]), (200, &json!(TOKEN)));
    assert_eq!(renewed["refresh_token"], "minted-refresh");
}

// The web on a worker's behalf.

#[tokio::test]
async fn a_page_is_fetched_for_the_worker_or_the_credential_and_nobody_else() {
    let world = World::new();
    let session = world.session().await;
    let path = session.path("/worker/web-fetch");
    for (bearer, url) in [
        (TOKEN, "https://example.com/a"),
        (&session.worker, "https://example.com/b"),
    ] {
        let fetched = world.post(&path, bearer, json!({ "url": url })).await;
        assert_eq!(fetched.status, 200);
        assert_eq!(
            fetched.body,
            json!({"url": url, "destination_url": url, "text": "the page", "content_type": "text/html"})
        );
    }
    let url = json!({"url": "https://example.com/c"});
    assert_eq!(world.post(&path, "stranger", url).await.status, 401);
    assert_eq!(world.post(&path, TOKEN, json!({})).await.status, 400);
    assert_eq!(
        *world.fetched.lock().unwrap(),
        ["https://example.com/a", "https://example.com/b"]
    );
}

#[tokio::test]
async fn a_page_refused_or_too_large_to_read_back_is_an_error_the_worker_shows() {
    let refusing = World::with(Some(record()), None, |_| RcWebFetchOutcome::Refused {
        error_type: "web_fetch_private_address".to_owned(),
        error_message: "refused".to_owned(),
    });
    // Each NUL is six characters of JSON, so a page within the limit is an answer past it.
    let large = World::with(Some(record()), None, |url| RcWebFetchOutcome::Fetched {
        url: url.clone(),
        destination_url: url,
        content_type: None,
        text: "\0".repeat(RC_WEB_FETCH_MAX_BYTES),
    });
    for (world, kind) in [
        (refusing, "web_fetch_private_address"),
        (large, "web_fetch_too_large"),
    ] {
        let session = world.session().await;
        let url = json!({"url": "https://example.com/"});
        let path = session.path("/worker/web-fetch");
        let answer = world.post(&path, &session.worker, url).await;
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body["error"]["error_type"], kind);
    }
}

#[tokio::test]
async fn a_search_is_answered_by_the_backend_or_says_there_is_none() {
    let bare = World::new();
    let session = bare.session().await;
    let path = session.path("/worker/web-search");
    let refused = bare
        .post(&path, &session.worker, json!({"query": "q"}))
        .await;
    assert_eq!(
        (refused.status, &refused.body["results"]),
        (200, &json!([]))
    );
    assert_eq!(
        refused.body["error"]["error_type"],
        "web_search_unavailable"
    );
    let nothing = bare.post(&path, &session.worker, json!({})).await;
    assert_eq!(nothing.status, 400);

    let asked = Arc::new(Mutex::new(Vec::<RcWebSearchRequest>::new()));
    let seen = Arc::clone(&asked);
    let backend: RcWebSearchBackend = Arc::new(move |request| {
        let fails = request.query == "fail";
        seen.lock().unwrap().push(request);
        let answer = if fails {
            RcWebSearchAnswer::Refused {
                error_type: "down".to_owned(),
                error_message: "the backend refused".to_owned(),
            }
        } else {
            RcWebSearchAnswer::Results(vec![RcWebSearchResult {
                title: Some("Found".to_owned()),
                url: "https://example.com/".to_owned(),
                snippet: None,
            }])
        };
        Box::pin(async { answer })
    });
    let world = World::with(Some(record()), Some(backend), |_| {
        panic!("nothing is fetched")
    });
    let session = world.session().await;
    let path = session.path("/worker/web-search");
    let query = json!({"query": "q", "allowed_domains": ["a.example"], "blocked_domains": ["b.example"], "search_profile": "deep"});
    let found = world.post(&path, &session.worker, query).await;
    assert_eq!(
        found.body,
        json!({"results": [{"title": "Found", "url": "https://example.com/", "snippet": ""}]})
    );
    assert_eq!(
        asked.lock().unwrap()[0],
        RcWebSearchRequest {
            query: "q".to_owned(),
            allowed_domains: Some(vec!["a.example".to_owned()]),
            blocked_domains: Some(vec!["b.example".to_owned()]),
            search_profile: Some("deep".to_owned()),
        }
    );
    let failed = world
        .post(&path, &session.worker, json!({"query": "fail"}))
        .await;
    assert_eq!(
        failed.body,
        json!({"results": [], "error": {"error_type": "down", "error_message": "the backend refused"}})
    );
}

// What the door itself is told.

#[tokio::test]
async fn a_sessions_version_is_its_launchs_and_unknown_without_one() {
    let mut world = World::new();
    let alone = world.session().await;
    assert_eq!(world.surface.launch_version_of(&alone.id), None);
    assert!(world.asked_versions.lock().unwrap().is_empty());
    let launch = FrontDoorLaunch {
        pid: 4242,
        started_at: 7,
    };
    world.launch = Some(launch);
    let launched = world.session().await;
    let version = world.surface.launch_version_of(&launched.id);
    assert_eq!(version.as_deref(), Some("2.1.319"));
    assert_eq!(*world.asked_versions.lock().unwrap(), [launch]);
    assert_eq!(world.surface.launch_version_of("cse_unknown"), None);
}

#[tokio::test]
async fn the_observer_hears_of_named_sessions_their_workers_events_and_their_end() {
    let mut world = World::new();
    let named = world.session().await;
    world.identity = None;
    let nameless = world.session().await;
    let payload = json!({"type": "user", "uuid": "u"});
    let payload = payload.as_object().unwrap();
    let inject = |id: &str| world.surface.inject_client_event(id, payload.clone());
    assert!(inject(&named.id));
    assert!(!inject("cse_unknown"));
    world
        .write(
            &named.path("/worker/events"),
            &named.worker,
            worker_event("w1"),
        )
        .await;
    world.surface.close();
    let mut seen = world.seen.0.lock().unwrap().clone();
    assert_eq!(
        seen[..2],
        [
            format!("started {} work", named.id),
            r#"worker {"type":"assistant","uuid":"w1"}"#.to_owned()
        ]
    );
    let mut ended = seen.split_off(2);
    ended.sort();
    let mut expected = [&named, &nameless].map(|session| format!("ended {}", session.id));
    expected.sort();
    assert_eq!(ended, expected);
}
