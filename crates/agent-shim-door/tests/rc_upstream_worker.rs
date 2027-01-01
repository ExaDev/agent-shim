//! What the door sends the real service as the worker of a mirror session, and what each refusal means to the relay.

#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agent_shim_door::rc_stream::{
    RcOpenStreamAnswer, RcUpstreamErrorKind, RcUpstreamHttpResponse, RcUpstreamPorts,
    RcUpstreamRequest, RcUpstreamWorker, RcWorkerBridge, sse_chunks_body,
};
use agent_shim_door::rc_writes::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::watch;

/// A service that answers every call the same way and keeps what it was sent.
struct Service {
    status: u16,
    body: &'static str,
    stream: &'static str,
    sent: Mutex<Vec<RcUpstreamRequest>>,
}

impl RcUpstreamPorts for Service {
    fn request<'a>(
        &'a self,
        request: RcUpstreamRequest,
    ) -> BoxFuture<'a, Result<RcUpstreamHttpResponse, String>> {
        self.sent.lock().unwrap().push(request);
        Box::pin(async {
            Ok(RcUpstreamHttpResponse {
                status: self.status,
                body: self.body.to_owned(),
                retry_after_seconds: None,
            })
        })
    }
    fn open_stream<'a>(
        &'a self,
        path: &'a str,
        headers: &'a BTreeMap<String, String>,
        _: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>> {
        self.sent.lock().unwrap().push(RcUpstreamRequest {
            method: "GET".to_owned(),
            path: path.to_owned(),
            headers: headers.clone(),
            body: None,
        });
        Box::pin(async {
            Ok(RcOpenStreamAnswer {
                status: self.status,
                chunks: Some(sse_chunks_body(vec![self.stream])),
            })
        })
    }
}

fn worker(
    status: u16,
    body: &'static str,
    stream: &'static str,
) -> (Arc<Service>, RcUpstreamWorker) {
    let service = Arc::new(Service {
        status,
        body,
        stream,
        sent: Mutex::new(Vec::new()),
    });
    let login = BTreeMap::from([("authorization".to_owned(), "Bearer login".to_owned())]);
    let client = BTreeMap::from([("anthropic-version".to_owned(), "v".to_owned())]);
    (
        service.clone(),
        RcUpstreamWorker::new(service, login, client),
    )
}

fn bridge() -> RcWorkerBridge {
    RcWorkerBridge {
        worker_jwt: "jwt".to_owned(),
        worker_epoch: 4,
        expires_in_seconds: 60,
    }
}

fn body_of(request: &RcUpstreamRequest) -> Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}

#[tokio::test]
async fn a_session_is_created_as_the_worker_it_stands_for_creates_one() {
    let (service, worker) = worker(200, r#"{"session":{"id":"cse_1"}}"#, "");
    assert_eq!(worker.create("A title").await.unwrap(), "cse_1");
    let sent = service.sent.lock().unwrap();
    assert_eq!(
        body_of(&sent[0]),
        json!({ "title": "A title", "tags": ["remote-control-repl"], "bridge": {}, "config": {} })
    );
    assert_eq!(sent[0].headers["authorization"], "Bearer login");
}

#[tokio::test]
async fn a_heartbeat_says_whose_it_is_and_its_answer_must_name_the_next_interval() {
    let (service, beating) = worker(200, r#"{"heartbeat_interval_seconds":20}"#, "");
    assert_eq!(
        beating
            .heartbeat("cse_1", &bridge(), 3.0, 30)
            .await
            .unwrap(),
        20
    );
    assert_eq!(
        body_of(&service.sent.lock().unwrap()[0]),
        json!({ "session_id": "cse_1", "worker_epoch": 4, "idle_seconds": 3.0, "current_interval_seconds": 30, "supports_heartbeat_probe": true })
    );
    let (_, silent) = worker(200, "{}", "");
    assert!(silent.heartbeat("cse_1", &bridge(), 3.0, 30).await.is_err());
}

#[tokio::test]
async fn only_a_conflict_ends_a_session_and_only_an_unauthorised_answer_loses_the_bridge() {
    for (status, kind, message) in [
        (
            409,
            RcUpstreamErrorKind::SessionEnded,
            "the upstream refused the Remote Control worker call with 409",
        ),
        (
            401,
            RcUpstreamErrorKind::AuthRefused,
            "the upstream refused the Remote Control worker call with 401",
        ),
        (
            429,
            RcUpstreamErrorKind::Throttled,
            "the upstream throttled the Remote Control worker call with 429",
        ),
        (
            403,
            RcUpstreamErrorKind::Other,
            "the upstream answered 403 to posting worker events",
        ),
        (
            404,
            RcUpstreamErrorKind::Other,
            "the upstream answered 404 to posting worker events",
        ),
        (
            502,
            RcUpstreamErrorKind::Other,
            "the upstream answered 502 to posting worker events",
        ),
    ] {
        let (_, worker) = worker(status, "", "");
        let error = worker
            .post_events("cse_1", &bridge(), Vec::new())
            .await
            .unwrap_err();
        assert_eq!((error.kind, error.message.as_str()), (kind, message));
    }
}

#[tokio::test]
async fn the_event_stream_is_asked_for_as_one_and_an_event_that_cannot_be_acknowledged_is_skipped()
{
    let (service, worker) = worker(
        200,
        "",
        concat!(
            "event: client_event\ndata: {\"event_id\":\"e1\",\"sequence_num\":1,\"payload\":{\"type\":\"user\"}}\n\n",
            "event: client_event\ndata: {\"sequence_num\":2,\"payload\":{}}\n\n",
            "event: client_event\ndata: {\"event_id\":\"e3\",\"sequence_num\":3,\"payload\":\"text\"}\n\n",
            "event: other\ndata: {\"event_id\":\"e4\",\"sequence_num\":4,\"payload\":{}}\n\n",
        ),
    );
    let mut read = Vec::new();
    let (_open, cancel) = watch::channel(false);
    worker
        .read_client_events(
            "cse_1",
            &bridge(),
            Some(9),
            |event| read.push(event.event_id),
            cancel,
        )
        .await
        .unwrap();
    assert_eq!(read, ["e1"]);
    let sent = service.sent.lock().unwrap();
    assert!(
        sent[0]
            .path
            .ends_with("/worker/events/stream?from_sequence_num=9")
    );
    assert_eq!(sent[0].headers["accept"], "text/event-stream");
    assert_eq!(sent[0].headers["last-event-id"], "9");
    assert_eq!(sent[0].headers["authorization"], "Bearer jwt");
}
