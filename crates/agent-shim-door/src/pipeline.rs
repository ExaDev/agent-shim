//! Ordered request routing pipeline, streaming `RoutedResponse` adapter, response observer middleware execution, launch/hop admission, and dual pipeline assembly.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Response, StatusCode};
use tokio::sync::{mpsc, oneshot, watch};

use agent_shim_core::headroom::encode_uri_component;
use agent_shim_net::http_client::{BoxBody, ended_body, full_body};

use crate::capability::is_live_capability;
use crate::custody::{CredentialCustody, restore_credentials};
use crate::headroom_routing::{
    HeadroomDecision, HeadroomHopDeps, HeadroomSocketTarget, apply_headroom_hop, headroom_ready,
};
use crate::lineage::Lineage;
use crate::provider_route::LocalStateFault;
use crate::registry::LiveSessionRegistry;
use crate::request_scan::{LendWebSearchFn, with_lent_web_search};
use crate::route::{
    AUTH_HEADER, BufferingRoutedResponse, CLIENT_SESSION_HEADER, FrontDoorRoute, HOP_ID_HEADER,
    HOP_SECRET_HEADER, ModelChoice, PROVIDER_HEADER, ResponseTransformFn, RoutedRequest,
    RoutedResponse, SERVED_MODEL_HEADER, error_body, identify_request, internal_header_value,
    parse_provider_path, request_class_of, with_canonical_provider_target,
};
use crate::state::FrontDoorLaunch;

const MCP_SERVERS_PATH: &str = "/v1/mcp_servers";

/// How a routed response body finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseOutcome {
    Completed,
    Aborted,
}

/// Typed event handed to response middleware when response headers are first known (`RoutedResponseEvent`).
#[derive(Clone, Debug)]
pub struct RoutedResponseEvent {
    pub route: String,
    pub method: String,
    pub path: String,
    pub served_path: String,
    pub received_at: u64,
    pub via_headroom: bool,
    pub lineage: Option<Lineage>,
    pub model_choice: Option<ModelChoice>,
    pub requested_model: Option<String>,
    pub client_session_id: Option<String>,
    pub request_class: Option<String>,
    pub session: crate::route::SessionIdentity,
    pub status: u16,
    pub headers: BTreeMap<String, String>,
}

/// Streaming body observer attached by response middleware for one response (`ResponseBodyObserver`).
pub trait ResponseBodyObserver: Send {
    fn chunk(&mut self, bytes: &[u8]);
    fn end(&mut self, outcome: ResponseOutcome);
}

/// Response middleware invoked at every response head (`ResponseObserver`).
pub type ResponseObserver =
    Arc<dyn Fn(&RoutedResponseEvent) -> Option<Box<dyn ResponseBodyObserver>> + Send + Sync>;

/// Shared slot populated with whichever model an `auto`/dynamic route ultimately sent upstream.
pub type ServedModelListener = Arc<dyn Fn(&str) + Send + Sync>;

/// Holder created by `resolve_route` and subscribed to by `ChannelRoutedResponse`.
#[derive(Clone, Default)]
pub struct ServedModelReport {
    pub listener: Arc<Mutex<Option<ServedModelListener>>>,
}

impl std::fmt::Debug for ServedModelReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServedModelReport").finish_non_exhaustive()
    }
}

/// Resolved route payload carried by [`RouteResolution::Ok`].
pub struct ResolvedRoute {
    pub route: Arc<dyn FrontDoorRoute>,
    pub request: Option<RoutedRequest>,
    pub model_choice: Option<ModelChoice>,
    pub requested_model: Option<String>,
    pub served_model: Option<String>,
    pub served_model_report: Option<ServedModelReport>,
}

/// Outcome of resolving a request target to a route (`RouteResolution`).
pub enum RouteResolution {
    Ok(Box<ResolvedRoute>),
    Err { status: u16, message: String },
}

impl std::fmt::Debug for RouteResolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok(resolved) => f
                .debug_struct("RouteResolution::Ok")
                .field("route", &resolved.route.name())
                .field("model_choice", &resolved.model_choice)
                .field("requested_model", &resolved.requested_model)
                .field("served_model", &resolved.served_model)
                .finish_non_exhaustive(),
            Self::Err { status, message } => f
                .debug_struct("RouteResolution::Err")
                .field("status", status)
                .field("message", message)
                .finish(),
        }
    }
}

/// Inputs inspected by [`PipelineDeps::admit`].
#[derive(Clone, Debug)]
pub struct AdmissionRequest {
    pub url: String,
    pub headers: HeaderMap,
    pub forwardable: HeaderMap,
}

/// Verdict returned by [`PipelineDeps::admit`].
#[derive(Clone, Debug)]
pub enum Admission {
    Ok {
        headers: HeaderMap,
        identity: Option<String>,
        launch: Option<FrontDoorLaunch>,
    },
    Rejected {
        message: String,
    },
    Transient(String),
}

/// Admission check callback.
pub type AdmitFn = Arc<dyn Fn(&AdmissionRequest) -> Admission + Send + Sync>;
/// Asynchronous route resolution callback.
pub type ResolveRouteFn = Arc<
    dyn Fn(RoutedRequest) -> Pin<Box<dyn Future<Output = RouteResolution> + Send>> + Send + Sync,
>;
/// Connector list merger callback for `GET /v1/mcp_servers`.
pub type MergeConnectorListFn = Arc<
    dyn Fn(Option<String>, String) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// What a listener of the door's own answers when serving a request fails inside the door.
pub const LISTENER_FAULT_STATUS: u16 = 500;
/// What the CONNECT surface answers for the same fault, as it stands between the client and the real host.
pub const CONNECT_FAULT_STATUS: u16 = 502;

/// Dependencies injected into [`serve_routed`] (`PipelineDeps`).
#[derive(Clone)]
pub struct PipelineDeps {
    /// The status of an answer to a request that failed inside the door.
    pub fault_status: u16,
    pub resolve_route: ResolveRouteFn,
    pub response_observers: Vec<ResponseObserver>,
    pub headroom: Option<Arc<HeadroomHopDeps>>,
    pub headroom_decision: Arc<HeadroomDecision>,
    pub answers_headroom_hop: bool,
    pub canonical_provider: Arc<dyn Fn(&str) -> String + Send + Sync>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
    pub admit: AdmitFn,
    pub merge_connector_list: Option<MergeConnectorListFn>,
    pub lend_web_search: Option<LendWebSearchFn>,
}

impl std::fmt::Debug for PipelineDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipelineDeps")
            .field("observers", &self.response_observers.len())
            .field("has_headroom", &self.headroom.is_some())
            .field("answers_headroom_hop", &self.answers_headroom_hop)
            .finish_non_exhaustive()
    }
}

fn is_valid_client_session_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn client_session_id_of(headers: &HeaderMap) -> Option<String> {
    internal_header_value(headers, CLIENT_SESSION_HEADER).filter(|v| is_valid_client_session_id(v))
}

#[derive(Clone, Default)]
struct ObservedSlots {
    lineage: Arc<Mutex<Option<Lineage>>>,
    model_choice: Arc<Mutex<Option<ModelChoice>>>,
    requested_model: Arc<Mutex<Option<String>>>,
    served_model: Arc<Mutex<Option<String>>>,
}

struct ResponseMeta {
    observers: Vec<ResponseObserver>,
    session: crate::route::SessionIdentity,
    route: String,
    method: String,
    path: String,
    served_path: String,
    received_at: u64,
    via_headroom: bool,
    client_session_id: Option<String>,
    request_class: Option<String>,
    answers_headroom_hop: bool,
    slots: ObservedSlots,
    /// Told when the client leaves before its response is whole, which is what a route's work for it stops on.
    gone: Arc<watch::Sender<bool>>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
}

/// Says the client has gone when dropped while it still waits for its answer.
struct WaitingClient(Option<Arc<watch::Sender<bool>>>);

impl Drop for WaitingClient {
    fn drop(&mut self) {
        if let Some(gone) = self.0.take() {
            gone.send_replace(true);
        }
    }
}

/// Chunks a route may write ahead of what the client has read.
const RESPONSE_CHUNKS_IN_FLIGHT: usize = 32;

/// The client's side of one request: a response head sent once, then chunks through a bounded channel, so a write waits for a slow client. Observers are told of the head before it is sent and of each chunk once the channel has it, then once how the response ended: completed when the route ended it, aborted when the route destroyed or abandoned it or the client went away.
pub struct ChannelRoutedResponse {
    meta: ResponseMeta,
    headers_sent: AtomicBool,
    client_gone: AtomicBool,
    finished: AtomicBool,
    headers_tx: Mutex<Option<oneshot::Sender<Response<BoxBody>>>>,
    /// Set when the route ended the response itself: a body whose sender goes without it is cut short.
    ended: Arc<AtomicBool>,
    body_tx: Mutex<Option<mpsc::Sender<Result<Bytes, io::Error>>>>,
    body_observers: Mutex<Vec<Box<dyn ResponseBodyObserver>>>,
}

impl std::fmt::Debug for ChannelRoutedResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelRoutedResponse")
            .field("route", &self.meta.route)
            .field("headers_sent", &self.headers_sent.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ChannelRoutedResponse {
    fn new(meta: ResponseMeta) -> ChannelResponseParts {
        let (h_tx, h_rx) = oneshot::channel();
        let (b_tx, b_rx) = mpsc::channel(RESPONSE_CHUNKS_IN_FLIGHT);
        let me = Arc::new(Self {
            meta,
            headers_sent: AtomicBool::new(false),
            client_gone: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            ended: Arc::new(AtomicBool::new(false)),
            headers_tx: Mutex::new(Some(h_tx)),
            body_tx: Mutex::new(Some(b_tx)),
            body_observers: Mutex::new(Vec::new()),
        });
        (me, h_rx, Mutex::new(Some(b_rx)))
    }
}

type ChannelResponseParts = (
    Arc<ChannelRoutedResponse>,
    oneshot::Receiver<Response<BoxBody>>,
    Mutex<Option<mpsc::Receiver<Result<Bytes, io::Error>>>>,
);

struct ManagedRoutedResponse {
    inner: Arc<ChannelRoutedResponse>,
    rx_slot: Mutex<Option<mpsc::Receiver<Result<Bytes, io::Error>>>>,
}

impl Drop for ManagedRoutedResponse {
    // A route that lets its response go without ending it has left it unfinished.
    fn drop(&mut self) {
        self.inner.cut_short();
    }
}

impl ChannelRoutedResponse {
    fn observe_body<F>(&self, mut f: F)
    where
        F: FnMut(&mut Box<dyn ResponseBodyObserver>),
    {
        let Ok(mut g) = self.body_observers.lock() else {
            return;
        };
        let existing = std::mem::take(&mut *g);
        let mut kept = Vec::with_capacity(existing.len());
        for mut obs in existing {
            let res = catch_unwind(AssertUnwindSafe(|| {
                f(&mut obs);
            }));
            match res {
                Ok(()) => kept.push(obs),
                Err(_) => {
                    (self.meta.log)(&format!(
                        "front door: response body observer panicked for {}",
                        self.meta.route
                    ));
                }
            }
        }
        *g = kept;
    }

    /// Closes a response its route did not end, which the client then sees as broken off.
    fn cut_short(&self) {
        self.client_gone.store(true, Ordering::SeqCst);
        if let Ok(mut sender) = self.body_tx.lock() {
            *sender = None;
        }
        self.finish(ResponseOutcome::Aborted);
    }

    fn finish(&self, outcome: ResponseOutcome) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        self.observe_body(|obs| obs.end(outcome));
        if let Ok(mut g) = self.body_observers.lock() {
            g.clear();
        }
    }
}

impl RoutedResponse for ManagedRoutedResponse {
    fn headers_sent(&self) -> bool {
        self.inner.headers_sent.load(Ordering::SeqCst)
    }

    fn start(&self, status: u16, headers: BTreeMap<String, String>) {
        let lineage = self
            .inner
            .meta
            .slots
            .lineage
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let model_choice = self
            .inner
            .meta
            .slots
            .model_choice
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let requested_model = self
            .inner
            .meta
            .slots
            .requested_model
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let served_model = self
            .inner
            .meta
            .slots
            .served_model
            .lock()
            .ok()
            .and_then(|g| g.clone());

        let event = RoutedResponseEvent {
            route: self.inner.meta.route.clone(),
            method: self.inner.meta.method.clone(),
            path: self.inner.meta.path.clone(),
            served_path: self.inner.meta.served_path.clone(),
            received_at: self.inner.meta.received_at,
            via_headroom: self.inner.meta.via_headroom,
            lineage,
            model_choice,
            requested_model,
            client_session_id: self.inner.meta.client_session_id.clone(),
            request_class: self.inner.meta.request_class.clone(),
            session: self.inner.meta.session.clone(),
            status,
            headers: headers.clone(),
        };

        let mut body_obs = Vec::new();
        for obs in &self.inner.meta.observers {
            let res = catch_unwind(AssertUnwindSafe(|| obs(&event)));
            match res {
                Ok(Some(b)) => body_obs.push(b),
                Ok(None) => {}
                Err(_) => {
                    (self.inner.meta.log)(&format!(
                        "front door: response observer panicked for {}",
                        self.inner.meta.route
                    ));
                }
            }
        }
        if let Ok(mut g) = self.inner.body_observers.lock() {
            *g = body_obs;
        }

        let mut out_headers = HeaderMap::new();
        for (k, v) in headers {
            if k.eq_ignore_ascii_case(SERVED_MODEL_HEADER) {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(&v),
            ) {
                out_headers.append(hn, hv);
            }
        }
        if self.inner.meta.answers_headroom_hop
            && let Some(ref model) = served_model
            && let Ok(hv) = HeaderValue::from_str(&encode_uri_component(model))
        {
            out_headers.insert(HeaderName::from_static(SERVED_MODEL_HEADER), hv);
        }

        let body = self
            .rx_slot
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .map_or_else(
                || full_body(Bytes::new()),
                |chunks| {
                    let response = Arc::clone(&self.inner);
                    ended_body(
                        chunks,
                        Arc::clone(&self.inner.ended),
                        Box::new(move || {
                            if !response.ended.load(Ordering::SeqCst) {
                                response.meta.gone.send_replace(true);
                            }
                            response.cut_short();
                        }),
                    )
                },
            );

        let mut builder = Response::builder()
            .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
        if let Some(h) = builder.headers_mut() {
            *h = out_headers;
        }
        if let Ok(resp) = builder.body(body)
            && let Ok(mut tx_g) = self.inner.headers_tx.lock()
            && let Some(tx) = tx_g.take()
        {
            let _ = tx.send(resp);
        }
        self.inner.headers_sent.store(true, Ordering::SeqCst);
    }

    fn flush(&self) {}

    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if self.inner.client_gone.load(Ordering::SeqCst)
                || self.inner.finished.load(Ordering::SeqCst)
            {
                return;
            }
            let sender = self.inner.body_tx.lock().ok().and_then(|g| g.clone());
            let Some(tx) = sender else {
                self.inner.client_gone.store(true, Ordering::SeqCst);
                return;
            };
            if tx.send(Ok(chunk.clone())).await.is_err() {
                self.inner.client_gone.store(true, Ordering::SeqCst);
                return;
            }
            self.inner.observe_body(|obs| obs.chunk(&chunk));
        })
    }

    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            if self.inner.client_gone.load(Ordering::SeqCst) {
                self.inner.cut_short();
                return;
            }
            // Told before the body may end, which is when the client's side lets it go.
            self.inner.finish(ResponseOutcome::Completed);
            self.inner.ended.store(true, Ordering::SeqCst);
            if let Ok(mut sender) = self.inner.body_tx.lock() {
                *sender = None;
            }
        })
    }

    fn destroy(&self) {
        self.inner.cut_short();
    }

    fn note_model_choice(&self, choice: ModelChoice) {
        if let Ok(mut g) = self.inner.meta.slots.model_choice.lock() {
            *g = Some(choice);
        }
    }
}

fn create_routed_response(
    meta: ResponseMeta,
) -> (
    Arc<dyn RoutedResponse>,
    oneshot::Receiver<Response<BoxBody>>,
) {
    let (inner, h_rx, rx_slot) = ChannelRoutedResponse::new(meta);
    (Arc::new(ManagedRoutedResponse { inner, rx_slot }), h_rx)
}

/// Answers a request whose route failed: an error when no head has gone, else a response cut short, since no status can be sent any more.
async fn fail_response(response: &Arc<dyn RoutedResponse>, status: u16) {
    if response.headers_sent() {
        response.destroy();
    } else {
        write_simple_error(
            response,
            status,
            "internal error in the agent-shim front door",
        )
        .await;
    }
}

async fn write_simple_error(response: &Arc<dyn RoutedResponse>, status: u16, message: &str) {
    let mut h = BTreeMap::new();
    h.insert("content-type".to_owned(), "application/json".to_owned());
    response.start(status, h);
    response
        .write(Bytes::from(error_body(status, message)))
        .await;
    response.end().await;
}

/// Executes the ordered front-door routing pipeline (`serveRouted`), returning the `http::Response`
/// head immediately so SSE and large bodies stream with full backpressure.
#[allow(clippy::too_many_lines)]
pub async fn serve_routed(
    method: http::Method,
    raw_url: String,
    headers: HeaderMap,
    body: BoxBody,
    deps: Arc<PipelineDeps>,
) -> Response<BoxBody> {
    let (gone, abort) = watch::channel(false);
    let gone = Arc::new(gone);
    // Whatever drops this future before it answers has lost the client.
    let mut waiting = WaitingClient(Some(Arc::clone(&gone)));
    let canonical_url = with_canonical_provider_target(&raw_url, &*deps.canonical_provider);
    let path_only = canonical_url
        .split('?')
        .next()
        .unwrap_or(&canonical_url)
        .to_owned();
    let received_at = (deps.now)();
    let client_session_id = client_session_id_of(&headers);
    let request_class = request_class_of(&headers);
    let slots = ObservedSlots::default();

    let mut identified = identify_request(&headers);
    if let Some(ref p) = identified.session.provider {
        identified.session.provider = Some((deps.canonical_provider)(p));
    }

    let admission_req = AdmissionRequest {
        url: canonical_url.clone(),
        headers,
        forwardable: identified.forwardable_headers,
    };
    let admission = (deps.admit)(&admission_req);
    let (admitted_headers, admitted_identity, admitted_launch) = match admission {
        Admission::Ok {
            headers: h,
            identity,
            launch,
        } => (h, identity, launch),
        Admission::Transient(fault) => {
            (deps.log)(&format!(
                "front door: a request could not be admitted because its launch registry read failed for the moment ({fault}); it was answered as retryable"
            ));
            let (resp, h_rx) = create_routed_response(ResponseMeta {
                observers: deps.response_observers.clone(),
                session: identified.session,
                route: "(unadmitted)".to_owned(),
                method: method.as_str().to_owned(),
                path: path_only.clone(),
                served_path: path_only,
                received_at,
                via_headroom: false,
                client_session_id,
                request_class,
                answers_headroom_hop: deps.answers_headroom_hop,
                slots,
                gone,
                log: Arc::clone(&deps.log),
            });
            write_simple_error(
                &resp,
                503,
                &format!("the front door could not read its launch registry just now ({fault}); try the request again"),
            )
            .await;
            return h_rx
                .await
                .unwrap_or_else(|_| Response::builder().status(503).body(full_body("")).unwrap());
        }
        Admission::Rejected { message } => {
            let (resp, h_rx) = create_routed_response(ResponseMeta {
                observers: deps.response_observers.clone(),
                session: identified.session,
                route: "(unauthorized)".to_owned(),
                method: method.as_str().to_owned(),
                path: path_only.clone(),
                served_path: path_only,
                received_at,
                via_headroom: false,
                client_session_id,
                request_class,
                answers_headroom_hop: deps.answers_headroom_hop,
                slots,
                gone,
                log: Arc::clone(&deps.log),
            });
            write_simple_error(&resp, 401, &message).await;
            return h_rx
                .await
                .unwrap_or_else(|_| Response::builder().status(401).body(full_body("")).unwrap());
        }
    };

    // The route is told whose launch admitted the request; the observers see the session as the request stated it.
    let mut routed_session = identified.session.clone();
    if routed_session.identity.is_none() {
        routed_session.identity.clone_from(&admitted_identity);
    }
    routed_session.launch = admitted_launch;

    let unlent = RoutedRequest {
        method: method.clone(),
        url: canonical_url.clone(),
        headers: admitted_headers,
        body,
        abort: abort.clone(),
        session: routed_session,
        door_scoped: false,
    };

    let lent = with_lent_web_search(
        unlent,
        admitted_identity.as_deref(),
        deps.lend_web_search.as_ref(),
    )
    .await;
    let resolution = match lent {
        Ok(routed) => (deps.resolve_route)(routed).await,
        Err(reason) => {
            (deps.log)(&format!("request {method} {path_only} failed: {reason}"));
            RouteResolution::Err {
                status: deps.fault_status,
                message: "internal error in the agent-shim front door".to_owned(),
            }
        }
    };
    let (route, resolved_req, res_choice, res_req_model, res_report) = match resolution {
        RouteResolution::Err { status, message } => {
            let (resp, h_rx) = create_routed_response(ResponseMeta {
                observers: deps.response_observers.clone(),
                session: identified.session,
                route: "(unrouted)".to_owned(),
                method: method.as_str().to_owned(),
                path: path_only.clone(),
                served_path: path_only,
                received_at,
                via_headroom: false,
                client_session_id,
                request_class,
                answers_headroom_hop: deps.answers_headroom_hop,
                slots,
                gone,
                log: Arc::clone(&deps.log),
            });
            write_simple_error(&resp, status, &message).await;
            return h_rx.await.unwrap_or_else(|_| {
                Response::builder()
                    .status(status)
                    .body(full_body(""))
                    .unwrap()
            });
        }
        RouteResolution::Ok(resolved) => (
            resolved.route,
            resolved.request,
            resolved.model_choice,
            resolved.requested_model,
            resolved.served_model_report,
        ),
    };

    if deps.answers_headroom_hop
        && let Some(ref report) = res_report
        && let Ok(mut listener) = report.listener.lock()
    {
        let served_model = Arc::clone(&slots.served_model);
        *listener = Some(Arc::new(move |model| {
            if let Ok(mut sent) = served_model.lock() {
                *sent = Some(model.to_owned());
            }
        }));
    }
    if let Some(choice) = res_choice
        && let Ok(mut g) = slots.model_choice.lock()
    {
        *g = Some(choice);
    }
    if let Some(rm) = res_req_model
        && let Ok(mut g) = slots.requested_model.lock()
    {
        *g = Some(rm);
    }

    let wants_headroom = if let Some(ref hr) = deps.headroom {
        let hr_clone = Arc::clone(hr);
        deps.headroom_decision
            .decide(
                identified.session.session_id.as_deref(),
                identified.session.headroom,
                (deps.now)(),
                Box::pin(async move { headroom_ready(&hr_clone).await }),
            )
            .await
    } else {
        false
    };
    let via_headroom = wants_headroom && route.headroom_eligible() && deps.headroom.is_some();

    let Some(effective_req) = resolved_req else {
        // Callers providing RouteResolution::Ok always supply request or let resolve_route hand back unconsumed request.
        return Response::builder()
            .status(deps.fault_status)
            .body(full_body(error_body(
                deps.fault_status,
                "internal error in the agent-shim front door",
            )))
            .unwrap();
    };

    let served_path = effective_req
        .url
        .split('?')
        .next()
        .unwrap_or(&effective_req.url)
        .to_owned();

    let (response, headers_rx) = create_routed_response(ResponseMeta {
        observers: deps.response_observers.clone(),
        session: identified.session,
        route: route.name().to_owned(),
        method: method.as_str().to_owned(),
        path: path_only.clone(),
        served_path,
        received_at,
        via_headroom,
        client_session_id,
        request_class,
        answers_headroom_hop: deps.answers_headroom_hop,
        slots: slots.clone(),
        gone,
        log: Arc::clone(&deps.log),
    });

    let deps_clone = Arc::clone(&deps);
    tokio::spawn(async move {
        if let Err(err) = route.observe_dispatch(&effective_req) {
            if !*abort.borrow() {
                (deps_clone.log)(&format!("front door: route {} failed: {err}", route.name()));
                fail_response(&response, deps_clone.fault_status).await;
            }
            return;
        }

        let served_response: Arc<dyn RoutedResponse> = if let Some(ref merge) =
            deps_clone.merge_connector_list
            && effective_req.method == http::Method::GET
            && path_only == MCP_SERVERS_PATH
        {
            let merge_fn = Arc::clone(merge);
            let id_opt = effective_req.session.identity.clone();
            let transform: ResponseTransformFn = Arc::new(move |_st, _hdr, body_text| {
                let id_c = id_opt.clone();
                let mf = Arc::clone(&merge_fn);
                Box::pin(async move { mf(id_c, body_text).await })
            });
            Arc::new(BufferingRoutedResponse::new(
                Arc::clone(&response),
                transform,
            ))
        } else {
            Arc::clone(&response)
        };

        if via_headroom && let Some(ref hr) = deps_clone.headroom {
            let upstream = route.headroom_upstream().map(ToOwned::to_owned);
            let slots_facts = slots.clone();
            let report_c = res_report.clone();
            let res = apply_headroom_hop(
                effective_req,
                served_response,
                upstream.as_deref(),
                hr,
                move |facts| {
                    if let Ok(mut g) = slots_facts.lineage.lock() {
                        *g = facts.lineage;
                    }
                    if let Ok(mut g) = slots_facts.requested_model.lock() {
                        *g = facts.requested_model;
                    }
                },
                move |model| {
                    if let Some(ref report) = report_c
                        && let Ok(g) = report.listener.lock()
                        && let Some(ref cb) = *g
                    {
                        cb(model);
                    }
                },
            )
            .await;
            if let Err(err) = res
                && !*abort.borrow()
            {
                (deps_clone.log)(&format!("front door: route {} failed: {err}", route.name()));
                fail_response(&response, deps_clone.fault_status).await;
            }
        } else {
            // A route that panics has failed as one that returned an error would: the request is answered, or its response cut short, and the log says why.
            let serving = Arc::clone(&route);
            let served = tokio::spawn(async move {
                serving.serve(effective_req, served_response).await;
            })
            .await;
            if let Err(failed) = served
                && !*abort.borrow()
            {
                (deps_clone.log)(&format!(
                    "front door: route {} failed: {failed}",
                    route.name()
                ));
                fail_response(&response, deps_clone.fault_status).await;
            }
        }
    });

    let answered = headers_rx.await;
    waiting.0 = None;
    answered.unwrap_or_else(|_| {
        Response::builder()
            .status(deps.fault_status)
            .header(CONTENT_TYPE, "application/json")
            .body(full_body(error_body(
                deps.fault_status,
                "internal error in the agent-shim front door",
            )))
            .unwrap()
    })
}

/// Registry-backed admission for client-facing listeners.
#[must_use]
pub fn admit_launch(registry: Arc<LiveSessionRegistry>) -> AdmitFn {
    let _ = is_live_capability;
    Arc::new(move |req| {
        let token = internal_header_value(&req.headers, AUTH_HEADER);
        let Some(ref tok) = token else {
            return Admission::Rejected {
                message: "agent-shim front door: this request carries no capability from a live agent-shim launch".to_owned(),
            };
        };
        let admitted = || {
            if !registry.admits(tok)? {
                return Ok(Admission::Rejected {
                    message: "agent-shim front door: this request carries no capability from a live agent-shim launch".to_owned(),
                });
            }
            Ok(Admission::Ok {
                headers: req.forwardable.clone(),
                identity: registry.identity_of(tok)?,
                launch: registry.launch_of_token(tok)?,
            })
        };
        // A registry that cannot be read says nothing of the launch, so the request is asked for again and never refused as no launch's.
        admitted().unwrap_or_else(|error: std::io::Error| {
            Admission::Transient(LocalStateFault::from_io(&error).detail().to_owned())
        })
    })
}

/// Hop-secret & credential-custody admission for the plain-HTTP direct listener.
#[must_use]
pub fn admit_hop(hop_secret: String, custody: Arc<CredentialCustody>) -> AdmitFn {
    Arc::new(move |req| {
        let presented = internal_header_value(&req.headers, HOP_SECRET_HEADER);
        if presented.as_deref() != Some(hop_secret.as_str()) {
            return Admission::Rejected {
                message: "agent-shim front door: the direct listener serves only this door's own headroom hop".to_owned(),
            };
        }
        let hop_id = internal_header_value(&req.headers, HOP_ID_HEADER);
        let pathname = req.url.split('?').next().unwrap_or(&req.url);
        let provider = parse_provider_path(pathname)
            .map(|(p, _)| p)
            .or_else(|| internal_header_value(&req.headers, PROVIDER_HEADER));
        let Some((hid, prov)) = hop_id.zip(provider) else {
            return Admission::Rejected {
                message: "agent-shim front door: this request names no live headroom hop for its provider".to_owned(),
            };
        };
        let Some(creds) = custody.redeem(&hid, &prov) else {
            return Admission::Rejected {
                message: "agent-shim front door: this request names no live headroom hop for its provider".to_owned(),
            };
        };
        Admission::Ok {
            headers: restore_credentials(&req.forwardable, &creds),
            identity: None,
            launch: None,
        }
    })
}

/// Shared assembly dependencies constructing both client-facing and direct [`PipelineDeps`].
pub struct DoorPipelineDeps {
    pub resolve_route: ResolveRouteFn,
    pub registry: Arc<LiveSessionRegistry>,
    pub headroom_socket: Arc<dyn Fn() -> Option<HeadroomSocketTarget> + Send + Sync>,
    pub hop_secret: String,
    pub headroom_decision: Arc<HeadroomDecision>,
    pub custody: Arc<CredentialCustody>,
    pub response_observers: Vec<ResponseObserver>,
    pub canonical_provider: Arc<dyn Fn(&str) -> String + Send + Sync>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
    pub merge_connector_list: Option<MergeConnectorListFn>,
    pub lend_web_search: Option<LendWebSearchFn>,
}

impl std::fmt::Debug for DoorPipelineDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DoorPipelineDeps")
            .field("observers", &self.response_observers.len())
            .finish_non_exhaustive()
    }
}

/// Builds `(client_facing, direct)` [`PipelineDeps`] sharing the same registry, custody,
/// and per-session headroom decision (`createDoorPipelines`).
#[must_use]
pub fn create_door_pipelines(deps: DoorPipelineDeps) -> (Arc<PipelineDeps>, Arc<PipelineDeps>) {
    let client_facing = Arc::new(PipelineDeps {
        fault_status: LISTENER_FAULT_STATUS,
        resolve_route: Arc::clone(&deps.resolve_route),
        response_observers: deps.response_observers,
        admit: admit_launch(deps.registry),
        headroom: Some(Arc::new(HeadroomHopDeps {
            headroom_socket: deps.headroom_socket,
            hop_secret: deps.hop_secret.clone(),
            custody: Arc::clone(&deps.custody),
            log: Arc::clone(&deps.log),
        })),
        headroom_decision: Arc::clone(&deps.headroom_decision),
        answers_headroom_hop: false,
        canonical_provider: Arc::clone(&deps.canonical_provider),
        now: Arc::clone(&deps.now),
        log: Arc::clone(&deps.log),
        merge_connector_list: deps.merge_connector_list,
        lend_web_search: deps.lend_web_search,
    });

    let direct = Arc::new(PipelineDeps {
        fault_status: LISTENER_FAULT_STATUS,
        resolve_route: deps.resolve_route,
        response_observers: Vec::new(),
        admit: admit_hop(deps.hop_secret, deps.custody),
        headroom: None,
        headroom_decision: deps.headroom_decision,
        answers_headroom_hop: true,
        canonical_provider: deps.canonical_provider,
        now: deps.now,
        log: deps.log,
        merge_connector_list: None,
        lend_web_search: None,
    });

    (client_facing, direct)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headroom_routing::empty_routing_setting;
    use crate::state::{FrontDoorSession, RealDoorFs, write_front_door_session};
    use http::Method;
    use http_body_util::BodyExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    struct TestRoute(&'static str, ServedModelReport);
    impl FrontDoorRoute for TestRoute {
        fn name(&self) -> &str {
            self.0
        }
        fn headroom_eligible(&self) -> bool {
            false
        }
        fn headroom_upstream(&self) -> Option<&str> {
            None
        }
        fn serve<'a>(
            &'a self,
            req: RoutedRequest,
            response: Arc<dyn RoutedResponse>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            let listener = self.1.listener.lock().unwrap().clone();
            if let Some(listener) = listener {
                listener("real-served/1");
            }
            Box::pin(async move {
                // Ensure internal headers were stripped before route saw request!
                assert!(req.headers.get(AUTH_HEADER).is_none());
                let mut h = BTreeMap::new();
                h.insert("content-type".to_owned(), "application/json".to_owned());
                h.insert(SERVED_MODEL_HEADER.to_owned(), "spoofed".to_owned());
                response.note_model_choice(ModelChoice {
                    requested: "sonnet".to_owned(),
                    providers: vec!["a".to_owned(), "b".to_owned()],
                });
                response.start(200, h);
                response
                    .write(Bytes::from_static(br#"{"servers":[]}"#))
                    .await;
                response.end().await;
            })
        }
    }

    #[tokio::test]
    async fn pipeline_enforces_admission_strips_spoofed_served_model_and_merges_mcp_servers() {
        let dir = std::env::temp_dir().join(format!("agent-shim-pipe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fs = Arc::new(RealDoorFs);
        let sessions_dir = dir.join("sessions");
        write_front_door_session(
            fs.as_ref(),
            &sessions_dir,
            &FrontDoorSession {
                pid: 10,
                started_at: 1,
                token: "live-tok".to_owned(),
                supervisor_pid: Some(1),
                session_id: Some("s1".to_owned()),
                identity: Some("id-work".to_owned()),
                models: None,
                config_dir: None,
                claude_version: None,
            },
        )
        .unwrap();
        let registry = Arc::new(LiveSessionRegistry::new(fs, sessions_dir));
        let custody = Arc::new(CredentialCustody::new());
        let observed = Arc::new(Mutex::new(Vec::<(String, usize, ResponseOutcome)>::new()));
        let obs_c = Arc::clone(&observed);

        struct Obs {
            route: String,
            bytes: usize,
            out: Arc<Mutex<Vec<(String, usize, ResponseOutcome)>>>,
        }
        impl ResponseBodyObserver for Obs {
            fn chunk(&mut self, bytes: &[u8]) {
                self.bytes += bytes.len();
            }
            fn end(&mut self, outcome: ResponseOutcome) {
                self.out
                    .lock()
                    .unwrap()
                    .push((self.route.clone(), self.bytes, outcome));
            }
        }
        let seen_urls = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_urls_c = Arc::clone(&seen_urls);
        let observer: ResponseObserver = Arc::new(move |ev| {
            if ev.route == "provider:a" && ev.path == "/v1/mcp_servers" {
                assert_eq!(ev.client_session_id.as_deref(), Some("conv_123"));
            }
            Some(Box::new(Obs {
                route: ev.route.clone(),
                bytes: 0,
                out: Arc::clone(&obs_c),
            }))
        });

        let (client_deps, direct_deps) = create_door_pipelines(DoorPipelineDeps {
            resolve_route: Arc::new(move |req| {
                seen_urls_c.lock().unwrap().push(req.url.clone());
                Box::pin(async move {
                    let report = ServedModelReport::default();
                    RouteResolution::Ok(Box::new(ResolvedRoute {
                        route: Arc::new(TestRoute("provider:a", report.clone())),
                        request: Some(req),
                        model_choice: None,
                        requested_model: Some("sonnet".to_owned()),
                        served_model: Some("real-served/1".to_owned()),
                        served_model_report: Some(report),
                    }))
                })
            }),
            registry,
            headroom_socket: Arc::new(|| None),
            hop_secret: "hop-secret".to_owned(),
            headroom_decision: Arc::new(HeadroomDecision::new(Arc::new(empty_routing_setting))),
            custody: Arc::clone(&custody),
            response_observers: vec![observer],
            canonical_provider: Arc::new(|n| {
                if n == "legacy" {
                    "modern".to_owned()
                } else {
                    n.to_owned()
                }
            }),
            now: Arc::new(|| 1_000),
            log: Arc::new(|_| {}),
            merge_connector_list: Some(Arc::new(|id, body| {
                Box::pin(async move {
                    Ok(format!(
                        r#"{{"id":{},"orig":{body}}}"#,
                        serde_json::to_string(&id).unwrap()
                    ))
                })
            })),
            lend_web_search: None,
        });

        // 1. Unauthorized rejected 401
        let unauth = serve_routed(
            Method::GET,
            "/v1/mcp_servers".to_owned(),
            HeaderMap::new(),
            full_body(""),
            Arc::clone(&client_deps),
        )
        .await;
        assert_eq!(unauth.status().as_u16(), 401);

        // 2. Authorized GET /v1/mcp_servers merges connector list and strips spoofed SERVED_MODEL_HEADER
        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_static(AUTH_HEADER),
            HeaderValue::from_static("live-tok"),
        );
        h.insert(
            HeaderName::from_static(CLIENT_SESSION_HEADER),
            HeaderValue::from_static("conv_123"),
        );
        let ok_resp = serve_routed(
            Method::GET,
            "/v1/mcp_servers".to_owned(),
            h.clone(),
            full_body(""),
            Arc::clone(&client_deps),
        )
        .await;
        assert_eq!(ok_resp.status().as_u16(), 200);
        assert!(ok_resp.headers().get(SERVED_MODEL_HEADER).is_none());
        let body = ok_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            r#"{"id":"id-work","orig":{"servers":[]}}"#
        );

        // 2b. Canonical provider rewrites /providers/legacy/... to /providers/modern/...
        let canon_resp = serve_routed(
            Method::POST,
            "/providers/legacy/v1/messages".to_owned(),
            h,
            full_body("{}"),
            Arc::clone(&client_deps),
        )
        .await;
        assert_eq!(canon_resp.status().as_u16(), 200);
        let _ = canon_resp.into_body().collect().await;
        assert!(
            seen_urls
                .lock()
                .unwrap()
                .iter()
                .any(|u| u == "/providers/modern/v1/messages")
        );

        // 3. Direct pipeline restores credential and attaches encoded SERVED_MODEL_HEADER
        let mut raw_h = HeaderMap::new();
        raw_h.insert(
            "authorization",
            HeaderValue::from_static("Bearer secret-key"),
        );
        let seq = custody.sequester(&raw_h, "modern");
        let mut hop_h = seq.headers;
        hop_h.insert(
            HeaderName::from_static(HOP_SECRET_HEADER),
            HeaderValue::from_static("hop-secret"),
        );
        hop_h.insert(
            HeaderName::from_static(HOP_ID_HEADER),
            HeaderValue::from_str(&seq.hop_id).unwrap(),
        );
        hop_h.insert(
            HeaderName::from_static(PROVIDER_HEADER),
            HeaderValue::from_static("modern"),
        );
        let direct_resp = serve_routed(
            Method::POST,
            "/v1/messages".to_owned(),
            hop_h,
            full_body("{}"),
            direct_deps,
        )
        .await;
        assert_eq!(direct_resp.status().as_u16(), 200);
        assert_eq!(
            direct_resp.headers().get(SERVED_MODEL_HEADER).unwrap(),
            "real-served%2F1"
        );
        let _ = direct_resp.into_body().collect().await;
        custody.release(&seq.hop_id);
        assert!(!observed.lock().unwrap().is_empty());

        let _ = (
            PathBuf::from(&dir),
            AtomicU64::new(0),
            AtomicOrdering::Relaxed,
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
