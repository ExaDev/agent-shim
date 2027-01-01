//! What the door records of a response it has passed on: who asked, what served it, how it ended and what it cost, and nothing the conversation holds.
#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_door::pipeline::{ResponseObserver, ResponseOutcome, RoutedResponseEvent};
use agent_shim_door::route::{ModelChoice, SessionIdentity};
use agent_shim_door::usage_middleware::{UsageMiddlewareDeps, create_usage_middleware};
use miniz_oxide::deflate::{compress_to_vec, compress_to_vec_zlib};
use serde_json::{Value, json};

/// 2026-01-15T12:00:00.000Z
const RECEIVED_AT: u64 = 1_768_478_400_000;
const HEAD_DELAY_MS: u64 = 120;
const BODY_DELAY_MS: u64 = 800;
const SECRET_PROMPT: &str = "the user's confidential prompt text";
const SECRET_REPLY: &str = "the model's confidential reply text";
const TOKEN: &str = "made-up-token";
const SSE: (&str, &str) = ("content-type", "text/event-stream; charset=utf-8");
const JSON: (&str, &str) = ("content-type", "application/json");
/// `{"model":"claude-json-test","usage":{"output_tokens":9}}` as Node.js compresses it with Brotli.
const BROTLI: &[u8] =
    b"\x8b\x1b\x80{\"model\":\"claude-json-test\",\"usage\":{\"output_tokens\":9}}\x03";

fn headers(given: &[(&str, &str)]) -> BTreeMap<String, String> {
    given
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

fn event(given: &[(&str, &str)]) -> RoutedResponseEvent {
    RoutedResponseEvent {
        route: "passthrough".to_owned(),
        method: "POST".to_owned(),
        path: "/v1/messages".to_owned(),
        served_path: "/v1/messages".to_owned(),
        received_at: RECEIVED_AT,
        via_headroom: false,
        lineage: None,
        model_choice: None,
        requested_model: None,
        client_session_id: None,
        request_class: None,
        session: SessionIdentity {
            identity: Some("work".to_owned()),
            session_id: Some("session-1".to_owned()),
            ..SessionIdentity::default()
        },
        status: 200,
        headers: headers(given),
    }
}

fn sse(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn message_start(model: &str) -> String {
    sse(
        "message_start",
        &json!({ "type": "message_start", "message": { "id": "msg_1", "model": model, "content": [], "usage": { "input_tokens": 25, "cache_read_input_tokens": 4 } } }),
    )
}

fn text_delta(text: &str) -> String {
    sse(
        "content_block_delta",
        &json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": text } }),
    )
}

/// A whole streamed answer whose text is `text`.
fn stream(text: &str) -> String {
    [
        message_start("claude-sonnet-test"),
        text_delta(text),
        sse(
            "message_delta",
            &json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 42 } }),
        ),
        sse("message_stop", &json!({ "type": "message_stop" })),
    ]
    .concat()
}

fn stream_usage() -> Value {
    json!({ "inputTokens": 25, "cacheReadInputTokens": 4, "outputTokens": 42 })
}

/// The gzip file of `body`, whose trailer the door does not check.
fn gzip(body: &str) -> Vec<u8> {
    let mut file = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    file.extend(compress_to_vec(body.as_bytes(), 6));
    file.extend([0; 8]);
    file
}

/// The observer with a clock it reads and what it recorded and logged.
struct World {
    observe: ResponseObserver,
    clock: Arc<AtomicU64>,
    records: Arc<Mutex<Vec<Value>>>,
    logged: Arc<Mutex<Vec<String>>>,
}

fn world() -> World {
    let clock = Arc::new(AtomicU64::new(RECEIVED_AT));
    let records = Arc::new(Mutex::new(Vec::new()));
    let logged = Arc::new(Mutex::new(Vec::new()));
    let (now, kept, log) = (
        Arc::clone(&clock),
        Arc::clone(&records),
        Arc::clone(&logged),
    );
    World {
        observe: create_usage_middleware(UsageMiddlewareDeps {
            record: Arc::new(move |record, _| {
                kept.lock().unwrap().push(record.to_json());
                Ok(())
            }),
            now: Arc::new(move || now.load(Ordering::SeqCst)),
            log: Arc::new(move |line| log.lock().unwrap().push(line.to_owned())),
        }),
        clock,
        records,
        logged,
    }
}

impl World {
    /// The one record of `event` answered with `chunks`, its head and its end each after their delay.
    fn follow(
        &self,
        event: &RoutedResponseEvent,
        chunks: &[&[u8]],
        outcome: ResponseOutcome,
    ) -> Value {
        self.clock
            .store(RECEIVED_AT + HEAD_DELAY_MS, Ordering::SeqCst);
        let mut body = (self.observe)(event).expect("the body is followed");
        for chunk in chunks {
            body.chunk(chunk);
        }
        self.clock
            .store(RECEIVED_AT + BODY_DELAY_MS, Ordering::SeqCst);
        body.end(outcome);
        let records = std::mem::take(&mut *self.records.lock().unwrap());
        assert_eq!(records.len(), 1, "{records:?}");
        records[0].clone()
    }
}

/// The record of `event` answered whole with `body`.
fn recorded(event: &RoutedResponseEvent, body: &[u8]) -> Value {
    world().follow(event, &[body], ResponseOutcome::Completed)
}

#[test]
fn a_streamed_answer_is_recorded_with_its_head_model_and_tokens() {
    assert_eq!(
        recorded(&event(&[SSE]), stream(SECRET_REPLY).as_bytes()),
        json!({
            "schemaVersion": 1,
            "at": "2026-01-15T12:00:00.000Z",
            "identity": "work",
            "provider": "anthropic",
            "sessionId": "session-1",
            "viaHeadroom": false,
            "route": "passthrough",
            "method": "POST",
            "endpoint": "/v1/messages",
            "model": "claude-sonnet-test",
            "status": 200,
            "latencyMs": HEAD_DELAY_MS,
            "durationMs": BODY_DELAY_MS,
            "outcome": "completed",
            "usage": stream_usage(),
        })
    );
}

#[test]
fn what_the_request_carried_is_recorded_only_when_it_carried_it() {
    let body = stream(SECRET_REPLY);
    let bare = recorded(&event(&[SSE]), body.as_bytes());
    for absent in [
        "requestClass",
        "clientSessionId",
        "project",
        "requestedModel",
        "candidateProviders",
        "requestId",
    ] {
        assert_eq!(bare.get(absent), None, "{absent}");
    }
    let mut full = event(&[SSE, ("request-id", "req-1")]);
    full.request_class = Some("auxiliary".to_owned());
    full.client_session_id = Some("conversation-1".to_owned());
    full.session.project_id = Some("repo-root".to_owned());
    full.via_headroom = true;
    let full = recorded(&full, body.as_bytes());
    for (name, value) in [
        ("requestClass", json!("auxiliary")),
        ("clientSessionId", json!("conversation-1")),
        ("sessionId", json!("session-1")),
        ("project", json!("repo-root")),
        ("viaHeadroom", json!(true)),
        ("requestId", json!("req-1")),
    ] {
        assert_eq!(full[name], value, "{name}");
    }

    let mut anonymous = event(&[SSE]);
    anonymous.session = SessionIdentity {
        headroom: true,
        ..SessionIdentity::default()
    };
    let anonymous = recorded(&anonymous, body.as_bytes());
    assert_eq!(anonymous.get("identity"), None);
    assert_eq!(anonymous.get("sessionId"), None);
    // Whether headroom carried the request is the request's fact, not the session's.
    assert_eq!(anonymous["viaHeadroom"], false);
}

#[test]
fn a_request_is_recorded_under_the_provider_that_served_it() {
    for (served, launched_on, provider) in [
        ("/v1/messages", None, "anthropic"),
        ("/v1/messages", Some("antigravity"), "antigravity"),
        ("/providers/z/v1/messages", None, "z"),
        ("/providers/codex/v1/messages", Some("router"), "codex"),
    ] {
        let mut event = event(&[SSE]);
        event.served_path = served.to_owned();
        event.session.provider = launched_on.map(str::to_owned);
        let record = recorded(&event, b"");
        assert_eq!(record["provider"], provider, "{served} {launched_on:?}");
        assert_eq!(record["endpoint"], "/v1/messages", "{served}");
    }
}

#[test]
fn a_stream_cut_anywhere_is_read_whole() {
    let body = stream("naïve café reply");
    for cut in 1..body.len() {
        let (first, second) = body.as_bytes().split_at(cut);
        let record = world().follow(&event(&[SSE]), &[first, second], ResponseOutcome::Completed);
        assert_eq!(record["usage"], stream_usage(), "{cut}");
        assert_eq!(record["model"], "claude-sonnet-test", "{cut}");
    }
}

#[test]
fn an_answer_cut_short_is_recorded_with_what_had_arrived() {
    let whole = gzip(&stream(SECRET_REPLY));
    let start = message_start("claude-sonnet-test");
    let record = world().follow(
        &event(&[SSE]),
        &[start.as_bytes()],
        ResponseOutcome::Aborted,
    );
    assert_eq!(record["outcome"], "aborted");
    assert_eq!(record["model"], "claude-sonnet-test");
    assert_eq!(
        record["usage"],
        json!({ "inputTokens": 25, "cacheReadInputTokens": 4 })
    );
    assert_eq!(record["durationMs"], BODY_DELAY_MS);

    let world = world();
    let record = world.follow(
        &event(&[SSE, ("content-encoding", "gzip")]),
        &[&whole[..10]],
        ResponseOutcome::Aborted,
    );
    assert_eq!(record["outcome"], "aborted");
    assert!(world.logged.lock().unwrap().is_empty());
}

#[test]
fn a_json_answer_is_read_past_a_usage_its_content_holds() {
    let body = json!({
        "id": "msg_1",
        "model": "claude-json-test",
        "content": [{ "type": "text", "text": SECRET_REPLY, "usage": { "input_tokens": 999 } }],
        "usage": { "input_tokens": 11, "output_tokens": 6 },
    })
    .to_string();
    let (first, second) = body.as_bytes().split_at(30);
    let record = world().follow(
        &event(&[
            ("Content-Type", "Application/JSON"),
            ("Request-Id", "req-abc"),
        ]),
        &[first, second],
        ResponseOutcome::Completed,
    );
    assert_eq!(record["model"], "claude-json-test");
    assert_eq!(
        record["usage"],
        json!({ "inputTokens": 11, "outputTokens": 6 })
    );
    assert_eq!(record["requestId"], "req-abc");
}

#[test]
fn a_compressed_answer_is_read_from_a_copy_however_it_is_cut() {
    let compressed = gzip(&stream(SECRET_REPLY));
    for cut in 1..compressed.len() {
        let (first, second) = compressed.split_at(cut);
        let record = world().follow(
            &event(&[SSE, ("content-encoding", "gzip")]),
            &[first, second],
            ResponseOutcome::Completed,
        );
        assert_eq!(record["usage"], stream_usage(), "{cut}");
    }
    let json = r#"{"model":"claude-json-test","usage":{"output_tokens":9}}"#;
    let deflated = compress_to_vec_zlib(json.as_bytes(), 6);
    for (coding, body) in [("deflate", deflated.as_slice()), ("br", BROTLI)] {
        let record = recorded(&event(&[JSON, ("content-encoding", coding)]), body);
        assert_eq!(record["usage"], json!({ "outputTokens": 9 }), "{coding}");
    }
}

#[test]
fn an_answer_that_unpacks_to_far_more_than_it_was_sent_as_is_read_to_its_end() {
    let body = stream(&"a".repeat(1_000_000));
    for (coding, compressed) in [
        ("gzip", gzip(&body)),
        ("deflate", compress_to_vec_zlib(body.as_bytes(), 6)),
    ] {
        let record = recorded(&event(&[SSE, ("content-encoding", coding)]), &compressed);
        assert_eq!(record["usage"], stream_usage(), "{coding}");
    }
}

#[test]
fn an_answer_that_cannot_be_read_is_recorded_from_its_head_alone() {
    let body = stream(SECRET_REPLY);
    let html = ("content-type", "text/html");
    for (given, body, told) in [
        (
            vec![SSE, ("content-encoding", "gzip")],
            b"this is not gzip data at all".as_slice(),
            true,
        ),
        (
            vec![SSE, ("content-encoding", "zstd")],
            body.as_bytes(),
            false,
        ),
        (vec![html], body.as_bytes(), false),
    ] {
        let world = world();
        let mut event = event(&given);
        event.status = 502;
        let record = world.follow(&event, &[body], ResponseOutcome::Completed);
        assert_eq!(record["status"], 502, "{given:?}");
        assert_eq!(record.get("usage"), None, "{given:?}");
        assert_eq!(record.get("model"), None, "{given:?}");
        let logged = world.logged.lock().unwrap();
        let expected = "usage: could not decompress the body of passthrough";
        assert_eq!(
            logged.iter().any(|line| line.starts_with(expected)),
            told,
            "{given:?}: {logged:?}"
        );
    }
}

#[test]
fn a_clock_that_steps_back_gives_no_negative_time() {
    let world = world();
    let mut body = (world.observe)(&event(&[SSE])).expect("followed");
    world
        .clock
        .store(RECEIVED_AT - HEAD_DELAY_MS, Ordering::SeqCst);
    body.end(ResponseOutcome::Completed);
    assert_eq!(world.records.lock().unwrap()[0]["durationMs"], 0);
}

#[test]
fn a_refusal_keeps_its_quota_headers_and_says_what_kind_it_was() {
    let error = |message: &str| json!({ "type": "error", "error": { "type": "rate_limit_error", "message": message } });
    let bearer = format!("Bearer {TOKEN}");
    let mut spent = event(&[
        JSON,
        ("retry-after", "30"),
        ("anthropic-ratelimit-unified-status", "rejected"),
        ("anthropic-ratelimit-unified-reset", "1768478400"),
        ("authorization", &bearer),
        ("set-cookie", TOKEN),
        ("request-id", "req-429"),
    ]);
    spent.status = 429;
    let record = recorded(&spent, error(SECRET_REPLY).to_string().as_bytes());
    assert_eq!(
        record["rateLimitHeaders"],
        json!({
            "retry-after": "30",
            "anthropic-ratelimit-unified-status": "rejected",
            "anthropic-ratelimit-unified-reset": "1768478400",
        })
    );
    assert_eq!(record["limit"]["kind"], "quota-exhausted");
    assert_eq!(record["limit"]["retryAfterSeconds"], 30);
    assert_eq!(record["requestId"], "req-429");
    let text = record.to_string();
    assert!(!text.contains(TOKEN) && !text.contains(SECRET_REPLY));

    let mut limited = event(&[SSE]);
    limited.status = 429;
    let record = recorded(&limited, sse("error", &error("slow down")).as_bytes());
    assert_eq!(record["limit"]["kind"], "rate-limited");
}

#[test]
fn nothing_said_in_the_conversation_and_no_credential_is_recorded() {
    let bearer = format!("Bearer {TOKEN}");
    let event = event(&[SSE, ("authorization", &bearer), ("x-api-key", TOKEN)]);
    let tool = sse(
        "content_block_delta",
        &json!({ "type": "content_block_delta", "delta": { "type": "input_json_delta", "partial_json": SECRET_PROMPT } }),
    );
    let text = recorded(&event, (stream(SECRET_REPLY) + &tool).as_bytes()).to_string();
    for secret in [SECRET_PROMPT, SECRET_REPLY, TOKEN] {
        assert!(!text.contains(secret), "{text}");
    }
}

#[test]
fn an_answer_the_door_gave_itself_is_not_recorded() {
    for route in ["(unauthorized)", "(unrouted)"] {
        let mut event = event(&[SSE]);
        event.route = route.to_owned();
        assert!((world().observe)(&event).is_none(), "{route}");
    }
}

#[tokio::test]
async fn a_record_is_made_after_the_body_has_ended_and_not_within_it() {
    let world = world();
    let mut body = (world.observe)(&event(&[SSE])).expect("followed");
    body.chunk(stream(SECRET_REPLY).as_bytes());
    body.end(ResponseOutcome::Completed);
    assert!(world.records.lock().unwrap().is_empty());
    tokio::task::yield_now().await;
    assert_eq!(world.records.lock().unwrap().len(), 1);
}

#[test]
fn a_record_that_cannot_be_stored_is_logged_with_the_request_it_was_of() {
    let logged = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&logged);
    let observe = create_usage_middleware(UsageMiddlewareDeps {
        record: Arc::new(|_, _| Err("no space left on device".to_owned())),
        now: Arc::new(|| RECEIVED_AT),
        log: Arc::new(move |line| log.lock().unwrap().push(line.to_owned())),
    });
    let mut body = observe(&event(&[SSE])).expect("followed");
    body.end(ResponseOutcome::Completed);
    assert_eq!(
        *logged.lock().unwrap(),
        ["usage: could not record POST /v1/messages (200): no space left on device"]
    );
}

#[test]
fn the_model_asked_for_is_recorded_when_the_answer_does_not_confirm_it() {
    let choice = |requested: &str, providers: &[&str]| ModelChoice {
        requested: requested.to_owned(),
        providers: providers.iter().map(|&name| name.to_owned()).collect(),
    };
    for (what, noted, carried, served, requested, candidates) in [
        (
            "a choice across providers",
            Some(choice("auto", &["z", "antigravity"])),
            None,
            Some("glm-5"),
            Some("auto"),
            Some(json!(["z", "antigravity"])),
        ),
        (
            "a choice within one provider",
            Some(choice("sonnet", &["antigravity"])),
            None,
            Some("glm-5"),
            Some("sonnet"),
            None,
        ),
        (
            "a noted choice before the name the request carried",
            Some(choice("auto", &["z", "antigravity"])),
            Some("other"),
            Some("glm-5"),
            Some("auto"),
            Some(json!(["z", "antigravity"])),
        ),
        (
            "a name another model served",
            None,
            Some("auto"),
            Some("gemini-high"),
            Some("auto"),
            None,
        ),
        (
            "a name that served itself",
            None,
            Some("claude-sonnet-4-5"),
            Some("claude-sonnet-4-5"),
            None,
            None,
        ),
        (
            "an answer that names no model",
            None,
            Some("claude-haiku-test"),
            None,
            Some("claude-haiku-test"),
            None,
        ),
    ] {
        let mut event = event(&[SSE]);
        event.model_choice = noted;
        event.requested_model = carried.map(str::to_owned);
        let body = served.map(message_start).unwrap_or_default();
        let record = recorded(&event, body.as_bytes());
        assert_eq!(
            record.get("requestedModel"),
            requested.map(|name| json!(name)).as_ref(),
            "{what}"
        );
        assert_eq!(
            record.get("candidateProviders"),
            candidates.as_ref(),
            "{what}"
        );
    }
}
