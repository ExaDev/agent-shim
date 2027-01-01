//! What a Claude Code session is answered by an Antigravity provider, over its cloud backend and over a local agent.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::antigravity_core::translate::resolve_antigravity_config;
use agent_shim_core::credentials::CredentialTarget;
use agent_shim_door::antigravity::{
    AcpConnection, AntigravityProviderLookup, AntigravityRoute, AntigravityRoutePorts,
    create_antigravity_route,
};
use agent_shim_door::codex::{
    CodexRouteBody, CodexRouteResponse, FetchError, UpstreamFetch, UpstreamRequest,
    UpstreamResponse,
};
use agent_shim_net::http_client::channel_body;
use bytes::Bytes;
use http::Method;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

const NOW_MS: u64 = 1_800_000_000_000;
const SPENT_UNTIL: &str = "2027-01-15T11:00:00.000Z";
const SPENT_UNTIL_MS: u64 = NOW_MS + 3 * 3_600_000;
/// The first two models a Haiku request is given.
const FIRST: &str = "gemini-3.8-flash-low";
const SECOND: &str = "gemini-4-argon-low";

type Fetched = Result<UpstreamResponse, FetchError>;

type Answer = dyn Fn(&str, &UpstreamRequest) -> Option<Fetched> + Send + Sync;

/// Answers each request by the model it asks for.
struct Cloud {
    answer: Box<Answer>,
    asked: Mutex<Vec<String>>,
}

impl UpstreamFetch for Cloud {
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        init: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Fetched> + Send + 'a>> {
        let model = url.split("/models/").nth(1).unwrap().split(':').next();
        let model = model.unwrap().to_owned();
        // The time allowed is the call's own affair: a long answer is not cut short.
        assert_eq!(init.timeout_ms, None);
        let answer = (self.answer)(&model, &init);
        self.asked.lock().unwrap().push(model);
        Box::pin(async {
            match answer {
                Some(answer) => answer,
                None => std::future::pending().await,
            }
        })
    }
}

fn answer(status: u16, body: impl Into<Bytes>) -> Option<Fetched> {
    let body = UpstreamResponse::from_bytes(status, BTreeMap::new(), body.into());
    Some(Ok(body))
}

fn chunk(text: &str, finish: Option<&str>) -> Value {
    json!({"candidates": [{"content": {"parts": [{"text": text}]}, "finishReason": finish}]})
}

fn ok() -> Option<Fetched> {
    answer(200, format!("data: {}\n\n", chunk("ok", Some("STOP"))))
}

fn refusal(reason: &str, model: &str) -> Option<Fetched> {
    let metadata = if reason == "QUOTA_EXHAUSTED" {
        json!({"model": model, "quotaResetTimeStamp": SPENT_UNTIL})
    } else {
        json!({"model": model})
    };
    let details = json!([{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason, "domain": "cloudcode-pa.googleapis.com", "metadata": metadata}]);
    let error = json!({"code": 429, "message": "Individual quota reached.", "status": "RESOURCE_EXHAUSTED", "details": details});
    answer(429, json!({ "error": error }).to_string())
}

struct World {
    route: AntigravityRoute,
    cloud: Arc<Cloud>,
    now: Arc<AtomicU64>,
    client: watch::Sender<bool>,
}

impl World {
    fn cloud(
        answer: impl Fn(&str, &UpstreamRequest) -> Option<Fetched> + Send + Sync + 'static,
    ) -> Self {
        let definition = json!({"kind": "antigravity", "mode": "cloud", "cloud": {"endpoint": "https://models.example"}});
        Self::new(definition, answer, None)
    }

    fn new(
        definition: Value,
        answer: impl Fn(&str, &UpstreamRequest) -> Option<Fetched> + Send + Sync + 'static,
        agent: Option<Agent>,
    ) -> Self {
        let cloud = Arc::new(Cloud {
            answer: Box::new(answer),
            asked: Mutex::default(),
        });
        let now = Arc::new(AtomicU64::new(NOW_MS));
        let clock = Arc::clone(&now);
        let mut ports = AntigravityRoutePorts::new(
            Arc::new(move |name| {
                let found = (name == "ag").then(|| resolve_antigravity_config(Some(&definition)));
                Box::pin(async move {
                    found.map_or_else(
                        || AntigravityProviderLookup::Err {
                            status: 404,
                            message: "no such provider".to_owned(),
                        },
                        |config| AntigravityProviderLookup::Ok {
                            config,
                            token: "key".to_owned(),
                            target: CredentialTarget::Bearer,
                        },
                    )
                })
            }),
            Arc::clone(&cloud) as Arc<dyn UpstreamFetch>,
        );
        #[allow(clippy::cast_precision_loss)]
        let now_ms = move || clock.load(Ordering::SeqCst) as f64;
        ports.now_ms = Arc::new(now_ms);
        if let Some(agent) = agent {
            ports.local_connector = Some(Arc::new(move |_| {
                let agent: Box<dyn AcpConnection> = Box::new(agent.clone());
                Box::pin(async { Ok(agent) })
            }));
        }
        Self {
            route: create_antigravity_route(Arc::new(ports)),
            cloud,
            now,
            client: watch::Sender::new(false),
        }
    }

    async fn ask(&self, session: &str, streamed: bool) -> CodexRouteResponse {
        let body = json!({"model": "claude-haiku-5-5", "max_tokens": 1024, "stream": streamed, "metadata": {"user_id": session}, "messages": [{"role": "user", "content": "Hi"}]});
        self.send("/providers/ag/v1/messages", &body.to_string())
            .await
    }

    async fn send(&self, path: &str, body: &str) -> CodexRouteResponse {
        let client = self.client.subscribe();
        self.route.handle(&Method::POST, path, body, client).await
    }

    /// The models asked for since this was last called.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.cloud.asked.lock().unwrap())
    }
}

async fn read(body: CodexRouteBody) -> String {
    match body {
        CodexRouteBody::Text(text) => text,
        CodexRouteBody::Stream(mut frames) => {
            let mut text = String::new();
            while let Some(frame) = frames.recv().await {
                text.push_str(&frame);
            }
            text
        }
    }
}

// A model whose allowance is spent.

#[tokio::test]
async fn a_spent_model_is_passed_over_until_its_allowance_lifts() {
    let now = Arc::new(Mutex::new(None::<Arc<AtomicU64>>));
    let clock = Arc::clone(&now);
    let world = World::cloud(move |model, _| {
        let now = clock
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .load(Ordering::SeqCst);
        if model == FIRST && now < SPENT_UNTIL_MS {
            refusal("QUOTA_EXHAUSTED", model)
        } else {
            ok()
        }
    });
    *now.lock().unwrap() = Some(Arc::clone(&world.now));

    let moved = world.ask("one", false).await;
    assert_eq!(moved.status, 200);
    assert_eq!(moved.requested_model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(world.asked(), [FIRST, SECOND]);
    assert_eq!(world.ask("one", false).await.status, 200);
    assert_eq!(world.asked(), [SECOND]);

    world.now.store(SPENT_UNTIL_MS + 1, Ordering::SeqCst);
    world.ask("two", false).await;
    assert_eq!(world.asked(), [FIRST]);
}

#[tokio::test]
async fn a_request_every_model_refuses_asks_each_once_and_says_when_one_returns() {
    let world = World::cloud(|model, _| refusal("QUOTA_EXHAUSTED", model));
    let refused = world.ask("one", true).await;
    assert_eq!(refused.status, 429);
    let asked = world.asked();
    let mut each = asked.clone();
    each.sort();
    each.dedup();
    assert!(asked.len() > 1 && each.len() == asked.len(), "{asked:?}");
    let header = |name: &str| refused.headers[name].clone();
    assert_eq!(header("anthropic-ratelimit-unified-status"), "rejected");
    assert!(header("retry-after").parse::<u64>().unwrap() > 0);
    let error = read(refused.body).await;
    assert!(error.contains("rate_limit_error"), "{error}");
}

#[tokio::test]
async fn a_throttle_is_not_a_spent_allowance() {
    let world = World::cloud(|model, _| refusal("RATE_LIMIT_EXCEEDED", model));
    let refused = world.ask("one", false).await;
    assert_eq!(refused.status, 429);
    assert_eq!(world.asked(), [FIRST]);
    assert!(refused.headers.contains_key("retry-after"));
}

// What the backend answers.

#[tokio::test]
async fn one_answer_reaches_a_client_that_streams_and_one_that_does_not() {
    let world = World::cloud(|_, _| {
        let pieces = [chunk("Hello", None), chunk(", world", Some("MAX_TOKENS"))];
        let wrapped = pieces.map(|piece| format!("data: {}\n", json!({ "response": piece })));
        // The last line ends without a newline.
        answer(200, wrapped.concat().trim_end().to_owned())
    });
    let streamed = read(world.ask("one", true).await.body).await;
    assert!(streamed.contains("Hello") && streamed.contains(", world"));
    assert!(
        streamed.contains(r#""stop_reason":"max_tokens""#),
        "{streamed}"
    );
    assert_eq!(streamed.matches("event: message_stop").count(), 1);

    let whole = read(world.ask("one", false).await.body).await;
    let whole: Value = serde_json::from_str(&whole).unwrap();
    assert_eq!(whole["content"][0]["text"], "Hello, world");
    assert_eq!(whole["stop_reason"], "max_tokens");
}

#[tokio::test]
async fn a_request_nothing_can_be_made_of_is_refused_without_calling_the_backend() {
    let world = World::cloud(|_, _| panic!("the backend is not called"));
    let body = r#"{"model":"m","messages":[]}"#;
    for (path, body, status) in [
        ("/v1/messages", body, 404),
        ("/providers/none/v1/messages", body, 404),
        ("/providers/ag/v1/messages", "{ not json", 400),
        ("/providers/ag/v1/messages", r#"{"messages":7}"#, 400),
    ] {
        assert_eq!(world.send(path, body).await.status, status, "{path} {body}");
    }
}

#[tokio::test]
async fn an_error_of_the_backend_keeps_its_status_and_a_failed_call_is_a_502() {
    let refused = World::cloud(|_, _| answer(503, "overloaded"));
    let refused = refused.ask("one", true).await;
    assert_eq!(refused.status, 503);
    assert!(read(refused.body).await.contains("overloaded"));

    let failed = World::cloud(|_, _| Some(Err(FetchError::Failed("reset".to_owned()))));
    let failed = failed.ask("one", true).await;
    assert_eq!(failed.status, 502);
    assert!(read(failed.body).await.contains("reset"));
}

// How long the backend may take.

/// A world whose backend says `first` and then only what the returned sender sends.
fn slow() -> (World, mpsc::Sender<std::io::Result<Bytes>>) {
    let (sender, body) = mpsc::channel(4);
    let body = Mutex::new(Some(body));
    let world = World::cloud(move |_, _| {
        Some(Ok(UpstreamResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: channel_body(body.lock().unwrap().take().unwrap()),
        }))
    });
    (world, sender)
}

fn line(piece: &Value) -> std::io::Result<Bytes> {
    Ok(Bytes::from(format!("data: {piece}\n\n")))
}

#[tokio::test(start_paused = true)]
async fn an_answer_may_take_any_time_that_is_not_silence() {
    let (world, backend) = slow();
    tokio::spawn(async move {
        for _ in 0..4 {
            backend.send(line(&chunk("still ", None))).await.unwrap();
            tokio::time::sleep(Duration::from_secs(200)).await;
        }
        let last = line(&chunk("here", Some("STOP")));
        backend.send(last).await.unwrap();
    });
    let text = read(world.ask("one", true).await.body).await;
    assert!(text.contains("here") && !text.contains("event: error"));
}

#[tokio::test(start_paused = true)]
async fn a_backend_that_falls_silent_is_given_up() {
    let (world, backend) = slow();
    backend.send(line(&chunk("begun", None))).await.unwrap();
    let text = read(world.ask("one", true).await.body).await;
    assert!(
        text.contains("begun") && text.contains("event: error"),
        "{text}"
    );

    let silent = World::cloud(|_, _| None);
    assert_eq!(silent.ask("one", true).await.status, 502);
}

// A local agent.

/// An agent that answers a prompt with `lines` and then says nothing until it is closed.
#[derive(Clone, Default)]
struct Agent {
    lines: Arc<Mutex<Vec<String>>>,
    sent: Arc<Mutex<Vec<Value>>>,
    refuses: bool,
    closed: watch::Sender<bool>,
}

impl AcpConnection for Agent {
    fn send<'a>(
        &'a self,
        message: Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        self.sent.lock().unwrap().push(message);
        Box::pin(async {
            if self.refuses {
                Err("broken pipe".to_owned())
            } else {
                Ok(())
            }
        })
    }
    fn next_line<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async {
            let line = {
                let mut lines = self.lines.lock().unwrap();
                (!lines.is_empty()).then(|| lines.remove(0))
            };
            match line {
                Some(line) => Some(line),
                None => std::future::pending().await,
            }
        })
    }
    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        self.closed.send_replace(true);
        Box::pin(async {})
    }
}

impl Agent {
    async fn is_closed(&self) {
        let mut closed = self.closed.subscribe();
        let closing = closed.wait_for(|closed| *closed);
        let closed = tokio::time::timeout(Duration::from_secs(5), closing).await;
        drop(closed.expect("the agent's connection is closed"));
    }
}

fn local(agent: &Agent) -> World {
    let definition = json!({"kind": "antigravity", "mode": "local"});
    World::new(
        definition,
        |_, _| panic!("the cloud is not called"),
        Some(agent.clone()),
    )
}

#[tokio::test]
async fn a_local_agent_is_prompted_and_let_go_once_its_answer_is_complete() {
    let agent = Agent::default();
    *agent.lines.lock().unwrap() = vec![
        json!({"jsonrpc": "2.0", "id": 1, "result": {"sessionId": "s"}}).to_string(),
        "not json".to_owned(),
        json!({"method": "agent/messageChunk", "params": {"chunk": chunk("Hello", None)}})
            .to_string(),
        json!({"method": "session/update", "params": {"delta": {"text": " there"}, "finishReason": "end_turn"}})
            .to_string(),
    ];
    let world = local(&agent);
    let text = read(world.ask("one", true).await.body).await;
    assert!(text.contains("Hello") && text.contains(" there"), "{text}");
    assert!(text.contains(r#""stop_reason":"end_turn""#));
    let methods: Vec<Value> = {
        let sent = agent.sent.lock().unwrap();
        sent.iter().map(|m| m["method"].clone()).collect()
    };
    assert_eq!(methods, ["initialize", "session/prompt"]);
    agent.is_closed().await;
}

#[tokio::test]
async fn a_local_agent_is_let_go_when_its_client_leaves_or_it_cannot_be_prompted() {
    let agent = Agent::default();
    *agent.lines.lock().unwrap() =
        vec![json!({"params": {"chunk": chunk("begun", None)}}).to_string()];
    let world = local(&agent);
    let answered = world.ask("one", true).await;
    world.client.send_replace(true);
    agent.is_closed().await;
    drop(answered);

    let broken = Agent {
        refuses: true,
        ..Agent::default()
    };
    let failed = local(&broken).ask("one", true).await;
    assert_eq!(failed.status, 502);
    broken.is_closed().await;
}
