//! What a Claude Code session is answered by a Codex login, and what that login's backend and token file are sent.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_core::codex_core::auth::{CODEX_TOKEN_URL, CodexCredentials};
use agent_shim_core::codex_core::translate::resolve_codex_config;
use agent_shim_door::codex::{
    CodexAuthError, CodexAuthFs, CodexAuthStore, CodexCliAuthPorts, CodexCliAuthStore,
    CodexProviderLookup, CodexRouteBody, CodexRoutePorts, CodexRouteResponse, CodexUpstreamPorts,
    FetchError, PooledUpstreamFetch, UpstreamFetch, UpstreamRequest, UpstreamResponse,
    create_codex_route, responses_api_target, session_id_for,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{PooledHttpClient, channel_body};
use bytes::Bytes;
use http::Method;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Notify, mpsc, watch};

const MESSAGES: &str = "/providers/codex/v1/messages";
const COUNT: &str = "/providers/codex/v1/messages/count_tokens";

type Fetched = Result<UpstreamResponse, FetchError>;

/// Answers each call in turn and keeps what it was asked.
#[derive(Default)]
struct Backend {
    answers: Mutex<VecDeque<Fetched>>,
    asked: Mutex<Vec<(String, UpstreamRequest)>>,
    /// Holds every answer back until told to give it.
    hold: Option<Arc<Notify>>,
}

impl UpstreamFetch for Backend {
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        init: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Fetched> + Send + 'a>> {
        Box::pin(async move {
            self.asked.lock().unwrap().push((url.to_owned(), init));
            if let Some(hold) = &self.hold {
                hold.notified().await;
            }
            let answer = self.answers.lock().unwrap().pop_front();
            answer.expect("the backend is not called again")
        })
    }
}

fn answer(status: u16, headers: &[(&str, &str)], body: impl Into<Bytes>) -> Fetched {
    let headers = headers.iter();
    let headers = headers.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
    Ok(UpstreamResponse::from_bytes(
        status,
        headers.collect(),
        body.into(),
    ))
}

fn stream(events: &[Value]) -> String {
    let frames = events.iter().map(|event| format!("data: {event}\n\n"));
    frames.collect()
}

fn added(index: u64, item: Value) -> Value {
    json!({"type": "response.output_item.added", "output_index": index, "item": item})
}

fn done(index: u64) -> Value {
    json!({"type": "response.output_item.done", "output_index": index})
}

fn text(index: u64, delta: &str) -> Value {
    json!({"type": "response.output_text.delta", "output_index": index, "delta": delta})
}

fn completed(status: &str) -> Value {
    let usage = json!({"input_tokens": 100, "output_tokens": 7, "input_tokens_details": {"cached_tokens": 60}});
    json!({"type": "response.completed", "response": {"id": "r", "status": status, "usage": usage}})
}

/// A turn that says hello, after reasoning that is not passed on.
fn hello() -> Vec<Value> {
    vec![
        json!({"type": "response.created", "response": {"id": "r"}}),
        added(0, json!({"type": "reasoning", "id": "rs"})),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "thinking"}),
        done(0),
        added(1, json!({"type": "message", "id": "m"})),
        text(1, "Hello"),
        text(1, ", world"),
        done(1),
        completed("completed"),
    ]
}

/// A login whose token is replaced by a refresh.
struct Login(Mutex<&'static str>);

impl CodexAuthStore for Login {
    fn current<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        let access_token = (*self.0.lock().unwrap()).to_owned();
        Box::pin(async {
            Ok(CodexCredentials {
                access_token,
                account_id: Some("acct".to_owned()),
            })
        })
    }
    fn refresh<'a>(
        &'a self,
        rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        assert_eq!(rejected, *self.0.lock().unwrap());
        *self.0.lock().unwrap() = "renewed";
        self.current()
    }
}

struct World {
    backend: Arc<Backend>,
    definition: Option<Value>,
    logs: Arc<Mutex<Vec<String>>>,
    snapshots: Arc<Mutex<Vec<Value>>>,
    client: watch::Sender<bool>,
}

impl World {
    fn new(answers: Vec<Fetched>) -> Self {
        Self {
            backend: Arc::new(Backend {
                answers: Mutex::new(answers.into()),
                ..Backend::default()
            }),
            definition: None,
            logs: Arc::default(),
            snapshots: Arc::default(),
            client: watch::Sender::new(false),
        }
    }

    fn streaming(events: &[Value]) -> Self {
        Self::new(vec![answer(200, &[], stream(events))])
    }

    async fn send(&self, path: &str, body: &str) -> CodexRouteResponse {
        let fetch = Arc::clone(&self.backend) as Arc<dyn UpstreamFetch>;
        let login = || Arc::new(Login(Mutex::new("token")));
        let cli = CodexUpstreamPorts::new(Arc::clone(&fetch), login());
        let mut sign_in = CodexUpstreamPorts::new(fetch, login());
        sign_in.target = Some(responses_api_target());
        let config = resolve_codex_config(self.definition.as_ref());
        let (logs, snapshots) = (Arc::clone(&self.logs), Arc::clone(&self.snapshots));
        let route = create_codex_route(Arc::new(CodexRoutePorts {
            codex_cli: cli,
            chatgpt_sign_in: sign_in,
            load_provider: Arc::new(move |name| {
                if name == "codex" {
                    CodexProviderLookup::Ok(config.clone())
                } else {
                    CodexProviderLookup::Err {
                        status: 404,
                        message: format!("no provider named {name}"),
                    }
                }
            }),
            write_usage_snapshot: Some(Arc::new(move |snapshot| {
                snapshots.lock().unwrap().push(snapshot.clone());
            })),
            now_ms: Arc::new(|| 1_800_000_000_000.0),
            log: Arc::new(move |line| logs.lock().unwrap().push(line.to_owned())),
        }));
        let client = self.client.subscribe();
        route.handle(&Method::POST, path, body, client).await
    }

    async fn message(&self, streamed: bool) -> (u16, String) {
        let body = json!({"model": "claude-sonnet-5-5", "stream": streamed, "messages": [{"role": "user", "content": "hi"}]});
        let answered = self.send(MESSAGES, &body.to_string()).await;
        (answered.status, read(answered.body).await)
    }

    fn logged(&self, text: &str) -> bool {
        self.logs.lock().unwrap().iter().any(|l| l.contains(text))
    }

    /// The header `name` of each request the backend was sent.
    fn sent(&self, name: &str) -> Vec<Option<String>> {
        let asked = self.backend.asked.lock().unwrap();
        let headers = asked.iter().map(|(_, request)| request.headers.get(name));
        headers.map(Option::<&String>::cloned).collect()
    }

    fn sent_body(&self) -> Value {
        let asked = self.backend.asked.lock().unwrap();
        serde_json::from_str(asked[0].1.body.as_deref().unwrap()).unwrap()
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

fn json_of(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

/// The data of the frames of `text` whose event is `name`.
fn frames(text: &str, name: &str) -> Vec<Value> {
    let named = format!("event: {name}\ndata: ");
    let data = text.split("\n\n").filter_map(|f| f.strip_prefix(&named));
    data.map(json_of).collect()
}

// A turn, streamed and whole.

#[tokio::test]
async fn a_text_turn_is_answered_without_its_reasoning_and_with_its_cached_tokens_apart() {
    let world = World::streaming(&hello());
    let (status, text) = world.message(true).await;
    assert_eq!(status, 200);
    let deltas = frames(&text, "content_block_delta");
    let said = deltas.iter().map(|d| d["delta"]["text"].as_str().unwrap());
    assert_eq!(said.collect::<String>(), "Hello, world");
    assert!(!text.contains("thinking"));
    let end = &frames(&text, "message_delta")[0];
    assert_eq!(end["delta"]["stop_reason"], "end_turn");
    assert_eq!(end["usage"]["input_tokens"], 40);
    assert_eq!(end["usage"]["cache_read_input_tokens"], 60);
    assert_eq!(frames(&text, "message_stop").len(), 1);
    assert!(world.logged("ok 0ms effort=") && world.logged("in=100 cached=60"));

    let world = World::streaming(&hello());
    let (status, text) = world.message(false).await;
    let message = json_of(&text);
    assert_eq!(
        (status, &message["model"]),
        (200, &json!("claude-sonnet-5-5"))
    );
    assert_eq!(
        message["content"],
        json!([{"type": "text", "text": "Hello, world"}])
    );
    assert_eq!(message["usage"]["output_tokens"], 7);
    assert!(world.logged("ok 0ms effort="));
}

#[tokio::test]
async fn an_answer_is_complete_though_its_last_event_has_no_blank_line_after_it() {
    for streamed in [true, false] {
        let whole = stream(&hello());
        let world = World::new(vec![answer(200, &[], whole.trim_end().to_owned())]);
        let (status, text) = world.message(streamed).await;
        assert_eq!(status, 200);
        assert!(!text.contains("without completing"), "{text}");
        assert!(world.logged("ok 0ms effort="));
    }
}

#[tokio::test]
async fn a_tool_call_keeps_its_arguments_and_a_truncated_one_has_none() {
    let turn = |arguments: &[&str], status: &str| {
        let mut events = vec![added(
            0,
            json!({"type": "function_call", "call_id": "c", "name": "Bash"}),
        )];
        events.extend(arguments.iter().map(|delta| {
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": delta})
        }));
        events.extend([done(0), completed(status)]);
        events
    };
    let world = World::streaming(&turn(&["{\"command\":", "\"ls\"}"], "completed"));
    let message = json_of(&world.message(false).await.1);
    assert_eq!(message["stop_reason"], "tool_use");
    assert_eq!(message["content"][0]["input"], json!({"command": "ls"}));
    assert_eq!(message["content"][0]["name"], "Bash");

    let world = World::streaming(&turn(&["{\"command\":"], "incomplete"));
    let message = json_of(&world.message(false).await.1);
    assert_eq!(message["content"][0]["input"], json!({}));

    let cut = World::streaming(&[
        added(0, json!({"type": "message"})),
        completed("incomplete"),
    ]);
    let message = json_of(&cut.message(false).await.1);
    assert_eq!(message["stop_reason"], "max_tokens");
}

#[tokio::test]
async fn an_empty_answer_is_one_empty_text_block() {
    let world = World::streaming(&[completed("completed")]);
    let message = json_of(&world.message(false).await.1);
    assert_eq!(message["content"], json!([{"type": "text", "text": ""}]));
}

// A turn that fails.

#[tokio::test]
async fn a_failed_turn_says_why_in_the_stream_or_as_the_answer() {
    let failed = |error: Value| json!({"type": "response.failed", "response": {"error": error}});
    for (events, status, kind, message) in [
        (
            vec![failed(json!({"message": "overloaded"}))],
            500,
            "api_error",
            "overloaded",
        ),
        (
            vec![json!({"type": "error", "error": {"message": "nested"}})],
            500,
            "api_error",
            "nested",
        ),
        (
            vec![failed(
                json!({"message": "too big", "code": "context_length_exceeded"}),
            )],
            400,
            "invalid_request_error",
            "Prompt is too long: too big",
        ),
        (
            vec![text(0, "Hel")],
            502,
            "api_error",
            "codex backend stream ended without completing",
        ),
    ] {
        let expected = json!({"type": "error", "error": {"type": kind, "message": message}});
        let (streamed, text) = World::streaming(&events).message(true).await;
        assert_eq!(streamed, 200);
        assert_eq!(frames(&text, "error"), std::slice::from_ref(&expected));
        let (whole, text) = World::streaming(&events).message(false).await;
        assert_eq!((whole, json_of(&text)), (status, expected));
    }
}

#[tokio::test]
async fn a_stream_that_breaks_is_an_error_that_names_the_break() {
    for streamed in [true, false] {
        let (sender, body) = mpsc::channel(2);
        let head = stream(&hello()[..6]);
        sender.try_send(Ok(Bytes::from(head))).unwrap();
        sender
            .try_send(Err(std::io::Error::other("reset by the backend")))
            .unwrap();
        let world = World::new(vec![Ok(UpstreamResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: channel_body(body),
        })]);
        let (_, text) = world.message(streamed).await;
        assert!(
            text.contains("stream relay failed: reset by the backend"),
            "{text}"
        );
        assert!(world.logged("stream relay failed"));
    }
}

#[tokio::test]
async fn an_unreachable_backend_is_a_502_that_names_the_failure() {
    let world = World::new(vec![Err(FetchError::Failed("refused".to_owned()))]);
    let (status, text) = world.message(true).await;
    assert_eq!(status, 502);
    assert!(
        text.contains("codex backend unreachable: refused"),
        "{text}"
    );
}

#[tokio::test]
async fn a_spent_quota_is_a_rate_limit_with_when_to_retry_and_is_recorded() {
    let refusal = r#"{"error":{"message":"limit reached","resets_in_seconds":90}}"#;
    let headers = [
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-used-percent", "100"),
        ("x-codex-primary-reset-at", "1800000090"),
    ];
    let world = World::new(vec![answer(429, &headers, refusal)]);
    let body = r#"{"model":"m","messages":[]}"#;
    let answered = world.send(MESSAGES, body).await;
    assert_eq!(answered.status, 429);
    assert_eq!(answered.headers["retry-after"], "90");
    assert_eq!(
        answered.headers["anthropic-ratelimit-unified-status"],
        "rejected"
    );
    assert_eq!(world.snapshots.lock().unwrap().len(), 1);
    let error = json_of(&read(answered.body).await);
    assert_eq!(error["error"]["type"], "rate_limit_error");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("limit reached")
    );
}

// What the backend is sent.

#[tokio::test]
async fn each_login_reaches_its_own_backend_with_its_own_headers() {
    let world = World::streaming(&hello());
    world.message(true).await;
    assert_eq!(
        world.sent("Authorization"),
        [Some("Bearer token".to_owned())]
    );
    assert_eq!(world.sent("chatgpt-account-id"), [Some("acct".to_owned())]);
    let url = world.backend.asked.lock().unwrap()[0].0.clone();
    assert_eq!(url, "https://chatgpt.com/backend-api/codex/responses");

    let mut world = World::streaming(&hello());
    world.definition = Some(json!({"kind": "codex", "login": "chatgpt-sign-in"}));
    world.message(true).await;
    assert_eq!(
        world.sent("Authorization"),
        [Some("Bearer token".to_owned())]
    );
    assert_eq!(world.sent("chatgpt-account-id"), [None]);
    let url = world.backend.asked.lock().unwrap()[0].0.clone();
    assert!(url.starts_with("https://api.openai.com/"), "{url}");
}

#[tokio::test]
async fn a_provider_s_own_settings_shape_what_is_asked() {
    let mut world = World::streaming(&hello());
    world.definition = Some(json!({"kind": "codex", "effort": "high"}));
    world.message(true).await;
    assert_eq!(world.sent_body()["reasoning"]["effort"], "high");
}

#[tokio::test]
async fn a_rejected_token_is_renewed_once_and_the_request_sent_again() {
    let expired = || answer(401, &[], "expired");
    let world = World::new(vec![expired(), answer(200, &[], stream(&hello()))]);
    assert_eq!(world.message(false).await.0, 200);
    let sent = ["Bearer token", "Bearer renewed"].map(|t| Some(t.to_owned()));
    assert_eq!(world.sent("Authorization"), sent);

    let world = World::new(vec![expired(), expired()]);
    let (status, text) = world.message(false).await;
    assert_eq!(status, 401);
    assert!(text.contains("authentication_error"), "{text}");
}

#[test]
fn a_session_id_is_the_same_for_one_user_and_fresh_for_none() {
    let fresh = || "fresh".to_owned();
    let of = |user: &str| session_id_for(Some(user), &fresh);
    assert_eq!(of("user_a"), of("user_a"));
    assert_ne!(of("user_a"), of("user_b"));
    let parts: Vec<usize> = of("user_a").split('-').map(str::len).collect();
    assert_eq!(parts, [8, 4, 4, 4, 12]);
    assert_eq!(session_id_for(None, &fresh), "fresh");
    assert_eq!(of(""), "fresh");
}

#[tokio::test]
async fn a_request_nothing_can_be_made_of_is_refused_without_calling_the_backend() {
    let world = World::new(Vec::new());
    let body = r#"{"model":"m","messages":[]}"#;
    for (path, body, status) in [
        ("/providers/none/v1/messages", body, 404),
        ("/providers/codex/v1/models", body, 404),
        (MESSAGES, "not json", 400),
        (MESSAGES, r#"{"model":"m"}"#, 400),
        (COUNT, "[]", 400),
    ] {
        assert_eq!(world.send(path, body).await.status, status, "{path} {body}");
    }
    assert!(world.backend.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tokens_are_counted_from_the_characters_sent() {
    let world = World::new(Vec::new());
    for (body, tokens) in [
        // {"messages":"xxxx"} with nothing added for what the request leaves out.
        (json!({"messages": "x".repeat(385)}), 100),
        (json!({"messages": "x".repeat(386)}), 101),
        (json!({"model": "m", "messages": "é".repeat(385)}), 100),
        // A character outside the basic plane is two.
        (json!({"messages": "\u{1f600}".repeat(192)}), 100),
    ] {
        let answered = world.send(COUNT, &body.to_string()).await;
        let counted = json_of(&read(answered.body).await);
        assert_eq!(counted["input_tokens"], tokens, "{body}");
    }
}

// A client that leaves.

#[tokio::test]
async fn a_client_that_leaves_ends_the_call_and_gets_no_error_frame() {
    let (sender, body) = mpsc::channel(1);
    let head = Bytes::from(stream(&hello()[..6]));
    sender.try_send(Ok(head)).unwrap();
    let world = World::new(vec![Ok(UpstreamResponse {
        status: 200,
        headers: BTreeMap::new(),
        body: channel_body(body),
    })]);
    let request = r#"{"model":"m","stream":true,"messages":[]}"#;
    let answered = world.send(MESSAGES, request).await;
    let CodexRouteBody::Stream(mut frames) = answered.body else {
        panic!("a stream is answered as one");
    };
    frames.recv().await.unwrap();
    world.client.send_replace(true);
    let mut rest = String::new();
    while let Some(frame) = frames.recv().await {
        rest.push_str(&frame);
    }
    assert!(!rest.contains("event: error"), "{rest}");
    sender.closed().await;

    let world = World::new(vec![Err(FetchError::Aborted("gone".to_owned()))]);
    world.client.send_replace(true);
    assert_eq!(world.message(false).await.0, 499);
}

// How long the backend may take.

#[tokio::test(start_paused = true)]
async fn a_backend_that_never_answers_is_asked_twice_and_then_given_up() {
    let mut world = World::new(Vec::new());
    world.backend = Arc::new(Backend {
        hold: Some(Arc::default()),
        ..Backend::default()
    });
    let (status, text) = world.message(false).await;
    assert_eq!(status, 502);
    assert!(text.contains("did not arrive within 15000ms"), "{text}");
    assert_eq!(world.backend.asked.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn the_time_allowed_covers_the_body_as_well_as_the_head() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request).await;
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nbegun";
        socket.write_all(head).await.unwrap();
        // Says nothing more, and stays open.
        let _ = socket.read(&mut request).await;
    });
    let dialer = DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        Arc::new(DoorLookup::with_custom_resolver(|_| async {
            Ok(vec![std::net::Ipv4Addr::LOCALHOST])
        })),
    );
    let fetch = PooledUpstreamFetch::new(Arc::new(PooledHttpClient::new(Arc::new(dialer))));
    let url = format!("http://127.0.0.1:{port}/");
    let request = UpstreamRequest {
        method: Method::GET,
        headers: BTreeMap::new(),
        body: None,
        timeout_ms: Some(300),
        abort: None,
    };
    let answered = fetch.fetch(&url, request).await.unwrap();
    let read = tokio::time::timeout(Duration::from_secs(10), answered.body.collect());
    let late = read.await.expect("the body ends").unwrap_err();
    assert!(late.to_string().contains("timed out after 300ms"), "{late}");
}

// The Codex CLI's own token file.

#[derive(Default)]
struct Files {
    auth: Mutex<String>,
    refuses_writes: bool,
}

impl CodexAuthFs for Files {
    fn read(&self, _: &Path) -> Result<Option<String>, String> {
        let auth = self.auth.lock().unwrap().clone();
        Ok((!auth.is_empty()).then_some(auth))
    }
    fn write_private(&self, file: &Path, contents: &str) -> Result<(), String> {
        assert!(file.to_string_lossy().ends_with(".tmp"));
        if self.refuses_writes {
            return Err("the disk is full".to_owned());
        }
        contents.clone_into(&mut self.auth.lock().unwrap());
        Ok(())
    }
    fn rename(&self, _: &Path, _: &Path) -> Result<(), String> {
        Ok(())
    }
}

const SIGNED_IN: &str = r#"{"tokens":{"access_token":"old","refresh_token":"rt-1","account_id":"acct"},"kept":{"by":"the CLI"}}"#;

fn store(backend: &Arc<Backend>, files: &Arc<Files>) -> Arc<CodexCliAuthStore> {
    Arc::new(CodexCliAuthStore::new(
        PathBuf::from("/codex/auth.json"),
        CodexCliAuthPorts {
            fs: Arc::clone(files) as Arc<dyn CodexAuthFs>,
            fetch: Arc::clone(backend) as Arc<dyn UpstreamFetch>,
            now_ms: Arc::new(|| 1_800_000_000_000.0),
            temp_suffix: "t".to_owned(),
        },
    ))
}

fn files(auth: &str) -> Arc<Files> {
    Arc::new(Files {
        auth: Mutex::new(auth.to_owned()),
        refuses_writes: false,
    })
}

fn granting(answer: Fetched) -> Arc<Backend> {
    Arc::new(Backend {
        answers: Mutex::new([answer].into()),
        ..Backend::default()
    })
}

fn grant() -> Fetched {
    answer(200, &[], r#"{"access_token":"new","refresh_token":"rt-2"}"#)
}

#[tokio::test]
async fn a_renewed_token_is_stored_before_it_is_used_with_all_else_kept() {
    let (backend, files) = (granting(grant()), files(SIGNED_IN));
    let renewed = store(&backend, &files).refresh("old").await.unwrap();
    assert_eq!(renewed.access_token, "new");
    assert_eq!(renewed.account_id.as_deref(), Some("acct"));
    let stored = json_of(&files.auth.lock().unwrap());
    assert_eq!(stored["tokens"]["refresh_token"], "rt-2");
    assert_eq!(stored["kept"]["by"], "the CLI");
    let asked = backend.asked.lock().unwrap();
    assert_eq!(asked[0].0, CODEX_TOKEN_URL);
    assert!(asked[0].1.body.as_ref().unwrap().contains("rt-1"));
}

#[tokio::test]
async fn a_token_that_cannot_be_stored_is_not_handed_out() {
    let files = Arc::new(Files {
        auth: Mutex::new(SIGNED_IN.to_owned()),
        refuses_writes: true,
    });
    let refused = store(&granting(grant()), &files).refresh("old").await;
    assert_eq!(refused.unwrap_err().0, "the disk is full");
    assert_eq!(*files.auth.lock().unwrap(), SIGNED_IN);
}

#[tokio::test]
async fn a_login_changed_by_the_cli_is_used_as_it_now_stands() {
    let other = SIGNED_IN.replace("\"old\"", "\"other\"");
    // Already replaced: nothing is asked for.
    let backend = Arc::new(Backend::default());
    let found = store(&backend, &files(&other)).refresh("old").await;
    assert_eq!(found.unwrap().access_token, "other");

    // Replaced or removed while the renewal was under way, granted or refused.
    for (granted, now, outcome) in [
        (true, other.as_str(), Ok("other")),
        (false, other.as_str(), Ok("other")),
        (true, "{\"tokens\":{}}", Err("changed during refresh")),
        (false, SIGNED_IN, Err("HTTP 400")),
    ] {
        let hold = Arc::new(Notify::new());
        let refused = answer(400, &[], "invalid_grant");
        let backend = Arc::new(Backend {
            answers: Mutex::new([if granted { grant() } else { refused }].into()),
            hold: Some(Arc::clone(&hold)),
            ..Backend::default()
        });
        let files = files(SIGNED_IN);
        let store = store(&backend, &files);
        let (renewed, ()) = tokio::join!(store.refresh("old"), async {
            while backend.asked.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            now.clone_into(&mut files.auth.lock().unwrap());
            hold.notify_one();
        });
        match (renewed, outcome) {
            (Ok(renewed), Ok(expected)) => assert_eq!(renewed.access_token, expected),
            (Err(refused), Err(expected)) => {
                assert!(refused.0.contains(expected), "{}", refused.0);
                assert!(!refused.0.contains("rt-1"));
            }
            (renewed, _) => panic!("{granted} {now}: {renewed:?}"),
        }
        assert_eq!(*files.auth.lock().unwrap(), now);
    }
}

#[tokio::test]
async fn a_renewal_outlives_the_request_that_asked_for_it() {
    let hold = Arc::new(Notify::new());
    let backend = Arc::new(Backend {
        answers: Mutex::new([grant()].into()),
        hold: Some(Arc::clone(&hold)),
        ..Backend::default()
    });
    let files = files(SIGNED_IN);
    let store = store(&backend, &files);
    let asking = Arc::clone(&store);
    let request = tokio::spawn(async move { asking.refresh("old").await });
    while backend.asked.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    request.abort();
    request.await.unwrap_err();
    hold.notify_one();
    // The endpoint has spent the old refresh token, so the one it gave in its place must be kept.
    let renewed = store.refresh("old").await.unwrap();
    assert_eq!(renewed.access_token, "new");
    assert!(files.auth.lock().unwrap().contains("rt-2"));
    assert_eq!(backend.asked.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_login_that_cannot_be_renewed_says_what_to_do() {
    let backend = Arc::new(Backend::default());
    for (auth, expected) in [
        ("", "run `codex login` first"),
        (r#"{"tokens":{"access_token":"old"}}"#, "no refresh token"),
        ("{ not json", "auth.json"),
    ] {
        let refused = store(&backend, &files(auth)).refresh("old").await;
        let refused = refused.unwrap_err().0;
        assert!(refused.contains(expected), "{refused}");
    }
    // A login that has only its refresh token is renewed on first use.
    let only_refresh = files(r#"{"tokens":{"refresh_token":"rt-1"}}"#);
    let first = store(&granting(grant()), &only_refresh).current().await;
    assert_eq!(first.unwrap().access_token, "new");
}
