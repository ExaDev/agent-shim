//! What the door holds of a Remote Control session from the calls it sees: how long, what is pending on it and who it belongs to.

#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agent_shim_door::events::RcSessionEventLog;
use agent_shim_door::rc_sessions::{
    ObservedRcExchangeInput, RC_IDLE_EXPIRY_MS, RcExchangeObserver, RcSessionTracker,
    RcTrackerConfig,
};
use agent_shim_door::rc_writes::RcWriteStatePort;
use serde_json::{Value, json};

const SID: &str = "cse_00000000-0000-4000-8000-000000000040";
const BEARER: &str = "Bearer sk-ant-oat-1";
const WORKER: &str = "Bearer worker.jwt";

struct Rig {
    tracker: Arc<RcSessionTracker>,
    clock: Arc<Mutex<f64>>,
}

/// One call, still open.
struct Call(Arc<dyn RcExchangeObserver>);

impl Call {
    fn accepted(self, answer: &str) {
        self.answered(200, &[], answer);
    }
    fn answered(self, status: u16, headers: &[(&str, &str)], answer: &str) {
        let headers = headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        self.0.on_response(status, &headers);
        self.0.on_body_chunk(answer.as_bytes());
        self.0.on_end();
    }
}

impl Rig {
    fn new() -> Self {
        let clock = Arc::new(Mutex::new(1_000.0));
        let now = Arc::clone(&clock);
        let tracker = RcSessionTracker::new(RcTrackerConfig {
            now_ms: Arc::new(move || *now.lock().unwrap()),
            event_log: Some(Arc::new(
                RcSessionEventLog::new("g".to_owned(), 64).unwrap(),
            )),
            ..RcTrackerConfig::default()
        });
        let rig = Self { tracker, clock };
        rig.call("POST", "", BEARER, None)
            .accepted(&json!({ "session": { "id": SID } }).to_string());
        rig
    }

    fn call(&self, method: &str, tail: &str, bearer: &str, body: Option<Value>) -> Call {
        let url = if tail.is_empty() {
            "/v1/code/sessions".to_owned()
        } else {
            format!("/v1/code/sessions/{SID}/{tail}")
        };
        let observer = self
            .tracker
            .observe_exchange(&ObservedRcExchangeInput {
                method: method.to_owned(),
                url,
                headers: BTreeMap::from([("authorization".to_owned(), bearer.to_owned())]),
                identity: None,
            })
            .unwrap();
        if let Some(body) = body {
            observer.on_request_chunk(body.to_string().as_bytes());
        }
        observer.on_request_end();
        Call(observer)
    }

    fn worker_events(&self, payloads: &[Value]) {
        self.call("POST", "worker/events", WORKER, Some(events(payloads)))
            .accepted("{}");
    }

    fn pass(&self, ms: f64) {
        *self.clock.lock().unwrap() += ms;
    }

    fn held(&self) -> bool {
        !self.tracker.list().is_empty()
    }

    fn pending(&self) -> Vec<String> {
        self.tracker
            .pending_of(Some(SID))
            .iter()
            .map(|pending| pending["requestId"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn events(payloads: &[Value]) -> Value {
    let events: Vec<Value> = payloads
        .iter()
        .map(|payload| json!({ "payload": payload }))
        .collect();
    json!({ "events": events })
}

fn asks(id: &str) -> Value {
    json!({ "type": "control_request", "request_id": id, "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } } })
}

#[test]
fn a_session_is_held_for_the_missed_heartbeats_of_its_own_interval() {
    let rig = Rig::new();
    rig.pass(RC_IDLE_EXPIRY_MS - 1.0);
    assert!(rig.held());
    rig.pass(1.0);
    assert!(!rig.held());

    let rig = Rig::new();
    rig.call(
        "POST",
        "worker/heartbeat",
        WORKER,
        Some(json!({ "idle_seconds": 1, "current_interval_seconds": 30 })),
    )
    .accepted(r#"{"heartbeat_interval_seconds":60}"#);
    rig.pass(124_999.0);
    assert!(rig.held());
    rig.pass(1.0);
    assert!(!rig.held());
}

#[test]
fn a_call_is_a_sign_of_life_when_it_is_made_whatever_it_is_answered() {
    let rig = Rig::new();
    rig.pass(40_000.0);
    let open = rig.call("GET", "events/stream", BEARER, None);
    rig.pass(40_000.0);
    assert!(rig.held());
    open.answered(500, &[], "");
    // An accepted call names a session the door had lost.
    rig.pass(RC_IDLE_EXPIRY_MS);
    assert!(!rig.held());
    rig.call("GET", "events", BEARER, None).accepted("{}");
    assert!(rig.held());
}

#[test]
fn a_pending_request_says_what_is_asked_and_by_what_kind_of_request() {
    let rig = Rig::new();
    rig.worker_events(&[
        asks("tool"),
        json!({ "type": "control_request", "uuid": "by-uuid", "request": { "subtype": "elicitation", "text": "x" } }),
    ]);
    let pending = rig.tracker.pending_of(Some(SID));
    assert_eq!(
        (&pending[0]["type"], &pending[0]["summary"]),
        (
            &json!("elicitation"),
            &json!(r#"{"subtype":"elicitation","text":"x"}"#)
        )
    );
    assert_eq!(
        (&pending[1]["type"], &pending[1]["summary"]),
        (&json!("can_use_tool"), &json!(r#"Bash {"command":"ls"}"#))
    );
}

#[test]
fn a_clients_own_request_on_the_stream_is_nobodys_to_answer_and_only_the_worker_withdraws() {
    let rig = Rig::new();
    let on_stream = |sequence: u64, source: &str, payload: Value| {
        rig.tracker.file_stream_event(
            SID,
            &json!({ "sequence_num": sequence, "event_type": "x", "source": source, "payload": payload }),
        );
    };
    on_stream(
        1,
        "client",
        json!({ "type": "control_request", "request_id": "door", "request": { "subtype": "interrupt" } }),
    );
    assert_eq!(rig.pending(), Vec::<String>::new());
    on_stream(2, "worker", asks("a"));
    on_stream(
        3,
        "client",
        json!({ "type": "control_cancel_request", "request_id": "a" }),
    );
    assert_eq!(rig.pending(), ["a"]);
    on_stream(
        4,
        "worker",
        json!({ "type": "control_cancel_request", "request_id": "a" }),
    );
    assert_eq!(rig.pending(), Vec::<String>::new());
    // Withdrawn, it is not born again from the other path it is seen on.
    rig.worker_events(&[asks("a")]);
    assert_eq!(rig.pending(), Vec::<String>::new());
    // The door's own attachment reading the stream is no sign that the session lives.
    rig.pass(RC_IDLE_EXPIRY_MS - 1.0);
    on_stream(5, "worker", json!({ "type": "assistant" }));
    rig.pass(1.0);
    assert!(!rig.held());
}

#[test]
fn an_idle_report_retires_only_what_was_asked_before_it_set_out() {
    let rig = Rig::new();
    rig.worker_events(&[asks("before")]);
    let report = rig.call(
        "PUT",
        "worker",
        WORKER,
        Some(json!({ "worker_status": "idle", "worker_epoch": 1 })),
    );
    rig.worker_events(&[asks("since")]);
    report.accepted("{}");
    assert_eq!(rig.pending(), ["since"]);
    // A worker that took over waits on nothing its predecessor asked.
    rig.call(
        "PUT",
        "worker",
        WORKER,
        Some(json!({ "worker_status": "running", "worker_epoch": 2 })),
    )
    .accepted("{}");
    assert_eq!(rig.pending(), Vec::<String>::new());
}

#[test]
fn a_refused_write_files_nothing_and_an_answer_beside_its_request_settles_it() {
    let rig = Rig::new();
    rig.call(
        "POST",
        "worker/events",
        WORKER,
        Some(events(&[asks("refused")])),
    )
    .answered(500, &[], "");
    rig.worker_events(&[
        json!({ "type": "control_response", "response": { "request_id": "both" } }),
        asks("both"),
    ]);
    assert_eq!(rig.pending(), Vec::<String>::new());
}

#[test]
fn any_answer_naming_a_conflict_ends_the_session() {
    let rig = Rig::new();
    rig.call("GET", "events/stream", BEARER, None).answered(
        409,
        &[("x-ccr-conflict-reason", "superseded")],
        "",
    );
    assert!(!rig.held());
}

#[test]
fn only_a_request_that_is_pending_can_be_claimed_and_by_one_answer_at_a_time() {
    let rig = Rig::new();
    rig.worker_events(&[asks("a")]);
    assert!(rig.tracker.claim_pending(SID, "never-asked").is_none());
    let claim = rig.tracker.claim_pending(SID, "a");
    assert!(claim.is_some());
    assert!(rig.tracker.claim_pending(SID, "a").is_none());
    drop(claim);
    assert!(rig.tracker.claim_pending(SID, "a").is_some());
}
