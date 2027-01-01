//! What the door sends for a person's half of a Remote Control session, and what it says when it cannot send it.
#![allow(clippy::tests_outside_test_module)]

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_door::control_api::{
    RcAnswerDecision, RcFailure, RcLifecycleResult, RcReadFileOptions, RcRefusalKind,
    RcTitleResult, RcWriteResult,
};
use agent_shim_door::rc_questions::{RcPendingQuestion, RcQuestionOption};
use agent_shim_door::rc_writes::{
    RcDialAnswer, RcEventDial, RcObservedCredential, RcPendingAnswerMeta, RcPendingClaimToken,
    RcServerState, RcSessionLifecycleAction, RcWriteStatePort, answer_rc_control_request,
    archive_rc_session, authenticate_rc_session_mcp_server, end_rc_session,
    get_rc_session_context_usage, get_rc_session_mcp_status, get_rc_session_usage,
    inject_rc_user_message, interrupt_rc_session, read_rc_server_state, read_rc_session_file,
    reconnect_rc_session_mcp_server, send_rc_keep_alive, set_rc_session_model,
    set_rc_session_permission_mode, set_rc_session_title, submit_rc_session_mcp_oauth_callback_url,
    suggest_rc_session_files, teleport_rc_session, unarchive_rc_session,
};
use serde_json::{Value, json};

const SESSION: &str = "cse_00000000-0000-4000-8000-00000000000a";

/// The bearer seen for the session, and the requests it waits on an answer to.
struct State {
    observed: bool,
    bearer: bool,
    pending: Vec<RcPendingAnswerMeta>,
    claimed: Arc<AtomicBool>,
    completed: Mutex<Vec<String>>,
}

impl State {
    fn observed() -> Self {
        Self {
            observed: true,
            bearer: true,
            pending: Vec::new(),
            claimed: Arc::default(),
            completed: Mutex::default(),
        }
    }
}

impl RcWriteStatePort for State {
    fn credential_of(&self, session_id: &str) -> Option<RcObservedCredential> {
        (self.observed && session_id == SESSION).then(|| RcObservedCredential {
            authorization: self.bearer.then(|| "Bearer person".to_owned()),
            anthropic_version: Some("2023-06-01".to_owned()),
            anthropic_client_platform: Some("desktop_app".to_owned()),
        })
    }
    fn note_sequence_nums(&self, _: &str, _: &[f64]) {}
    fn pending_meta_of(&self, _: &str, request_id: &str) -> Option<RcPendingAnswerMeta> {
        let asked = |meta: &&RcPendingAnswerMeta| meta.request_id == request_id;
        self.pending.iter().find(asked).cloned()
    }
    fn claim_pending(&self, _: &str, _: &str) -> Option<RcPendingClaimToken> {
        if self.claimed.swap(true, Ordering::SeqCst) {
            return None;
        }
        let claimed = Arc::clone(&self.claimed);
        Some(RcPendingClaimToken::new(move || {
            claimed.store(false, Ordering::SeqCst)
        }))
    }
    fn complete_pending(&self, _: &str, request_id: &str) -> bool {
        self.completed.lock().unwrap().push(request_id.to_owned());
        true
    }
}

/// A call to the API host: its path, headers and body.
type Sent = (String, BTreeMap<String, String>, Value);

/// The API host: what it was sent, and its next answers, which are the sequence number 7 once those run out.
#[derive(Default)]
struct Host {
    sent: Mutex<Vec<Sent>>,
    answers: Mutex<VecDeque<Result<RcDialAnswer, String>>>,
}

type Answer<'a> = Pin<Box<dyn Future<Output = Result<RcDialAnswer, String>> + Send + 'a>>;

fn said(status: u16, body: &Value) -> Result<RcDialAnswer, String> {
    let body = body
        .as_str()
        .map_or_else(|| body.to_string(), str::to_owned);
    Ok(RcDialAnswer { status, body })
}

impl Host {
    fn answering(answers: impl IntoIterator<Item = Result<RcDialAnswer, String>>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().collect()),
            ..Self::default()
        }
    }

    fn take<'a>(
        &'a self,
        what: String,
        headers: &BTreeMap<String, String>,
        body: &str,
    ) -> Answer<'a> {
        let body = serde_json::from_str(body).unwrap_or_default();
        self.sent
            .lock()
            .unwrap()
            .push((what, headers.clone(), body));
        Box::pin(async move {
            tokio::task::yield_now().await;
            let next = self.answers.lock().unwrap().pop_front();
            next.unwrap_or_else(|| said(200, &json!({ "results": [{ "sequence_num": "7" }] })))
        })
    }

    fn paths(&self) -> Vec<String> {
        let sent = std::mem::take(&mut *self.sent.lock().unwrap());
        sent.into_iter().map(|(what, _, _)| what).collect()
    }
}

impl RcEventDial for Host {
    fn write_events<'a>(
        &'a self,
        _: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> Answer<'a> {
        self.take("events".to_owned(), headers, body)
    }
    fn write_teleport_events<'a>(
        &'a self,
        _: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> Answer<'a> {
        self.take("teleport".to_owned(), headers, body)
    }
    fn read_session<'a>(&'a self, _: &'a str, headers: &'a BTreeMap<String, String>) -> Answer<'a> {
        self.take("read".to_owned(), headers, "")
    }
    fn post_session_lifecycle<'a>(
        &'a self,
        _: &'a str,
        action: RcSessionLifecycleAction,
        headers: &'a BTreeMap<String, String>,
    ) -> Answer<'a> {
        self.take(action.as_str().to_owned(), headers, "")
    }
    fn put_session_title<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> Answer<'a> {
        self.take(format!("title {session_id}"), headers, body)
    }
}

/// Every write of a person's, in the order of [`requests`], the last two being no control request.
async fn every_write(state: &State, host: &Host) -> Vec<RcWriteResult> {
    let (url, back) = (
        "https://example.com/back",
        "https://example.com/back?code=x",
    );
    let options = RcReadFileOptions {
        max_bytes: Some(4_096),
        encoding: Some("base64".to_owned()),
    };
    vec![
        interrupt_rc_session(state, host, SESSION).await,
        set_rc_session_model(state, host, SESSION, "a-model").await,
        set_rc_session_permission_mode(state, host, SESSION, "plan").await,
        end_rc_session(state, host, SESSION, Some("done")).await,
        end_rc_session(state, host, SESSION, None).await,
        get_rc_session_usage(state, host, SESSION, Some(true)).await,
        get_rc_session_usage(state, host, SESSION, Some(false)).await,
        get_rc_session_context_usage(state, host, SESSION, Some("summary")).await,
        get_rc_session_context_usage(state, host, SESSION, None).await,
        read_rc_session_file(state, host, SESSION, "a.rs", Some(&options)).await,
        read_rc_session_file(state, host, SESSION, "a.rs", None).await,
        suggest_rc_session_files(state, host, SESSION, "").await,
        get_rc_session_mcp_status(state, host, SESSION).await,
        reconnect_rc_session_mcp_server(state, host, SESSION, "hub").await,
        authenticate_rc_session_mcp_server(state, host, SESSION, "hub", url).await,
        submit_rc_session_mcp_oauth_callback_url(state, host, SESSION, "hub", back).await,
        send_rc_keep_alive(state, host, SESSION).await,
        inject_rc_user_message(state, host, SESSION, "hello").await,
    ]
}

/// The request each control write carries, as the client's own protocol spells it.
fn requests() -> Vec<Value> {
    vec![
        json!({ "subtype": "interrupt" }),
        json!({ "subtype": "set_model", "model": "a-model" }),
        json!({ "subtype": "set_permission_mode", "mode": "plan" }),
        json!({ "subtype": "end_session", "reason": "done" }),
        json!({ "subtype": "end_session" }),
        json!({ "subtype": "get_usage", "skip_behaviors": true }),
        json!({ "subtype": "get_usage" }),
        json!({ "subtype": "get_context_usage", "detail": "summary" }),
        json!({ "subtype": "get_context_usage" }),
        json!({ "subtype": "read_file", "path": "a.rs", "max_bytes": 4_096, "encoding": "base64" }),
        json!({ "subtype": "read_file", "path": "a.rs" }),
        json!({ "subtype": "file_suggestions", "query": "" }),
        json!({ "subtype": "mcp_status" }),
        json!({ "subtype": "mcp_reconnect", "serverName": "hub" }),
        json!({ "subtype": "mcp_authenticate", "serverName": "hub", "redirectUri": "https://example.com/back" }),
        json!({ "subtype": "mcp_oauth_callback_url", "serverName": "hub", "callbackUrl": "https://example.com/back?code=x" }),
    ]
}

fn failure(result: RcWriteResult) -> RcFailure {
    match result {
        RcWriteResult::Err(failure) => failure,
        RcWriteResult::Ok { .. } => panic!("not refused"),
    }
}

#[tokio::test]
async fn each_write_carries_its_own_request_under_the_persons_login() {
    let host = Host::default();
    let results = every_write(&State::observed(), &host).await;
    let sent = std::mem::take(&mut *host.sent.lock().unwrap());
    assert_eq!(results.len(), sent.len());
    let headers = [
        ("anthropic-client-platform", "desktop_app"),
        ("anthropic-version", "2023-06-01"),
        ("authorization", "Bearer person"),
        ("content-type", "application/json"),
    ];
    let headers = headers
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
    let mut payloads = Vec::new();
    for ((path, with, body), result) in sent.into_iter().zip(results) {
        assert_eq!((path.as_str(), &with), ("events", &headers));
        let payload = body["events"][0]["payload"].clone();
        assert_eq!(body, json!({ "events": [{ "payload": payload }] }));
        let RcWriteResult::Ok {
            sequence_nums,
            request_id,
        } = result
        else {
            panic!("{payload} was refused");
        };
        assert_eq!(sequence_nums, [7.0]);
        assert_eq!(request_id.as_deref(), payload["request_id"].as_str());
        payloads.push(payload);
    }
    let message = payloads.pop().unwrap();
    assert_eq!(message["type"], "user");
    assert_eq!(message["session_id"], SESSION);
    assert_eq!(
        message["message"],
        json!({ "role": "user", "content": "hello" })
    );
    assert_eq!(payloads.pop().unwrap(), json!({ "type": "keep_alive" }));
    for (payload, request) in payloads.into_iter().zip(requests()) {
        let id = payload["request_id"].as_str().unwrap();
        let whole = json!({ "type": "control_request", "request_id": id, "request": request });
        assert_eq!(payload, whole);
    }
}

#[tokio::test]
async fn a_write_that_cannot_be_sent_says_why() {
    let unobserved = State {
        observed: false,
        ..State::observed()
    };
    let only_a_workers = State {
        bearer: false,
        ..State::observed()
    };
    for (state, refusal, reason) in [
        (
            unobserved,
            RcRefusalKind::NotObserved,
            "has not observed Remote Control session",
        ),
        (
            only_a_workers,
            RcRefusalKind::SessionState,
            "no claude.ai OAuth bearer has been observed",
        ),
    ] {
        let host = Host::default();
        let mut results = every_write(&state, &host).await;
        results.push(teleport_rc_session(&state, &host, SESSION, "marker").await);
        for result in results {
            let failure = failure(result);
            assert_eq!(failure.refusal, Some(refusal));
            assert!(failure.message.contains(reason) && failure.message.contains(SESSION));
        }
        let title = set_rc_session_title(&state, &host, SESSION, "a title").await;
        assert!(matches!(title, RcTitleResult::Err(failure) if failure.refusal == Some(refusal)));
        let archived = archive_rc_session(&state, &host, SESSION, true).await;
        assert!(matches!(archived, RcLifecycleResult::Err(f) if f.refusal == Some(refusal)));
        let read = read_rc_server_state(&state, &host, SESSION).await;
        assert!(matches!(read, RcServerState::Unknown { reason: why } if why.contains(reason)));
        assert_eq!(host.paths(), [""; 0], "nothing is sent");
    }

    let gone = || Err("connection refused".to_owned());
    let host = Host::answering((0..19).map(|_| gone()));
    let mut results = every_write(&State::observed(), &host).await;
    results.push(teleport_rc_session(&State::observed(), &host, SESSION, "marker").await);
    for result in results {
        let failure = failure(result);
        assert_eq!(failure.refusal, None);
        let message = failure.message;
        assert!(
            message.contains("could not reach the API host"),
            "{message}"
        );
        assert!(message.contains("connection refused"), "{message}");
    }

    for (answer, reason) in [
        (said(401, &json!("stale")), "HTTP 401"),
        (said(500, &json!("broken")), "HTTP 500"),
        (
            said(200, &json!({ "results": [] })),
            "delivery cannot be confirmed",
        ),
    ] {
        let host = Host::answering([answer]);
        let failure =
            failure(inject_rc_user_message(&State::observed(), &host, SESSION, "x").await);
        assert!(failure.message.contains(reason), "{}", failure.message);
    }
}

#[tokio::test]
async fn a_write_with_nothing_in_a_field_it_needs_is_refused_unsent() {
    let (state, host) = (State::observed(), Host::default());
    let none = RcReadFileOptions {
        max_bytes: Some(0),
        encoding: None,
    };
    for result in [
        set_rc_session_model(&state, &host, SESSION, "").await,
        set_rc_session_permission_mode(&state, &host, SESSION, "Plan").await,
        end_rc_session(&state, &host, SESSION, Some("")).await,
        read_rc_session_file(&state, &host, SESSION, "", None).await,
        read_rc_session_file(&state, &host, SESSION, "a.rs", Some(&none)).await,
        reconnect_rc_session_mcp_server(&state, &host, SESSION, "").await,
        authenticate_rc_session_mcp_server(&state, &host, SESSION, "", "u").await,
        authenticate_rc_session_mcp_server(&state, &host, SESSION, "hub", "").await,
        submit_rc_session_mcp_oauth_callback_url(&state, &host, SESSION, "hub", "").await,
        teleport_rc_session(&state, &host, SESSION, "").await,
    ] {
        assert_eq!(failure(result).refusal, Some(RcRefusalKind::InvalidInput));
    }
    let title = set_rc_session_title(&state, &host, SESSION, "  ").await;
    assert!(
        matches!(title, RcTitleResult::Err(f) if f.refusal == Some(RcRefusalKind::InvalidInput))
    );
    assert_eq!(host.paths(), [""; 0]);
}

#[tokio::test]
async fn a_teleport_marker_goes_by_its_own_path_alone() {
    let host = Host::default();
    let result = teleport_rc_session(&State::observed(), &host, SESSION, "marker").await;
    assert!(matches!(
        result,
        RcWriteResult::Ok {
            request_id: None,
            ..
        }
    ));
    let sent = host.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "teleport");
    assert_eq!(
        sent[0].2["events"][0]["payload"]["message"]["content"],
        "marker"
    );
}

fn pending(id: &str) -> RcPendingAnswerMeta {
    RcPendingAnswerMeta {
        request_id: id.to_owned(),
        summary: id.to_owned(),
        kind: "Bash".to_owned(),
        tool_input: None,
        is_question: false,
        questions: Vec::new(),
        unanswerable: None,
        oversized: false,
    }
}

fn question(id: &str) -> RcPendingAnswerMeta {
    let option = |label: &str| RcQuestionOption {
        label: label.to_owned(),
        description: None,
    };
    RcPendingAnswerMeta {
        kind: "AskUserQuestion".to_owned(),
        is_question: true,
        tool_input: Some(json!({ "questions": [{ "question": "Which?" }], "kept": 1 })),
        questions: vec![RcPendingQuestion {
            question: "Which?".to_owned(),
            header: None,
            options: vec![option("Red"), option("Blue")],
            multi_select: false,
        }],
        ..pending(id)
    }
}

fn decision(approve: bool, message: Option<&str>, choices: Option<Value>) -> RcAnswerDecision {
    RcAnswerDecision {
        approve,
        message: message.map(str::to_owned),
        choices,
    }
}

/// Requests of every kind: one to approve, one past the parse cap, a question, one it cannot answer and one past the cap.
fn asked() -> State {
    let unanswerable = Some("repeated labels".to_owned());
    State {
        pending: vec![
            pending("tool"),
            RcPendingAnswerMeta {
                oversized: true,
                ..pending("large-tool")
            },
            question("question"),
            RcPendingAnswerMeta {
                unanswerable,
                questions: Vec::new(),
                ..question("malformed")
            },
            RcPendingAnswerMeta {
                oversized: true,
                tool_input: None,
                questions: Vec::new(),
                ..question("large-question")
            },
        ],
        ..State::observed()
    }
}

#[tokio::test]
async fn an_answer_is_written_as_the_tool_reads_it_and_settles_the_request() {
    for (id, given, response) in [
        (
            "tool",
            decision(true, None, None),
            json!({ "behavior": "allow" }),
        ),
        (
            "tool",
            decision(false, Some("no"), None),
            json!({ "behavior": "deny", "message": "no" }),
        ),
        (
            "large-tool",
            decision(true, None, None),
            json!({ "behavior": "allow" }),
        ),
        (
            "question",
            decision(true, None, Some(json!([[2]]))),
            json!({ "behavior": "allow", "updatedInput": {
                "questions": [{ "question": "Which?" }], "kept": 1, "answers": { "Which?": "Blue" },
            } }),
        ),
        (
            "question",
            decision(false, Some("later"), None),
            json!({ "behavior": "deny", "message": "later" }),
        ),
        (
            "malformed",
            decision(false, Some("no"), None),
            json!({ "behavior": "deny", "message": "no" }),
        ),
        (
            "large-question",
            decision(false, Some("no"), None),
            json!({ "behavior": "deny", "message": "no" }),
        ),
    ] {
        let (state, host) = (asked(), Host::default());
        let result = answer_rc_control_request(&state, &host, SESSION, id, &given).await;
        assert!(
            matches!(result, RcWriteResult::Ok { .. }),
            "{id}: {result:?}"
        );
        let sent = host.sent.lock().unwrap();
        let answer = json!({
            "type": "control_response",
            "response": { "subtype": "success", "request_id": id, "response": response },
        });
        assert_eq!(sent[0].2["events"][0]["payload"], answer);
        assert_eq!(*state.completed.lock().unwrap(), [id]);
    }
}

#[tokio::test]
async fn an_answer_that_does_not_fit_what_was_asked_is_refused_unsent() {
    let choose = |choices: Value| decision(true, None, Some(choices));
    for (id, given) in [
        ("question", decision(true, None, None)),
        ("question", choose(json!([["Green", "Red"]]))),
        ("question", choose(json!([[3]]))),
        ("question", choose(json!([[1], [1]]))),
        ("question", decision(false, Some("no"), Some(json!([[1]])))),
        ("tool", choose(json!([[1]]))),
        ("malformed", choose(json!([[1]]))),
        ("large-question", choose(json!([[1]]))),
        ("never-asked", decision(true, None, None)),
    ] {
        let (state, host) = (asked(), Host::default());
        let result = answer_rc_control_request(&state, &host, SESSION, id, &given).await;
        assert!(failure(result).refusal.is_some(), "{id} {given:?}");
        assert_eq!(host.paths(), [""; 0], "{id}");
        assert!(state.completed.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn one_answer_is_written_at_a_time_and_a_failed_one_can_be_given_again() {
    let (state, host) = (asked(), Host::default());
    let given = decision(true, None, Some(json!([["red"]])));
    let answer = || answer_rc_control_request(&state, &host, SESSION, "question", &given);
    let (first, second) = tokio::join!(answer(), answer());
    assert!(matches!(first, RcWriteResult::Ok { .. }), "{first:?}");
    assert_eq!(failure(second).refusal, Some(RcRefusalKind::SessionState));
    assert_eq!(host.paths(), ["events"]);

    let (state, host) = (asked(), Host::answering([said(500, &json!("broken"))]));
    let answer = || answer_rc_control_request(&state, &host, SESSION, "question", &given);
    failure(answer().await);
    assert!(state.completed.lock().unwrap().is_empty(), "it still waits");
    assert!(matches!(answer().await, RcWriteResult::Ok { .. }));
}

fn record(status: &str, connection: Option<&str>) -> Result<RcDialAnswer, String> {
    let mut record = json!({ "id": SESSION, "status": status, "worker_status": "idle" });
    if let Some(connection) = connection {
        record["connection_status"] = connection.into();
    }
    said(200, &json!({ "response_shape": record }))
}

#[tokio::test]
async fn a_session_is_archived_only_once_it_has_ended_unless_forced() {
    let (off, on) = (Some("disconnected"), Some("connected"));
    for (archive, before, reason) in [
        (true, record("active", on), Some("end-session")),
        (true, record("active", None), Some("no connection status")),
        (true, record("archived", off), Some("already archived")),
        (true, said(404, &json!({})), Some("could not confirm")),
        (true, record("active", off), None),
        (false, record("active", off), Some("is not archived")),
        (false, record("archived", off), None),
    ] {
        let action = if archive { "archive" } else { "unarchive" };
        for force in [false, true] {
            let host =
                Host::answering([before.clone(), said(200, &json!({})), record("seen", off)]);
            let state = State::observed();
            let result = if archive {
                archive_rc_session(&state, &host, SESSION, force).await
            } else {
                unarchive_rc_session(&state, &host, SESSION, force).await
            };
            match (result, reason) {
                (RcLifecycleResult::Err(failure), Some(reason)) if !force => {
                    assert_eq!(failure.refusal, Some(RcRefusalKind::SessionState));
                    assert!(failure.message.contains(reason), "{}", failure.message);
                    assert!(failure.message.contains("--force"), "{}", failure.message);
                    assert_eq!(host.paths(), ["read"]);
                }
                (RcLifecycleResult::Ok { after, .. }, reason) if force || reason.is_none() => {
                    assert_eq!(after["status"], "seen");
                    assert_eq!(host.paths(), ["read", action, "read"]);
                }
                (result, _) => panic!("{action} {before:?} {force}: {result:?}"),
            }
        }
    }
    for status in [401, 403] {
        let refused = said(status, &json!("untrusted device"));
        let host = Host::answering([record("active", off), refused]);
        let result = archive_rc_session(&State::observed(), &host, SESSION, false).await;
        let RcLifecycleResult::Err(failure) = result else {
            panic!("not refused");
        };
        for part in [
            &format!("HTTP {status}"),
            "trusted-device",
            "untrusted device",
        ] {
            assert!(failure.message.contains(part), "{}", failure.message);
        }
        assert_eq!(failure.refusal, None);
    }
}

#[tokio::test]
async fn the_hosts_record_is_read_as_far_as_it_goes() {
    let bare = said(200, &json!({ "id": SESSION, "status": "active" }));
    let host = Host::answering([bare, record("archived", Some("disconnected"))]);
    let state = State::observed();
    let read = read_rc_server_state(&state, &host, SESSION).await;
    assert_eq!(
        read.to_json(),
        json!({ "kind": "read", "status": "active" })
    );
    let read = read_rc_server_state(&state, &host, SESSION).await;
    let whole = json!({ "kind": "read", "status": "archived", "workerStatus": "idle", "connectionStatus": "disconnected" });
    assert_eq!(read.to_json(), whole);
    let headers = host.sent.lock().unwrap()[0].1.clone();
    let names: Vec<_> = headers.keys().map(String::as_str).collect();
    let held = [
        "anthropic-client-platform",
        "anthropic-version",
        "authorization",
    ];
    assert_eq!(names, held, "a read has no body to describe");

    for (answer, reason) in [
        (
            said(404, &json!({})),
            "the API host answered 404 to the session read",
        ),
        (
            said(200, &json!("<html>")),
            "the session read answered no status",
        ),
        (
            Err("refused".to_owned()),
            "the door could not reach the API host to read the session: refused",
        ),
    ] {
        let read = read_rc_server_state(&state, &Host::answering([answer]), SESSION).await;
        assert_eq!(
            read.to_json(),
            json!({ "kind": "unknown", "reason": reason })
        );
    }
}

#[tokio::test]
async fn a_title_is_put_to_the_sidebars_form_of_either_id() {
    let id = SESSION.strip_prefix("cse_").unwrap();
    let host = Host::default();
    let set = set_rc_session_title(&State::observed(), &host, SESSION, "a title").await;
    assert!(matches!(set, RcTitleResult::Ok { title } if title == "a title"));
    {
        let sent = host.sent.lock().unwrap();
        assert_eq!(sent[0].0, format!("title session_{id}"));
        assert_eq!(sent[0].1["authorization"], "Bearer person");
        assert_eq!(sent[0].2, json!({ "title": "a title" }));
    }
    let sidebar = agent_shim_door::rc_writes::rc_sidebar_session_id(&format!("session_{id}"));
    assert_eq!(sidebar, format!("session_{id}"));
    for (answer, reason) in [
        (said(403, &json!("no")), "HTTP 403"),
        (Err("refused".to_owned()), "could not reach the API host"),
    ] {
        let host = Host::answering([answer]);
        let set = set_rc_session_title(&State::observed(), &host, SESSION, "a title").await;
        assert!(matches!(set, RcTitleResult::Err(f) if f.message.contains(reason)));
    }
}
