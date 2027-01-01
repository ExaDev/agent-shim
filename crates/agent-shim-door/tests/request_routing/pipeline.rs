//! What the pipeline does around a route: how a response ends and what its observers are told of it, what a route and an observer see of the session, and what a refused or failing request is answered with.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_door::headroom_routing::{HeadroomDecision, empty_routing_setting};
use agent_shim_door::pipeline::{
    Admission, CONNECT_FAULT_STATUS, LISTENER_FAULT_STATUS, PipelineDeps, ResolvedRoute,
    ResponseBodyObserver, ResponseOutcome, RouteResolution, RoutedResponseEvent, ServedModelReport,
    serve_routed,
};
use agent_shim_door::route::{FrontDoorRoute, ModelChoice, RoutedRequest, RoutedResponse};
use agent_shim_net::http_client::{BoxBody, full_body};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Response};
use http_body_util::BodyExt;

use crate::world::LAUNCH;

type Serving = Pin<Box<dyn Future<Output = ()> + Send>>;
type Serve = Arc<dyn Fn(RoutedRequest, Arc<dyn RoutedResponse>) -> Serving + Send + Sync>;

struct TestRoute {
    serve: Serve,
    dispatch: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
}

impl FrontDoorRoute for TestRoute {
    fn name(&self) -> &str {
        "test"
    }
    fn headroom_eligible(&self) -> bool {
        false
    }
    fn headroom_upstream(&self) -> Option<&str> {
        None
    }
    fn observe_dispatch(&self, _: &RoutedRequest) -> Result<(), String> {
        (self.dispatch)()
    }
    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        (self.serve)(request, response)
    }
}

/// What the observers of a rig saw.
#[derive(Default)]
struct Observed {
    heads: Vec<RoutedResponseEvent>,
    chunks: Vec<Bytes>,
    ended: Vec<ResponseOutcome>,
    logged: Vec<String>,
}

struct Watching(Arc<Mutex<Observed>>);

impl ResponseBodyObserver for Watching {
    fn chunk(&mut self, bytes: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .chunks
            .push(Bytes::copy_from_slice(bytes));
    }
    fn end(&mut self, outcome: ResponseOutcome) {
        self.0.lock().unwrap().ended.push(outcome);
    }
}

/// A pipeline over one route that serves as `serve` says, with an observer that records everything.
struct Rig {
    deps: PipelineDeps,
    observed: Arc<Mutex<Observed>>,
    report: ServedModelReport,
}

fn rig_dispatching(
    serve: impl Fn(RoutedRequest, Arc<dyn RoutedResponse>) -> Serving + Send + Sync + 'static,
    dispatch: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
) -> Rig {
    let observed = Arc::new(Mutex::new(Observed::default()));
    let report = ServedModelReport::default();
    let route: Arc<dyn FrontDoorRoute> = Arc::new(TestRoute {
        serve: Arc::new(serve),
        dispatch,
    });
    let deps = PipelineDeps {
        fault_status: LISTENER_FAULT_STATUS,
        resolve_route: {
            let report = report.clone();
            Arc::new(move |request| {
                let resolved = ResolvedRoute {
                    route: Arc::clone(&route),
                    request: Some(request),
                    model_choice: None,
                    requested_model: Some("asked".to_owned()),
                    served_model: Some("resolved".to_owned()),
                    served_model_report: Some(report.clone()),
                };
                Box::pin(async move { RouteResolution::Ok(Box::new(resolved)) })
            })
        },
        response_observers: vec![{
            let observed = Arc::clone(&observed);
            Arc::new(move |event| {
                observed.lock().unwrap().heads.push(event.clone());
                Some(Box::new(Watching(Arc::clone(&observed))))
            })
        }],
        headroom: None,
        headroom_decision: Arc::new(HeadroomDecision::new(Arc::new(empty_routing_setting))),
        answers_headroom_hop: false,
        canonical_provider: Arc::new(|name| if name == "old" { "new" } else { name }.to_owned()),
        now: Arc::new(|| 1_234),
        log: {
            let observed = Arc::clone(&observed);
            Arc::new(move |line| observed.lock().unwrap().logged.push(line.to_owned()))
        },
        admit: Arc::new(|request| Admission::Ok {
            headers: request.forwardable.clone(),
            identity: Some("launch-identity".to_owned()),
            launch: Some(LAUNCH),
        }),
        merge_connector_list: None,
        lend_web_search: None,
    };
    Rig {
        deps,
        observed,
        report,
    }
}

fn rig(
    serve: impl Fn(RoutedRequest, Arc<dyn RoutedResponse>) -> Serving + Send + Sync + 'static,
) -> Rig {
    rig_dispatching(serve, Arc::new(|| Ok(())))
}

fn json_head() -> BTreeMap<String, String> {
    BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())])
}

async fn send_to(
    deps: Arc<PipelineDeps>,
    url: &str,
    headers: &[(&'static str, &str)],
) -> Response<BoxBody> {
    let mut sent = HeaderMap::new();
    for (name, value) in headers {
        sent.append(
            HeaderName::from_static(name),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    serve_routed(Method::POST, url.to_owned(), sent, full_body("{}"), deps).await
}

impl Rig {
    async fn send(
        self,
        headers: &[(&'static str, &str)],
    ) -> (Response<BoxBody>, Arc<Mutex<Observed>>) {
        let response = send_to(Arc::new(self.deps), "/v1/messages?beta=true", headers).await;
        (response, self.observed)
    }
}

async fn text_of(response: Response<BoxBody>) -> Result<String, String> {
    match response.into_body().collect().await {
        Ok(body) => Ok(String::from_utf8_lossy(&body.to_bytes()).into_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// Waits for what the observers are told off the request's own path.
async fn until(observed: &Arc<Mutex<Observed>>, done: impl Fn(&Observed) -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done(&observed.lock().unwrap()) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the observers are told");
}

#[tokio::test]
async fn a_whole_response_ends_once_as_completed_with_every_chunk_seen() {
    let rig = rig(|_, response| {
        Box::pin(async move {
            response.start(201, json_head());
            for chunk in ["one", "two"] {
                response.write(Bytes::from(chunk)).await;
            }
            response.end().await;
            response.end().await;
        })
    });
    let (response, observed) = rig.send(&[]).await;
    assert_eq!(response.status(), 201);
    assert_eq!(text_of(response).await.unwrap(), "onetwo");
    let seen = observed.lock().unwrap();
    assert_eq!(seen.chunks, ["one", "two"]);
    assert_eq!(seen.ended, [ResponseOutcome::Completed]);
}

#[tokio::test]
async fn a_destroyed_response_is_seen_as_cut_short_however_much_is_waiting_to_be_read() {
    // More than the client has read, up to and past what the pipeline holds for it.
    for written in [0_usize, 1, 32, 64] {
        let rig = rig(move |_, response| {
            Box::pin(async move {
                response.start(200, json_head());
                for _ in 0..written {
                    let write = response.write(Bytes::from_static(b"x"));
                    if tokio::time::timeout(Duration::from_millis(20), write)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                response.destroy();
            })
        });
        let (response, observed) = rig.send(&[]).await;
        until(&observed, |seen| !seen.ended.is_empty()).await;
        assert!(text_of(response).await.is_err(), "{written} chunks written");
        assert_eq!(observed.lock().unwrap().ended, [ResponseOutcome::Aborted]);
    }
}

#[tokio::test]
async fn a_route_that_stops_after_its_head_cuts_its_response_short() {
    for panics in [false, true] {
        let rig = rig(move |_, response| {
            Box::pin(async move {
                response.start(200, json_head());
                response.write(Bytes::from_static(b"half")).await;
                assert!(!panics, "the route failed");
            })
        });
        let (response, observed) = rig.send(&[]).await;
        assert_eq!(response.status(), 200);
        assert!(text_of(response).await.is_err(), "panics: {panics}");
        until(&observed, |seen| !seen.ended.is_empty()).await;
        let seen = observed.lock().unwrap();
        assert_eq!(seen.ended, [ResponseOutcome::Aborted]);
        assert_eq!(
            seen.logged
                .iter()
                .any(|line| line.contains("route test failed")),
            panics
        );
    }
}

#[tokio::test]
async fn a_route_that_fails_is_answered_with_the_status_of_the_surface_it_came_by() {
    let mut rig = rig(|_, _| Box::pin(async { panic!("the route failed") }));
    rig.deps.fault_status = CONNECT_FAULT_STATUS;
    let (response, _) = rig.send(&[]).await;
    assert_eq!(response.status(), 502);
}

#[tokio::test]
async fn a_route_that_fails_before_its_head_is_answered_and_observed_as_a_500() {
    let failing = rig(|_, _| Box::pin(async { panic!("the route failed") }));
    let refusing = rig_dispatching(
        |_, _| Box::pin(async { unreachable!("a refused dispatch serves nothing") }),
        Arc::new(|| Err("the capture refused it".to_owned())),
    );
    for rig in [failing, refusing] {
        let (response, observed) = rig.send(&[]).await;
        assert_eq!(response.status(), 500);
        assert_eq!(
            text_of(response).await.unwrap(),
            r#"{"type":"error","error":{"type":"api_error","message":"internal error in the agent-shim front door"}}"#
        );
        let seen = observed.lock().unwrap();
        assert_eq!(seen.heads.len(), 1);
        assert_eq!(seen.heads[0].status, 500);
        assert_eq!(seen.ended, [ResponseOutcome::Completed]);
        assert_eq!(seen.logged.len(), 1);
        assert!(
            seen.logged[0].starts_with("front door: route test failed: "),
            "{:?}",
            seen.logged
        );
    }
}

#[tokio::test]
async fn observers_are_told_when_the_client_goes_away_though_the_route_writes_no_more() {
    let rig = rig(|_, response| {
        Box::pin(async move {
            response.start(200, json_head());
            response.write(Bytes::from_static(b"first")).await;
            std::future::pending::<()>().await;
        })
    });
    let (response, observed) = rig.send(&[]).await;
    drop(response);
    until(&observed, |seen| !seen.ended.is_empty()).await;
    assert_eq!(observed.lock().unwrap().ended, [ResponseOutcome::Aborted]);
}

/// A route that works until its request is abandoned, having written its head first when `head_first`.
fn working_until_abandoned(head_first: bool, stopped: tokio::sync::oneshot::Sender<()>) -> Rig {
    let stopped = Mutex::new(Some(stopped));
    rig(move |request, response| {
        let stopped = stopped.lock().unwrap().take();
        Box::pin(async move {
            if head_first {
                response.start(200, json_head());
            }
            let mut abort = request.abort.clone();
            abort
                .wait_for(|gone| *gone)
                .await
                .expect("the client's side outlives the request");
            let _ = stopped.unwrap().send(());
        })
    })
}

#[tokio::test]
async fn a_route_is_told_the_moment_its_client_leaves_before_or_after_the_head() {
    let (stopped, before_head) = tokio::sync::oneshot::channel();
    let waiting = tokio::spawn(working_until_abandoned(false, stopped).send(&[]));
    tokio::time::sleep(Duration::from_millis(20)).await;
    waiting.abort();
    let (stopped, after_head) = tokio::sync::oneshot::channel();
    let (response, _) = working_until_abandoned(true, stopped).send(&[]).await;
    drop(response);
    for told in [before_head, after_head] {
        tokio::time::timeout(Duration::from_secs(10), told)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn a_client_that_read_the_whole_response_has_not_left() {
    let gone = Arc::new(Mutex::new(None));
    let rig = rig({
        let gone = Arc::clone(&gone);
        move |request, response| {
            *gone.lock().unwrap() = Some(request.abort.clone());
            Box::pin(async move {
                response.start(200, json_head());
                response.write(Bytes::from_static(b"whole")).await;
                response.end().await;
            })
        }
    });
    let (response, _) = rig.send(&[]).await;
    assert_eq!(text_of(response).await.unwrap(), "whole");
    let gone = gone.lock().unwrap().take().unwrap();
    assert!(!*gone.borrow());
}

#[tokio::test]
async fn a_write_waits_for_the_client_and_settles_when_it_has_gone() {
    let (settled, wait) = tokio::sync::oneshot::channel();
    let settled = Mutex::new(Some(settled));
    let written = Arc::new(Mutex::new(0_usize));
    let rig = rig({
        let written = Arc::clone(&written);
        move |_, response| {
            let written = Arc::clone(&written);
            let settled = settled.lock().unwrap().take();
            Box::pin(async move {
                response.start(200, json_head());
                for _ in 0..1_000 {
                    response.write(Bytes::from_static(b"chunk")).await;
                    *written.lock().unwrap() += 1;
                }
                let _ = settled.unwrap().send(());
            })
        }
    });
    let (response, observed) = rig.send(&[]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        *written.lock().unwrap() < 1_000,
        "an unread client holds the route back"
    );
    drop(response);
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed.lock().unwrap().ended, [ResponseOutcome::Aborted]);
}

#[tokio::test]
async fn an_observer_that_panics_is_dropped_and_the_response_still_goes_out() {
    struct Failing;
    impl ResponseBodyObserver for Failing {
        fn chunk(&mut self, _: &[u8]) {
            panic!("a chunk it cannot take");
        }
        fn end(&mut self, _: ResponseOutcome) {
            panic!("told of the end after it was dropped");
        }
    }
    let mut rig = rig(|_, response| {
        Box::pin(async move {
            response.start(200, json_head());
            response.write(Bytes::from_static(b"a")).await;
            response.write(Bytes::from_static(b"b")).await;
            response.end().await;
        })
    });
    rig.deps
        .response_observers
        .insert(0, Arc::new(|_| panic!("a head it cannot take")));
    rig.deps
        .response_observers
        .insert(1, Arc::new(|_| Some(Box::new(Failing))));
    let (response, observed) = rig.send(&[]).await;
    assert_eq!(text_of(response).await.unwrap(), "ab");
    let seen = observed.lock().unwrap();
    assert_eq!(
        (seen.chunks.len(), seen.ended.as_slice()),
        (2, &[ResponseOutcome::Completed][..])
    );
    assert_eq!(seen.logged.len(), 2);
}

#[tokio::test]
async fn the_served_model_is_named_to_the_hop_only_when_the_route_reported_it() {
    const SERVED: &str = "x-agent-shim-served-model";
    for (answers_hop, reported, written) in [
        (true, Some("glm/5 ü"), Some("glm%2F5%20%C3%BC")),
        (true, None, None),
        (false, Some("glm/5"), None),
    ] {
        let mut rig = rig(|_, _| Box::pin(async {}));
        let report = rig.report.clone();
        rig = Rig {
            deps: PipelineDeps {
                answers_headroom_hop: answers_hop,
                ..rig.deps
            },
            ..rig
        };
        let route: Arc<dyn FrontDoorRoute> = Arc::new(TestRoute {
            serve: Arc::new({
                let report = report.clone();
                move |_, response| {
                    let listener = report.listener.lock().unwrap().clone();
                    if let (Some(listener), Some(model)) = (listener, reported) {
                        listener(model);
                    }
                    Box::pin(async move {
                        let mut head = json_head();
                        head.insert("X-Agent-Shim-Served-Model".to_owned(), "spoofed".to_owned());
                        head.insert(SERVED.to_owned(), "spoofed".to_owned());
                        response.start(200, head);
                        response.end().await;
                    })
                }
            }),
            dispatch: Arc::new(|| Ok(())),
        });
        rig.deps.resolve_route = Arc::new(move |request| {
            let resolved = ResolvedRoute {
                route: Arc::clone(&route),
                request: Some(request),
                model_choice: None,
                requested_model: None,
                served_model: Some("resolved".to_owned()),
                served_model_report: Some(report.clone()),
            };
            Box::pin(async move { RouteResolution::Ok(Box::new(resolved)) })
        });
        let (response, _) = rig.send(&[]).await;
        let sent: Vec<_> = response.headers().get_all(SERVED).iter().collect();
        assert_eq!(
            sent,
            written.iter().collect::<Vec<_>>(),
            "{answers_hop} {reported:?}"
        );
    }
}

#[tokio::test]
async fn a_route_sees_whose_launch_admitted_it_and_an_observer_what_the_request_said() {
    for (stated, routed) in [(None, "launch-identity"), (Some("own"), "own")] {
        let seen = Arc::new(Mutex::new(None));
        let rig = rig({
            let seen = Arc::clone(&seen);
            move |request, response| {
                *seen.lock().unwrap() = Some((request.session.clone(), request.headers.clone()));
                Box::pin(async move {
                    response.start(200, json_head());
                    response.end().await;
                })
            }
        });
        let mut headers = vec![
            ("x-agent-shim-auth", "token"),
            ("x-agent-shim-session", "s"),
            ("x-kept", "yes"),
        ];
        headers.extend(stated.map(|identity| ("x-agent-shim-identity", identity)));
        let (response, observed) = rig.send(&headers).await;
        let _ = text_of(response).await;
        let (session, forwarded) = seen.lock().unwrap().take().unwrap();
        assert_eq!(session.identity.as_deref(), Some(routed));
        assert_eq!(session.launch, Some(LAUNCH));
        assert_eq!(
            forwarded.keys().map(HeaderName::as_str).collect::<Vec<_>>(),
            ["x-kept"]
        );
        let event = observed.lock().unwrap().heads[0].clone();
        assert_eq!(event.session.identity.as_deref(), stated);
        assert_eq!(
            (
                event.method.as_str(),
                event.path.as_str(),
                event.received_at
            ),
            ("POST", "/v1/messages", 1_234)
        );
        assert_eq!(event.requested_model.as_deref(), Some("asked"));
    }
}

#[tokio::test]
async fn a_renamed_providers_old_name_is_the_new_one_on_the_header_and_the_path() {
    for (url, header, served, session) in [
        (
            "/providers/old/v1/messages?a=1",
            None,
            "/providers/new/v1/messages?a=1",
            None,
        ),
        (
            "/providers/other/v1/messages",
            None,
            "/providers/other/v1/messages",
            None,
        ),
        ("/v1/messages", Some("old"), "/v1/messages", Some("new")),
        ("/v1/messages", Some("other"), "/v1/messages", Some("other")),
    ] {
        let seen = Arc::new(Mutex::new(None));
        let rig = rig({
            let seen = Arc::clone(&seen);
            move |request, response| {
                *seen.lock().unwrap() =
                    Some((request.url.clone(), request.session.provider.clone()));
                Box::pin(async move { response.start(200, json_head()) })
            }
        });
        let headers: Vec<_> = header
            .map(|name| ("x-agent-shim-provider", name))
            .into_iter()
            .collect();
        let _ = text_of(send_to(Arc::new(rig.deps), url, &headers).await).await;
        assert_eq!(
            seen.lock().unwrap().take().unwrap(),
            (served.to_owned(), session.map(str::to_owned))
        );
    }
}

#[tokio::test]
async fn a_clients_conversation_id_is_kept_only_when_it_is_one_id() {
    const NAME: &str = "x-claude-code-session-id";
    for (sent, kept) in [
        (vec![(NAME, "0b9b-11")], Some("0b9b-11")),
        (vec![], None),
        (vec![(NAME, "a"), (NAME, "b")], None),
        (vec![(NAME, "a b")], None),
        (vec![(NAME, "../x")], None),
    ] {
        let rig = rig(|_, response| Box::pin(async move { response.start(200, json_head()) }));
        let (response, observed) = rig.send(&sent).await;
        let _ = text_of(response).await;
        assert_eq!(
            observed.lock().unwrap().heads[0]
                .client_session_id
                .as_deref(),
            kept,
            "{sent:?}"
        );
    }
}

#[tokio::test]
async fn a_choice_the_route_notes_before_its_head_is_on_the_event() {
    let rig = rig(|_, response| {
        Box::pin(async move {
            response.note_model_choice(ModelChoice {
                requested: "opus".to_owned(),
                providers: vec!["a".to_owned(), "b".to_owned()],
            });
            response.start(200, json_head());
            response.end().await;
        })
    });
    let (response, observed) = rig.send(&[]).await;
    let _ = text_of(response).await;
    let choice = observed.lock().unwrap().heads[0]
        .model_choice
        .clone()
        .unwrap();
    assert_eq!(
        (choice.requested.as_str(), choice.providers.len()),
        ("opus", 2)
    );
}

#[tokio::test]
async fn a_request_refused_before_a_route_is_answered_in_the_api_shape_and_observed() {
    let refused = |admission: Admission, resolution: Option<(u16, &'static str)>| {
        let mut rig =
            rig(|_, _| Box::pin(async { unreachable!("nothing serves a refused request") }));
        rig.deps.admit = Arc::new(move |_| admission.clone());
        if let Some((status, message)) = resolution {
            rig.deps.resolve_route = Arc::new(move |_| {
                Box::pin(async move {
                    RouteResolution::Err {
                        status,
                        message: message.to_owned(),
                    }
                })
            });
        }
        rig
    };
    let admitted = Admission::Ok {
        headers: HeaderMap::new(),
        identity: None,
        launch: None,
    };
    for (rig, status, kind, route, says) in [
        (
            refused(
                Admission::Rejected {
                    message: "no capability".to_owned(),
                },
                None,
            ),
            401,
            "authentication_error",
            "(unauthorized)",
            "no capability",
        ),
        (
            refused(Admission::Transient("EMFILE".to_owned()), None),
            503,
            "api_error",
            "(unadmitted)",
            "the front door could not read its launch registry just now (EMFILE); try the request again",
        ),
        (
            refused(admitted, Some((404, "no such endpoint: /x"))),
            404,
            "not_found_error",
            "(unrouted)",
            "no such endpoint: /x",
        ),
    ] {
        let (response, observed) = rig.send(&[]).await;
        assert_eq!(response.status(), status);
        let body: serde_json::Value =
            serde_json::from_str(&text_of(response).await.unwrap()).unwrap();
        assert_eq!(body["error"]["type"], kind);
        assert_eq!(body["error"]["message"], says);
        let seen = observed.lock().unwrap();
        assert_eq!(
            (seen.heads[0].route.as_str(), seen.heads[0].status),
            (route, status)
        );
        assert_eq!(seen.logged.len(), usize::from(status == 503));
    }
}
