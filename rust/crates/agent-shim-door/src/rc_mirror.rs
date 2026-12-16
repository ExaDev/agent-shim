//! Upstream Remote Control mirroring relay, multi-controller hub, bounded shutdown, and
//! production wiring for self-hosted & real-login tap sessions matching
//! `src/frontdoor/{rcMirrorRelay,rcMirrorHub,rcMirrorShutdown,rcMirrorWiring,rcTapMirror,rcSelfHostWiring}.ts`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_shim_core::config_store::ConfigFs;
use agent_shim_core::credentials::lending::{
    IdentityGrantView, lender_login_usable, rc_controllers_of, read_lender_login,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{IdentityGrant, grants_from_value, list_identities};
use agent_shim_net::http_client::PooledHttpClient;
use agent_shim_net::http_server::random_uuid_v4;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::events::{RcSessionEndReason, RcSessionTransition};
use crate::lending::{DoorLenderLoginPort, parse_tool_logins};
use crate::provider_route::DoorConfigFs;
use crate::rc_self_host::{
    OwnsPeerFn, RcSelfHostBackfill, RcSelfHostDeps, RcSelfHostLaunchCheckDeps, RcSelfHostObserver,
    RcSelfHostSurface, backfill_rc_self_host_identity, create_rc_self_host_launch_check,
    create_rc_self_host_surface, default_random_token, read_rc_self_host_record,
};
use crate::rc_sessions::{
    RcSessionRegistryReader, RcTrackerConfig, RcTrackerHooks, RealRcSessionRegistryFs,
    is_pid_running, rc_registry_identities_of,
};
use crate::rc_stream::{
    RcUpstreamErrorKind, RcUpstreamPorts, RcUpstreamWorker, RcWorkerBridge, RcWorkerClientEvent,
    RealRcUpstreamPorts,
};
use crate::rc_web_fetch::{rc_web_fetch_allows_private_from_env, real_rc_web_fetch};
use crate::rc_writes::{
    DEFAULT_RC_UPSTREAM_TIMEOUT_MS, RcDialTarget, RcEventDial, RcWriteStatePort,
    inject_rc_client_payload,
};
use crate::state::{DoorFs, FrontDoorLaunch};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum consecutive read/open failures absorbed before a mirror relay gives up (`8`).
pub const MIRROR_MAX_CONSECUTIVE_FAILURES: u32 = 8;
/// Maximum retry backoff between mirror reconnect attempts (`300_000` ms).
pub const MIRROR_MAX_BACKOFF_MS: u64 = 300_000;
/// Fallback title when neither the registry nor create request provides a session title.
pub const MIRROR_FALLBACK_TITLE: &str = "agent-shim mirror";
/// Minimum interval between session registry reads used for mirror title synchronization (`10 s`).
pub const MIRROR_TITLE_CHECK_INTERVAL_MS: u64 = 10_000;
/// Maximum shutdown grace wait for upstream `archive` calls before exiting (`5 s`).
pub const RC_MIRROR_SHUTDOWN_BUDGET_MS: u64 = 5_000;

const CONTROLLER_LOGIN_GRACE_MS: u64 = 60_000;
const MIRROR_RETRY_MS: u64 = 3_000;
const MS_PER_SECOND: u64 = 1_000;
const SESSION_ID_FIELD: &str = "session_id";
const CONTROL_RESPONSE_TYPE: &str = "control_response";
const ANTHROPIC_VERSION_HEADER: (&str, &str) = ("anthropic-version", "2023-06-01");
const ANTHROPIC_BETA_OAUTH: (&str, &str) = ("anthropic-beta", "oauth-2025-04-20");

// ---------------------------------------------------------------------------
// Shared Pending Claim Guard (rcMirrorRelay.ts)
// ---------------------------------------------------------------------------

/// First-answer claim tracker shared across every mirrored view of one session so a pending
/// `control_request` answered from one client view cannot be answered again from another.
#[derive(Clone, Default)]
pub struct RcPendingClaims {
    answered: Arc<Mutex<HashSet<String>>>,
}

impl RcPendingClaims {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks `request_id` answered and returns `true` only on the first call for that ID.
    #[must_use]
    pub fn claim(&self, request_id: &str) -> bool {
        let Ok(mut set) = self.answered.lock() else {
            return false;
        };
        set.insert(request_id.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Relay Loop (rcMirrorRelay.ts)
// ---------------------------------------------------------------------------

/// Terminal reason reported once an [`RcMirrorHandle`] settles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RcMirrorEnd {
    Stopped,
    EndedUpstream,
    GaveUp,
}

/// Callback subscribed to worker output payloads emitted by the mirrored session.
pub type RcMirrorWorkerListener = Arc<dyn Fn(&Map<String, Value>) + Send + Sync>;
/// Detacher returned by [`RcMirrorLocal::subscribe_worker_events`].
pub type RcDetachFn = Box<dyn FnOnce() + Send + Sync>;
/// Sleep hook used by mirror reconnect backoff (`tokio::time::sleep` in production).
pub type RcSleepFn = Arc<dyn Fn(u64) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
/// Log line sink used across the Remote Control mirror relay and hub.
pub type RcMirrorLogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Local session interface relayed to and from an upstream mirror session.
pub struct RcMirrorLocal {
    pub subscribe_worker_events: Arc<dyn Fn(RcMirrorWorkerListener) -> RcDetachFn + Send + Sync>,
    pub inject_client_event: Arc<dyn Fn(Map<String, Value>) + Send + Sync>,
}

/// Dependencies for [`start_rc_mirror`].
pub struct RcMirrorDeps {
    pub worker: Arc<RcUpstreamWorker>,
    pub mirror_session_id: String,
    pub local: RcMirrorLocal,
    pub claims: RcPendingClaims,
    pub sleep: RcSleepFn,
    pub retry_ms: u64,
    pub log: Option<RcMirrorLogFn>,
}

/// Running mirror relay handle allowing cancellation via [`Self::stop`] and awaiting termination.
#[derive(Clone)]
pub struct RcMirrorHandle {
    stop_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<Option<RcMirrorEnd>>,
}

impl RcMirrorHandle {
    /// Signals the relay loop and outbound worker writer to stop cleanly.
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    /// Waits until the relay finishes and returns its terminal [`RcMirrorEnd`] reason.
    pub async fn done(&self) -> RcMirrorEnd {
        let mut rx = self.done_rx.clone();
        loop {
            if let Some(end) = *rx.borrow() {
                return end;
            }
            if rx.changed().await.is_err() {
                return RcMirrorEnd::Stopped;
            }
        }
    }
}

enum OutboundWork {
    WorkerEvent(Map<String, Value>),
    DeliveryAck(String),
}

fn backoff_ms(retry_ms: u64, failures: u32, retry_after_seconds: Option<u64>) -> u64 {
    let shift = failures.saturating_sub(1).min(30);
    let exponential = retry_ms.saturating_mul(1u64 << shift);
    let named = retry_after_seconds.map_or(0, |s| s.saturating_mul(MS_PER_SECOND));
    exponential.max(named).min(MIRROR_MAX_BACKOFF_MS)
}

fn answered_request_id(payload: &Map<String, Value>) -> Option<&str> {
    payload
        .get("response")
        .and_then(Value::as_object)
        .and_then(|r| r.get("request_id"))
        .and_then(Value::as_str)
}

fn admit_client_event(
    event: &RcWorkerClientEvent,
    delivered: &mut HashSet<String>,
    claims: &RcPendingClaims,
) -> bool {
    if let Some(uuid) = event.payload.get("uuid").and_then(Value::as_str)
        && !delivered.insert(uuid.to_owned())
    {
        return false;
    }
    if event.payload.get("type").and_then(Value::as_str) == Some(CONTROL_RESPONSE_TYPE)
        && let Some(req_id) = event.payload.as_object().and_then(answered_request_id)
    {
        return claims.claim(req_id);
    }
    true
}

fn mirror_log(log: &Option<RcMirrorLogFn>, line: &str) {
    if let Some(cb) = log {
        cb(line);
    }
}

/// Starts a bidirectional relay between a local session and an upstream mirror session.
#[must_use]
pub fn start_rc_mirror(deps: RcMirrorDeps) -> RcMirrorHandle {
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (done_tx, done_rx) = watch::channel(None);

    let mirror_session_id = deps.mirror_session_id;
    let worker = Arc::clone(&deps.worker);
    let log = deps.log;
    let claims = deps.claims;
    let sleep = deps.sleep;
    let retry_ms = deps.retry_ms;
    let inject_client = Arc::clone(&deps.local.inject_client_event);

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundWork>();
    let (ready_tx, mut ready_rx) = watch::channel(false);
    let current_bridge: Arc<Mutex<Option<RcWorkerBridge>>> = Arc::new(Mutex::new(None));

    let out_tx_listener = out_tx.clone();
    let detach =
        (deps.local.subscribe_worker_events)(Arc::new(move |payload: &Map<String, Value>| {
            let _ = out_tx_listener.send(OutboundWork::WorkerEvent(payload.clone()));
        }));

    // Serialized outbound poster waiting on initial bridge before posting queued worker events.
    let writer_worker = Arc::clone(&worker);
    let writer_bridge = Arc::clone(&current_bridge);
    let writer_sid = mirror_session_id.clone();
    let writer_log = log.clone();
    let mut writer_stop = stop_tx.subscribe();
    tokio::spawn(async move {
        loop {
            if *ready_rx.borrow() {
                break;
            }
            tokio::select! {
                res = ready_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
                _ = writer_stop.changed() => return,
            }
        }
        loop {
            let work = tokio::select! {
                w = out_rx.recv() => match w {
                    Some(item) => item,
                    None => break,
                },
                _ = writer_stop.changed() => break,
            };
            let bridge_opt = writer_bridge.lock().ok().and_then(|g| g.clone());
            let Some(bridge) = bridge_opt else {
                continue;
            };
            if *writer_stop.borrow() {
                break;
            }
            match work {
                OutboundWork::WorkerEvent(payload) => {
                    if let Err(err) = writer_worker
                        .post_events(
                            &writer_sid,
                            &bridge,
                            vec![json!({ "payload": Value::Object(payload) })],
                        )
                        .await
                    {
                        mirror_log(
                            &writer_log,
                            &format!(
                                "rc mirror {writer_sid}: posting a worker event failed: {}",
                                err.message
                            ),
                        );
                    }
                }
                OutboundWork::DeliveryAck(event_id) => {
                    let _ = writer_worker
                        .post_delivery(&writer_sid, &bridge, &[event_id])
                        .await;
                }
            }
        }
    });

    tokio::spawn(async move {
        let mut failures: u32 = 0;
        let mut delivered: HashSet<String> = HashSet::new();
        let mut last_sequence_num: Option<u64> = None;

        let end = loop {
            if *stop_rx.borrow() {
                break RcMirrorEnd::Stopped;
            }
            let mut delay_ms = retry_ms;

            let bridge_step: Result<RcWorkerBridge, _> = {
                let existing = current_bridge.lock().ok().and_then(|g| g.clone());
                match existing {
                    Some(b) => Ok(b),
                    None => worker.bridge(&mirror_session_id).await,
                }
            };

            match bridge_step {
                Ok(bridge) => {
                    if let Ok(mut g) = current_bridge.lock() {
                        *g = Some(bridge.clone());
                    }
                    let _ = ready_tx.send(true);
                    let mut stream_had_event = false;
                    let read_res = worker
                        .read_client_events(
                            &mirror_session_id,
                            &bridge,
                            last_sequence_num,
                            |ev| {
                                stream_had_event = true;
                                last_sequence_num = Some(ev.sequence_num);
                                if let Some(ref eid) = ev.event_id {
                                    let _ = out_tx.send(OutboundWork::DeliveryAck(eid.clone()));
                                }
                                if admit_client_event(&ev, &mut delivered, &claims)
                                    && let Some(obj) = ev.payload.as_object()
                                {
                                    inject_client(obj.clone());
                                }
                            },
                            stop_rx.clone(),
                        )
                        .await;
                    if stream_had_event {
                        failures = 0;
                    }
                    match read_res {
                        Ok(()) => {
                            failures = 0;
                        }
                        Err(err) => {
                            if err.kind == RcUpstreamErrorKind::SessionEnded {
                                mirror_log(
                                    &log,
                                    &format!(
                                        "rc mirror {mirror_session_id}: the mirror session ended upstream, so the relay ends"
                                    ),
                                );
                                break RcMirrorEnd::EndedUpstream;
                            }
                            if err.kind == RcUpstreamErrorKind::Malformed && !*stop_rx.borrow() {
                                mirror_log(
                                    &log,
                                    &format!(
                                        "rc mirror {mirror_session_id}: {}, which a retry cannot fix, so the relay ends",
                                        err.message
                                    ),
                                );
                                break RcMirrorEnd::GaveUp;
                            }
                            if err.kind == RcUpstreamErrorKind::AuthRefused
                                && let Ok(mut g) = current_bridge.lock()
                            {
                                *g = None;
                            }
                            failures = failures.saturating_add(1);
                            if !*stop_rx.borrow() {
                                if failures >= MIRROR_MAX_CONSECUTIVE_FAILURES {
                                    mirror_log(
                                        &log,
                                        &format!(
                                            "rc mirror {mirror_session_id}: gave up after {failures} failures in a row, the last being: {}",
                                            err.message
                                        ),
                                    );
                                    break RcMirrorEnd::GaveUp;
                                }
                                mirror_log(
                                    &log,
                                    &format!(
                                        "rc mirror {mirror_session_id}: the read stream ended: {}",
                                        err.message
                                    ),
                                );
                                delay_ms = backoff_ms(
                                    retry_ms,
                                    failures,
                                    (err.kind == RcUpstreamErrorKind::Throttled)
                                        .then_some(err.retry_after_seconds)
                                        .flatten(),
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    if err.kind == RcUpstreamErrorKind::SessionEnded {
                        mirror_log(
                            &log,
                            &format!(
                                "rc mirror {mirror_session_id}: the mirror session ended upstream, so the relay ends"
                            ),
                        );
                        break RcMirrorEnd::EndedUpstream;
                    }
                    if err.kind == RcUpstreamErrorKind::Malformed && !*stop_rx.borrow() {
                        mirror_log(
                            &log,
                            &format!(
                                "rc mirror {mirror_session_id}: {}, which a retry cannot fix, so the relay ends",
                                err.message
                            ),
                        );
                        break RcMirrorEnd::GaveUp;
                    }
                    failures = failures.saturating_add(1);
                    if !*stop_rx.borrow() {
                        if failures >= MIRROR_MAX_CONSECUTIVE_FAILURES {
                            mirror_log(
                                &log,
                                &format!(
                                    "rc mirror {mirror_session_id}: gave up after {failures} failures in a row, the last being: {}",
                                    err.message
                                ),
                            );
                            break RcMirrorEnd::GaveUp;
                        }
                        mirror_log(
                            &log,
                            &format!(
                                "rc mirror {mirror_session_id}: the read stream ended: {}",
                                err.message
                            ),
                        );
                        delay_ms = backoff_ms(
                            retry_ms,
                            failures,
                            (err.kind == RcUpstreamErrorKind::Throttled)
                                .then_some(err.retry_after_seconds)
                                .flatten(),
                        );
                    }
                }
            }

            if *stop_rx.borrow() {
                break RcMirrorEnd::Stopped;
            }
            tokio::select! {
                _ = (sleep)(delay_ms) => {}
                _ = stop_rx.changed() => break RcMirrorEnd::Stopped,
            }
        };

        detach();
        drop(out_tx);
        let _ = done_tx.send(Some(end));
    });

    RcMirrorHandle { stop_tx, done_rx }
}

// ---------------------------------------------------------------------------
// Mirror Hub (rcMirrorHub.ts) & Shutdown Budget (rcMirrorShutdown.ts)
// ---------------------------------------------------------------------------

/// Configured identity entry evaluated for `remote-control` controller grants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcHubIdentity {
    pub id: String,
    pub name: String,
    pub grants: Vec<IdentityGrant>,
    pub tool_logins: BTreeMap<String, String>,
}

/// Login + client HTTP header maps authenticating upstream calls under one controller login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcControllerHeaders {
    pub login: BTreeMap<String, String>,
    pub client: BTreeMap<String, String>,
}

/// Factory creating an [`RcUpstreamWorker`] for one controller's header pair.
pub type RcWorkerForFn = Arc<dyn Fn(RcControllerHeaders) -> Arc<RcUpstreamWorker> + Send + Sync>;
/// Async callback resolving upstream `login` / `client` HTTP headers for one controller identity.
pub type RcControllerHeadersFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<RcControllerHeaders>> + Send>>
        + Send
        + Sync,
>;
/// Callback invoked by [`RcMirrorHub`] to deliver a controller's client event locally.
pub type RcHubInjectFn = Arc<dyn Fn(&str, Map<String, Value>) + Send + Sync>;
/// Callback resolving a mirror title override for a local session ID.
pub type RcMirrorTitleFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Callback extracting the Claude Code version carried by a recorded front-door launch.
pub type RcLaunchVersionFn = Arc<dyn Fn(&FrontDoorLaunch) -> Option<String> + Send + Sync>;

/// Dependencies configuring [`RcMirrorHub`].
pub struct RcMirrorHubDeps {
    pub identities: Arc<dyn Fn() -> Vec<RcHubIdentity> + Send + Sync>,
    pub controller_headers: RcControllerHeadersFn,
    pub ports: Arc<dyn RcUpstreamPorts>,
    pub inject_client_event: RcHubInjectFn,
    pub sleep: RcSleepFn,
    pub retry_ms: u64,
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub title_of: RcMirrorTitleFn,
    pub log: Option<RcMirrorLogFn>,
    pub worker_for: Option<RcWorkerForFn>,
}

#[derive(Clone)]
struct LiveMirror {
    mirror_session_id: String,
    worker: Arc<RcUpstreamWorker>,
    relay: RcMirrorHandle,
    title: String,
}

struct HubSession {
    identity_id: String,
    claims: RcPendingClaims,
    next_listener_id: u64,
    listeners: HashMap<u64, RcMirrorWorkerListener>,
    mirrors: HashMap<String, LiveMirror>,
    pending: HashSet<String>,
    failed: HashSet<String>,
    open_failures: HashMap<String, u32>,
    title_checked_at: u64,
    ended: bool,
}

struct HubState {
    sessions: HashMap<String, HubSession>,
}

/// Manages upstream mirror sessions for every configured controller grant across live sessions.
pub struct RcMirrorHub {
    deps: Arc<RcMirrorHubDeps>,
    state: Arc<Mutex<HubState>>,
}

impl RcMirrorHub {
    /// Creates an [`RcMirrorHub`] orchestrating upstream mirrors across grants.
    #[must_use]
    pub fn new(deps: RcMirrorHubDeps) -> Arc<Self> {
        Arc::new(Self {
            deps: Arc::new(deps),
            state: Arc::new(Mutex::new(HubState {
                sessions: HashMap::new(),
            })),
        })
    }

    /// Announces that a local session started under `identity_id` and reconciles grant mirrors.
    pub fn session_started(
        self: &Arc<Self>,
        session_id: &str,
        identity_id: &str,
        title: Option<&str>,
    ) {
        let now = (self.deps.now_ms)();
        if let Ok(mut guard) = self.state.lock() {
            guard.sessions.insert(
                session_id.to_owned(),
                HubSession {
                    identity_id: identity_id.to_owned(),
                    claims: RcPendingClaims::new(),
                    next_listener_id: 1,
                    listeners: HashMap::new(),
                    mirrors: HashMap::new(),
                    pending: HashSet::new(),
                    failed: HashSet::new(),
                    open_failures: HashMap::new(),
                    title_checked_at: now,
                    ended: false,
                },
            );
        }
        self.reconcile(session_id, title);
    }

    /// Relays one worker payload to live relays and reconciles grants & titles.
    pub fn worker_event(self: &Arc<Self>, session_id: &str, payload: &Map<String, Value>) {
        let listeners: Vec<RcMirrorWorkerListener> = {
            let Ok(guard) = self.state.lock() else {
                return;
            };
            let Some(sess) = guard.sessions.get(session_id) else {
                return;
            };
            sess.listeners.values().cloned().collect()
        };
        for cb in listeners {
            cb(payload);
        }
        self.reconcile(session_id, None);
        self.sync_titles(session_id);
    }

    /// Marks `session_id` ended and archives all of its live mirror sessions in background tasks.
    pub fn session_ended(self: &Arc<Self>, session_id: &str) {
        let to_stop: Vec<LiveMirror> = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let Some(mut sess) = guard.sessions.remove(session_id) else {
                return;
            };
            sess.ended = true;
            sess.mirrors.drain().map(|(_, m)| m).collect()
        };
        for mirror in to_stop {
            let log = self.deps.log.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(stop_live_mirror(mirror, log));
            }
        }
    }

    /// Stops and archives every live mirror across all sessions, resolving when all archive calls settle.
    pub async fn stop_all(&self) {
        let to_stop: Vec<LiveMirror> = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let mut all = Vec::new();
            for (_, mut sess) in guard.sessions.drain() {
                sess.ended = true;
                all.extend(sess.mirrors.drain().map(|(_, m)| m));
            }
            all
        };
        let mut tasks = JoinSet::new();
        for mirror in to_stop {
            let log = self.deps.log.clone();
            tasks.spawn(stop_live_mirror(mirror, log));
        }
        while tasks.join_next().await.is_some() {}
    }

    fn reconcile(self: &Arc<Self>, session_id: &str, title: Option<&str>) {
        let raw_identities = (self.deps.identities)();
        let to_stop: Vec<LiveMirror>;
        let to_open: Vec<(String, RcPendingClaims)>;

        {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let Some(sess) = guard.sessions.get_mut(session_id) else {
                return;
            };
            let views: Vec<IdentityGrantView<'_>> = raw_identities
                .iter()
                .map(|i| IdentityGrantView {
                    id: &i.id,
                    name: &i.name,
                    grants: &i.grants,
                    tool_logins: &i.tool_logins,
                })
                .collect();
            let controllers: Vec<String> = rc_controllers_of(&views, &sess.identity_id, session_id)
                .into_iter()
                .map(|c| c.identity_id)
                .collect();
            let controller_set: HashSet<&str> = controllers.iter().map(String::as_str).collect();

            let revoked: Vec<String> = sess
                .mirrors
                .keys()
                .filter(|cid| !controller_set.contains(cid.as_str()))
                .cloned()
                .collect();
            let mut stopping = Vec::with_capacity(revoked.len());
            for cid in revoked {
                if let Some(m) = sess.mirrors.remove(&cid) {
                    stopping.push(m);
                }
            }
            to_stop = stopping;

            sess.failed
                .retain(|cid| controller_set.contains(cid.as_str()));
            sess.open_failures
                .retain(|cid, _| controller_set.contains(cid.as_str()));

            let mut opening = Vec::new();
            for cid in controllers {
                if !sess.mirrors.contains_key(&cid)
                    && !sess.pending.contains(&cid)
                    && !sess.failed.contains(&cid)
                {
                    sess.pending.insert(cid.clone());
                    opening.push((cid, sess.claims.clone()));
                }
            }
            to_open = opening;
        }

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            for mirror in to_stop {
                let log = self.deps.log.clone();
                handle.spawn(stop_live_mirror(mirror, log));
            }
            let title_owned = title.map(str::to_owned);
            for (controller_id, claims) in to_open {
                let hub = Arc::clone(self);
                let sid = session_id.to_owned();
                let t = title_owned.clone();
                handle.spawn(async move {
                    hub.open_mirror(&sid, &controller_id, claims, t.as_deref())
                        .await;
                });
            }
        }
    }

    async fn open_mirror(
        self: &Arc<Self>,
        session_id: &str,
        controller_id: &str,
        claims: RcPendingClaims,
        title: Option<&str>,
    ) {
        let headers = (self.deps.controller_headers)(controller_id.to_owned()).await;
        let ended_before_open = self
            .state
            .lock()
            .ok()
            .is_none_or(|g| g.sessions.get(session_id).is_none_or(|s| s.ended));
        let Some(headers) = headers.filter(|_| !ended_before_open) else {
            if let Ok(mut g) = self.state.lock()
                && let Some(s) = g.sessions.get_mut(session_id)
            {
                s.pending.remove(controller_id);
            }
            return;
        };

        let worker = match self.deps.worker_for {
            Some(ref factory) => factory(headers),
            None => Arc::new(RcUpstreamWorker::new(
                Arc::clone(&self.deps.ports),
                headers.login,
                headers.client,
            )),
        };

        let mirror_title = (self.deps.title_of)(session_id)
            .or_else(|| title.map(str::to_owned))
            .unwrap_or_else(|| MIRROR_FALLBACK_TITLE.to_owned());

        match worker.create(&mirror_title).await {
            Ok(mirror_session_id) => {
                let state_sub = Arc::clone(&self.state);
                let sid_sub = session_id.to_owned();
                let state_inject = Arc::clone(&self.deps.inject_client_event);
                let sid_inject = session_id.to_owned();
                let relay = start_rc_mirror(RcMirrorDeps {
                    worker: Arc::clone(&worker),
                    mirror_session_id: mirror_session_id.clone(),
                    local: RcMirrorLocal {
                        subscribe_worker_events: Arc::new(move |listener| {
                            let lid = if let Ok(mut guard) = state_sub.lock() {
                                if let Some(s) = guard.sessions.get_mut(&sid_sub) {
                                    let id = s.next_listener_id;
                                    s.next_listener_id += 1;
                                    s.listeners.insert(id, listener);
                                    Some(id)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let state_det = Arc::clone(&state_sub);
                            let sid_det = sid_sub.clone();
                            Box::new(move || {
                                if let Some(id) = lid
                                    && let Ok(mut guard) = state_det.lock()
                                    && let Some(s) = guard.sessions.get_mut(&sid_det)
                                {
                                    s.listeners.remove(&id);
                                }
                            })
                        }),
                        inject_client_event: Arc::new(move |payload| {
                            (state_inject)(&sid_inject, payload);
                        }),
                    },
                    claims,
                    sleep: Arc::clone(&self.deps.sleep),
                    retry_ms: self.deps.retry_ms,
                    log: self.deps.log.clone(),
                });

                let mirror = LiveMirror {
                    mirror_session_id: mirror_session_id.clone(),
                    worker,
                    relay: relay.clone(),
                    title: mirror_title,
                };

                let installed = match self.state.lock() {
                    Ok(mut guard) => match guard.sessions.get_mut(session_id) {
                        Some(sess) => {
                            sess.pending.remove(controller_id);
                            if sess.ended {
                                false
                            } else {
                                sess.mirrors
                                    .insert(controller_id.to_owned(), mirror.clone());
                                sess.open_failures.remove(controller_id);
                                true
                            }
                        }
                        None => false,
                    },
                    Err(_) => false,
                };
                if !installed {
                    stop_live_mirror(mirror, self.deps.log.clone()).await;
                    return;
                }
                mirror_log(
                    &self.deps.log,
                    &format!(
                        "rc mirror {mirror_session_id}: relaying session {session_id} to a controller's login"
                    ),
                );

                let hub = Arc::clone(self);
                let sid_watch = session_id.to_owned();
                let cid_watch = controller_id.to_owned();
                let mirror_watch = mirror;
                tokio::spawn(async move {
                    let end = relay.done().await;
                    let mut should_archive = false;
                    if let Ok(mut guard) = hub.state.lock()
                        && let Some(sess) = guard.sessions.get_mut(&sid_watch)
                    {
                        if sess
                            .mirrors
                            .get(&cid_watch)
                            .is_some_and(|m| m.mirror_session_id == mirror_watch.mirror_session_id)
                        {
                            sess.mirrors.remove(&cid_watch);
                        }
                        if end != RcMirrorEnd::Stopped {
                            sess.failed.insert(cid_watch);
                        }
                        if end == RcMirrorEnd::GaveUp {
                            should_archive = true;
                        }
                    }
                    if should_archive {
                        stop_live_mirror(mirror_watch, hub.deps.log.clone()).await;
                    }
                });
            }
            Err(err) => {
                mirror_log(
                    &self.deps.log,
                    &format!(
                        "rc mirror for session {session_id}: could not be opened: {}",
                        err.message
                    ),
                );
                if let Ok(mut guard) = self.state.lock()
                    && let Some(sess) = guard.sessions.get_mut(session_id)
                {
                    sess.pending.remove(controller_id);
                    let count = sess.open_failures.get(controller_id).copied().unwrap_or(0) + 1;
                    sess.open_failures.insert(controller_id.to_owned(), count);
                    if err.kind == RcUpstreamErrorKind::Malformed
                        || count >= MIRROR_MAX_CONSECUTIVE_FAILURES
                    {
                        sess.failed.insert(controller_id.to_owned());
                        mirror_log(
                            &self.deps.log,
                            &format!(
                                "rc mirror for session {session_id}: gave up opening one for a controller's login"
                            ),
                        );
                    }
                }
            }
        }
    }

    fn sync_titles(self: &Arc<Self>, session_id: &str) {
        let now = (self.deps.now_ms)();
        let should_check = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let Some(sess) = guard.sessions.get_mut(session_id) else {
                return;
            };
            if now.saturating_sub(sess.title_checked_at) < MIRROR_TITLE_CHECK_INTERVAL_MS {
                return;
            }
            sess.title_checked_at = now;
            !sess.mirrors.is_empty()
        };
        if !should_check {
            return;
        }
        let Some(name) = (self.deps.title_of)(session_id) else {
            return;
        };
        let updates: Vec<(String, String, Arc<RcUpstreamWorker>, String)> = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let Some(sess) = guard.sessions.get_mut(session_id) else {
                return;
            };
            let mut list = Vec::new();
            for (cid, mirror) in &mut sess.mirrors {
                if mirror.title == name {
                    continue;
                }
                let prev = mirror.title.clone();
                mirror.title.clone_from(&name);
                list.push((
                    cid.clone(),
                    mirror.mirror_session_id.clone(),
                    Arc::clone(&mirror.worker),
                    prev,
                ));
            }
            list
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            for (cid, mirror_id, worker, previous) in updates {
                let hub = Arc::clone(self);
                let sid = session_id.to_owned();
                let next_name = name.clone();
                handle.spawn(async move {
                    if let Err(err) = worker.retitle(&mirror_id, &next_name).await {
                        if let Ok(mut guard) = hub.state.lock()
                            && let Some(sess) = guard.sessions.get_mut(&sid)
                            && let Some(mirror) = sess.mirrors.get_mut(&cid)
                            && mirror.mirror_session_id == mirror_id
                            && mirror.title == next_name
                        {
                            mirror.title = previous;
                        }
                        mirror_log(
                            &hub.deps.log,
                            &format!("rc mirror {mirror_id}: retitling failed: {}", err.message),
                        );
                    }
                });
            }
        }
    }
}

impl RcSelfHostObserver for RcMirrorHub {
    fn session_started(&self, _session_id: &str, _identity_id: &str, _title: Option<&str>) {
        // See free helper / wrapper on Arc<RcMirrorHub>; prefer Arc<RcMirrorHub> wrapper below.
    }

    fn worker_event(&self, _session_id: &str, _payload: &Map<String, Value>) {}

    fn session_ended(&self, _session_id: &str) {}
}

struct ArcMirrorHubObserver(Arc<RcMirrorHub>);

impl RcSelfHostObserver for ArcMirrorHubObserver {
    fn session_started(&self, session_id: &str, identity_id: &str, title: Option<&str>) {
        self.0.session_started(session_id, identity_id, title);
    }

    fn worker_event(&self, session_id: &str, payload: &Map<String, Value>) {
        self.0.worker_event(session_id, payload);
    }

    fn session_ended(&self, session_id: &str) {
        self.0.session_ended(session_id);
    }
}

async fn stop_live_mirror(mirror: LiveMirror, log: Option<RcMirrorLogFn>) {
    mirror.relay.stop();
    if let Err(err) = mirror.worker.archive(&mirror.mirror_session_id).await {
        mirror_log(
            &log,
            &format!(
                "rc mirror {}: archiving failed: {}",
                mirror.mirror_session_id, err.message
            ),
        );
    }
}

/// Awaits all mirror stop futures concurrently up to `budget_ms` before returning.
pub async fn stop_mirrors_within(
    stops: Vec<Pin<Box<dyn Future<Output = ()> + Send>>>,
    budget_ms: u64,
) {
    if stops.is_empty() {
        return;
    }
    let mut set = JoinSet::new();
    for fut in stops {
        set.spawn(fut);
    }
    let all = async { while set.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(Duration::from_millis(budget_ms.max(1)), all).await;
}

// ---------------------------------------------------------------------------
// Tap Mirror (rcTapMirror.ts)
// ---------------------------------------------------------------------------

/// Feeds [`RcMirrorHub`] from the session tracker's wire observations for real-login sessions
/// without touching the session's primary `claude.ai` view.
pub struct RcTapMirror {
    hub: Arc<RcMirrorHub>,
    announced: Arc<Mutex<HashSet<String>>>,
}

impl RcTapMirror {
    #[must_use]
    pub fn new(hub: Arc<RcMirrorHub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            announced: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Observes one `worker/events` payload attributed to `identity`; announces on first event.
    pub fn worker_event(
        &self,
        session_id: &str,
        identity: Option<&str>,
        payload: &Map<String, Value>,
    ) {
        let Some(identity_id) = identity else {
            return;
        };
        let is_new = self
            .announced
            .lock()
            .ok()
            .is_some_and(|mut set| set.insert(session_id.to_owned()));
        if is_new {
            self.hub.session_started(session_id, identity_id, None);
        }
        self.hub.worker_event(session_id, payload);
    }

    /// Ends mirrors when the session is archived or conflicted (never on transient idle expiry).
    pub fn transition(&self, transition: &RcSessionTransition) {
        if let RcSessionTransition::SessionEnded {
            session, reason, ..
        } = transition
            && *reason != RcSessionEndReason::Expired
        {
            let removed = self
                .announced
                .lock()
                .ok()
                .is_some_and(|mut set| set.remove(session));
            if removed {
                self.hub.session_ended(session);
            }
        }
    }

    /// Archives all live mirrors and clears announcement state.
    pub async fn stop_all(&self) {
        if let Ok(mut set) = self.announced.lock() {
            set.clear();
        }
        self.hub.stop_all().await;
    }
}

// ---------------------------------------------------------------------------
// Production Wiring (rcMirrorWiring.ts, rcSelfHostWiring.ts)
// ---------------------------------------------------------------------------

/// Attributes a pre-identity self-hosted mint record to its single holding identity if possible
/// and logs the outcome.
pub fn attribute_rc_self_host_mint(paths: &LayoutPaths, fs: &dyn DoorFs, log: &dyn Fn(&str)) {
    match backfill_rc_self_host_identity(
        fs,
        Path::new(&paths.identities_dir),
        Path::new(&paths.frontdoor_dir),
    ) {
        RcSelfHostBackfill::NotNeeded => {}
        RcSelfHostBackfill::Backfilled { identity_id } => {
            log(&format!(
                "self-hosted Remote Control surface: recorded the minted credential's identity ({identity_id}), which the mint predated recording"
            ));
        }
        RcSelfHostBackfill::Unmatched { holders } => {
            log(&format!(
                "self-hosted Remote Control surface: the minted credential names no identity and {holders} identities hold it, so no launch can be told apart from it and every launch's calls on the intercepted hosts are refused until the identity is minted again (agent-shim frontdoor rc selfhost mint <identity>)"
            ));
        }
    }
}

fn system_now_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn default_sleep() -> RcSleepFn {
    Arc::new(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))))
}

/// Wires an [`RcMirrorHub`] against configured identity grants, stored lender logins, the Claude
/// Code session registry, and exemption-safe upstream dials (`createRealRcMirrorHub`).
#[must_use]
pub fn create_real_rc_mirror_hub(
    paths: LayoutPaths,
    fs: Arc<dyn DoorFs>,
    upstream_target: RcDialTarget,
    client: Arc<PooledHttpClient>,
    inject_client_event: RcHubInjectFn,
    log: Option<RcMirrorLogFn>,
) -> Arc<RcMirrorHub> {
    let paths_idents = paths.clone();
    let fs_idents = Arc::clone(&fs);
    let identities: Arc<dyn Fn() -> Vec<RcHubIdentity> + Send + Sync> = Arc::new(move || {
        let cfg_fs = DoorConfigFs(Arc::clone(&fs_idents));
        let listed = match list_identities(
            &cfg_fs as &dyn ConfigFs,
            &paths_idents,
            &agent_shim_host::is_time_zone,
        ) {
            Ok(l) => l,
            Err(_) => return Vec::new(),
        };
        listed
            .into_iter()
            .filter_map(|entry| {
                if entry.problem.is_some() {
                    return None;
                }
                let val = entry.identity?;
                Some(RcHubIdentity {
                    id: entry.id,
                    name: entry.name,
                    grants: grants_from_value(&val),
                    tool_logins: parse_tool_logins(&val),
                })
            })
            .collect()
    });

    let fs_creds = Arc::clone(&fs);
    let ids_dir = paths.identities_dir.clone();
    let controller_headers: RcControllerHeadersFn = Arc::new(move |identity_id: String| {
        let port = DoorLenderLoginPort::new(Arc::clone(&fs_creds));
        let dir = ids_dir.clone();
        Box::pin(async move {
            let login =
                tokio::task::spawn_blocking(move || read_lender_login(&port, &dir, &identity_id))
                    .await
                    .ok()
                    .flatten()?;
            let now = system_now_ms_u64();
            if !lender_login_usable(&login, now, CONTROLLER_LOGIN_GRACE_MS) {
                return None;
            }
            let mut client_headers = BTreeMap::new();
            client_headers.insert(
                ANTHROPIC_VERSION_HEADER.0.to_owned(),
                ANTHROPIC_VERSION_HEADER.1.to_owned(),
            );
            client_headers.insert(
                ANTHROPIC_BETA_OAUTH.0.to_owned(),
                ANTHROPIC_BETA_OAUTH.1.to_owned(),
            );
            let mut login_headers = client_headers.clone();
            login_headers.insert(
                "authorization".to_owned(),
                format!("Bearer {}", login.token),
            );
            Some(RcControllerHeaders {
                login: login_headers,
                client: client_headers,
            })
        })
    });

    let paths_reg = paths;
    let reg_reader = Arc::new(RcSessionRegistryReader::new(
        Arc::new(RealRcSessionRegistryFs),
        Arc::new(move || rc_registry_identities_of(&paths_reg)),
        Arc::new(is_pid_running),
    ));
    let title_of: RcMirrorTitleFn =
        Arc::new(move |sid: &str| reg_reader.read().get(sid).and_then(|s| s.name.clone()));

    let ports: Arc<dyn RcUpstreamPorts> = Arc::new(RealRcUpstreamPorts::new(
        upstream_target,
        client,
        DEFAULT_RC_UPSTREAM_TIMEOUT_MS,
    ));

    RcMirrorHub::new(RcMirrorHubDeps {
        identities,
        controller_headers,
        ports,
        inject_client_event,
        sleep: default_sleep(),
        retry_ms: MIRROR_RETRY_MS,
        now_ms: Arc::new(system_now_ms_u64),
        title_of,
        log,
        worker_for: None,
    })
}

/// Configuration constructing the wired self-hosted CCR v2 surface + upstream mirror hub.
pub struct RealRcSelfHostConfig {
    pub paths: LayoutPaths,
    pub door_pid: u32,
    pub fs: Arc<dyn DoorFs>,
    pub client: Arc<PooledHttpClient>,
    pub env: BTreeMap<String, String>,
    pub upstream_target: RcDialTarget,
    pub launch_version_of: RcLaunchVersionFn,
    pub log: Option<RcMirrorLogFn>,
}

/// Bundled handle for the self-hosted surface and its attached upstream mirror hub.
pub struct RealRcSelfHostHandle {
    pub surface: Arc<RcSelfHostSurface>,
    pub mirror_hub: Arc<RcMirrorHub>,
}

impl RealRcSelfHostHandle {
    /// Stops and archives all upstream mirror sessions opened by this surface.
    pub async fn stop_mirrors(&self) {
        self.mirror_hub.stop_all().await;
    }
}

fn real_owns_peer(
    paths: &LayoutPaths,
    fs: Arc<dyn DoorFs>,
    door_pid: u32,
    listen_port: u16,
) -> OwnsPeerFn {
    let check = create_rc_self_host_launch_check(RcSelfHostLaunchCheckDeps {
        fs: Arc::clone(&fs),
        sessions_dir: PathBuf::from(&paths.frontdoor_sessions_dir),
        launches_dir: PathBuf::from(&paths.launches_dir),
        identities_dir: PathBuf::from(&paths.identities_dir),
        minted_record: {
            let f = Arc::clone(&fs);
            let dir = PathBuf::from(&paths.frontdoor_dir);
            Arc::new(move || read_rc_self_host_record(f.as_ref(), &dir))
        },
        peer_process_of: Arc::new(move |port: u16| {
            let _ = listen_port;
            Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    #[cfg(unix)]
                    {
                        agent_shim_os::process::peer_pid_by_local_port(port)
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = port;
                        None
                    }
                })
                .await
                .ok()
                .flatten()
            })
        }),
        parent_table: Arc::new(|| {
            Box::pin(async {
                tokio::task::spawn_blocking(|| {
                    #[cfg(unix)]
                    {
                        agent_shim_os::process::parent_table()
                    }
                    #[cfg(not(unix))]
                    {
                        None
                    }
                })
                .await
                .ok()
                .flatten()
            })
        }),
        door_pid,
    });
    Arc::new(move |port: u16| check.owns_peer(port))
}

/// Wires the complete self-hosted CCR v2 surface + upstream mirror hub for a frontdoor daemon.
#[must_use]
pub fn create_real_rc_self_host_surface(cfg: RealRcSelfHostConfig) -> RealRcSelfHostHandle {
    let launch_check = create_rc_self_host_launch_check(RcSelfHostLaunchCheckDeps {
        fs: Arc::clone(&cfg.fs),
        sessions_dir: PathBuf::from(&cfg.paths.frontdoor_sessions_dir),
        launches_dir: PathBuf::from(&cfg.paths.launches_dir),
        identities_dir: PathBuf::from(&cfg.paths.identities_dir),
        minted_record: {
            let f = Arc::clone(&cfg.fs);
            let dir = PathBuf::from(&cfg.paths.frontdoor_dir);
            Arc::new(move || read_rc_self_host_record(f.as_ref(), &dir))
        },
        peer_process_of: Arc::new(|_| Box::pin(async { None })),
        parent_table: Arc::new(|| Box::pin(async { None })),
        door_pid: cfg.door_pid,
    });
    let owns_peer = real_owns_peer(&cfg.paths, Arc::clone(&cfg.fs), cfg.door_pid, 0);

    let deliver: Arc<Mutex<Option<Arc<RcSelfHostSurface>>>> = Arc::new(Mutex::new(None));
    let deliver_cb = Arc::clone(&deliver);
    let hub = create_real_rc_mirror_hub(
        cfg.paths.clone(),
        Arc::clone(&cfg.fs),
        cfg.upstream_target,
        Arc::clone(&cfg.client),
        Arc::new(move |sid: &str, payload: Map<String, Value>| {
            if let Some(surface) = deliver_cb.lock().ok().and_then(|g| g.clone()) {
                let _ = surface.inject_client_event(sid, payload);
            }
        }),
        cfg.log.clone(),
    );

    let observer: Arc<dyn RcSelfHostObserver> = Arc::new(ArcMirrorHubObserver(Arc::clone(&hub)));
    let web_fetch = real_rc_web_fetch(
        rc_web_fetch_allows_private_from_env(&cfg.env),
        Arc::clone(&cfg.client),
    );
    let surface = create_rc_self_host_surface(RcSelfHostDeps {
        now_ms: Arc::new(system_now_ms_u64),
        new_uuid: Arc::new(random_uuid_v4),
        random_token: Arc::new(default_random_token),
        credential_record: {
            let f = Arc::clone(&cfg.fs);
            let dir = PathBuf::from(&cfg.paths.frontdoor_dir);
            Arc::new(move || read_rc_self_host_record(f.as_ref(), &dir))
        },
        web_fetch,
        web_search: None,
        owns_launch: Arc::new(move |cap| launch_check.owns_launch(cap)),
        owns_peer,
        launch_version_of: cfg.launch_version_of,
        log: cfg.log,
        observer: Some(observer),
    });
    if let Ok(mut guard) = deliver.lock() {
        *guard = Some(Arc::clone(&surface));
    }
    RealRcSelfHostHandle {
        surface,
        mirror_hub: hub,
    }
}

type BoundTapMirrorSlot = Arc<Mutex<Option<(Arc<dyn RcWriteStatePort>, Arc<dyn RcEventDial>)>>>;

/// Real-login tap mirror with late client-half write binding (`createRealRcTapMirror`).
pub struct RealRcTapMirror {
    tap: Arc<RcTapMirror>,
    bound: BoundTapMirrorSlot,
}

impl RealRcTapMirror {
    /// Wraps `config` hooks to feed [`RcTapMirror`] after preserving existing hook callbacks.
    #[must_use]
    pub fn tapping(&self, mut config: RcTrackerConfig) -> RcTrackerConfig {
        let prev_trans = config.hooks.on_transition.take();
        let prev_ev = config.hooks.on_worker_event.take();
        let tap_trans = Arc::clone(&self.tap);
        let tap_ev = Arc::clone(&self.tap);
        config.hooks = RcTrackerHooks {
            on_transition: Some(Arc::new(move |t| {
                if let Some(ref p) = prev_trans {
                    p(t);
                }
                tap_trans.transition(t);
            })),
            on_worker_event: Some(Arc::new(move |sid, identity, payload| {
                if let Some(ref p) = prev_ev {
                    p(sid, identity, payload);
                }
                tap_ev.worker_event(sid, identity, payload);
            })),
            ..config.hooks
        };
        config
    }

    /// Binds the client-half writer ports used to deliver controller events back to the tracked session.
    pub fn bind(&self, state: Arc<dyn RcWriteStatePort>, dial: Arc<dyn RcEventDial>) {
        if let Ok(mut guard) = self.bound.lock() {
            *guard = Some((state, dial));
        }
    }

    /// Stops and archives all live tap mirrors.
    pub async fn stop_all(&self) {
        self.tap.stop_all().await;
    }
}

fn answered_request_id_owned(payload: &Map<String, Value>) -> Option<String> {
    answered_request_id(payload).map(str::to_owned)
}

/// Creates a wired [`RealRcTapMirror`] forwarding controller writes via [`inject_rc_client_payload`].
#[must_use]
pub fn create_real_rc_tap_mirror(
    paths: LayoutPaths,
    fs: Arc<dyn DoorFs>,
    upstream_target: RcDialTarget,
    client: Arc<PooledHttpClient>,
    log: Option<RcMirrorLogFn>,
) -> Arc<RealRcTapMirror> {
    let bound: BoundTapMirrorSlot = Arc::new(Mutex::new(None));
    let bound_inject = Arc::clone(&bound);
    let log_inject = log.clone();
    let inject: RcHubInjectFn = Arc::new(move |session_id: &str, payload: Map<String, Value>| {
        let pair = bound_inject.lock().ok().and_then(|g| g.clone());
        let Some((state, dial)) = pair else {
            mirror_log(
                &log_inject,
                &format!(
                    "rc tap mirror: a controller's event for {session_id} arrived before the door's client half was ready"
                ),
            );
            return;
        };
        let sid = session_id.to_owned();
        let mut addressed = payload.clone();
        if addressed.contains_key(SESSION_ID_FIELD) {
            addressed.insert(SESSION_ID_FIELD.to_owned(), Value::String(sid.clone()));
        }
        let log_task = log_inject.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let is_ctrl_resp =
                    payload.get("type").and_then(Value::as_str) == Some(CONTROL_RESPONSE_TYPE);
                let req_id = answered_request_id_owned(&payload);
                match inject_rc_client_payload(
                    state.as_ref(),
                    dial.as_ref(),
                    &sid,
                    Value::Object(addressed),
                )
                .await
                {
                    crate::control_api::RcWriteResult::Err(err) => {
                        mirror_log(
                            &log_task,
                            &format!(
                                "rc tap mirror: delivering a controller's event to {sid} failed: {}",
                                err.message
                            ),
                        );
                    }
                    crate::control_api::RcWriteResult::Ok { .. } => {
                        if is_ctrl_resp && let Some(rid) = req_id {
                            state.complete_pending(&sid, &rid);
                        }
                    }
                }
            });
        }
    });

    let hub = create_real_rc_mirror_hub(paths, fs, upstream_target, client, inject, log);
    let tap = RcTapMirror::new(hub);
    Arc::new(RealRcTapMirror { tap, bound })
}

/// Runs all provided non-empty mirror stop tasks within [`RC_MIRROR_SHUTDOWN_BUDGET_MS`].
pub async fn stop_rc_mirrors(stops: Vec<Pin<Box<dyn Future<Output = ()> + Send>>>) {
    stop_mirrors_within(stops, RC_MIRROR_SHUTDOWN_BUDGET_MS).await;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agent_shim_net::http_client::{full_body, segments_body};
    use bytes::Bytes;

    use super::*;
    use crate::rc_stream::{RcOpenStreamAnswer, RcUpstreamHttpResponse, RcUpstreamRequest};

    type MockReqFn = Arc<
        dyn Fn(
                RcUpstreamRequest,
            )
                -> Pin<Box<dyn Future<Output = Result<RcUpstreamHttpResponse, String>> + Send>>
            + Send
            + Sync,
    >;
    type MockStreamFn = Arc<
        dyn Fn(
                String,
                watch::Receiver<bool>,
            )
                -> Pin<Box<dyn Future<Output = Result<RcOpenStreamAnswer, String>> + Send>>
            + Send
            + Sync,
    >;

    struct MockMirrorPorts {
        req_handler: MockReqFn,
        stream_handler: MockStreamFn,
    }

    impl RcUpstreamPorts for MockMirrorPorts {
        fn request<'a>(
            &'a self,
            req: RcUpstreamRequest,
        ) -> Pin<Box<dyn Future<Output = Result<RcUpstreamHttpResponse, String>> + Send + 'a>>
        {
            let h = Arc::clone(&self.req_handler);
            Box::pin(async move { h(req).await })
        }

        fn open_stream<'a>(
            &'a self,
            path: &'a str,
            _headers: &'a BTreeMap<String, String>,
            cancel: watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = Result<RcOpenStreamAnswer, String>> + Send + 'a>> {
            let h = Arc::clone(&self.stream_handler);
            let p = path.to_owned();
            Box::pin(async move { h(p, cancel).await })
        }
    }

    #[test]
    fn pending_claims_allows_first_claim_only() {
        let claims = RcPendingClaims::new();
        assert!(claims.claim("req-1"));
        assert!(!claims.claim("req-1"));
        assert!(claims.claim("req-2"));
    }

    #[test]
    fn backoff_formula_honors_exponent_retry_after_and_cap() {
        assert_eq!(backoff_ms(1_000, 1, None), 1_000);
        assert_eq!(backoff_ms(1_000, 3, None), 4_000);
        assert_eq!(backoff_ms(1_000, 1, Some(15)), 15_000);
        assert_eq!(backoff_ms(1_000, 20, Some(999)), MIRROR_MAX_BACKOFF_MS);
    }

    #[tokio::test]
    async fn relay_bridges_dedups_claims_and_stops_on_upstream_session_end_or_max_failures() {
        let posted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let acked = Arc::new(Mutex::new(Vec::<String>::new()));
        let injected = Arc::new(Mutex::new(Vec::<Map<String, Value>>::new()));

        let posted_c = Arc::clone(&posted);
        let acked_c = Arc::clone(&acked);
        let stream_calls = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&stream_calls);

        let ports = Arc::new(MockMirrorPorts {
            req_handler: Arc::new(move |req| {
                let p = Arc::clone(&posted_c);
                let a = Arc::clone(&acked_c);
                Box::pin(async move {
                    if req.path.ends_with("/bridge") {
                        return Ok(RcUpstreamHttpResponse {
                            status: 200,
                            body: r#"{"worker_jwt":"jwt-1","worker_epoch":1,"expires_in":3600}"#
                                .to_owned(),
                            retry_after_seconds: None,
                        });
                    }
                    if req.path.ends_with("/worker/events") {
                        let v: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
                        p.lock().unwrap().push(v);
                        return Ok(RcUpstreamHttpResponse {
                            status: 200,
                            body: r#"{"results":[]}"#.to_owned(),
                            retry_after_seconds: None,
                        });
                    }
                    if req.path.ends_with("/worker/events/delivery") {
                        let v: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
                        for u in v["updates"].as_array().unwrap() {
                            a.lock()
                                .unwrap()
                                .push(u["event_id"].as_str().unwrap().to_owned());
                        }
                        return Ok(RcUpstreamHttpResponse {
                            status: 200,
                            body: "{}".to_owned(),
                            retry_after_seconds: None,
                        });
                    }
                    Ok(RcUpstreamHttpResponse {
                        status: 200,
                        body: "{}".to_owned(),
                        retry_after_seconds: None,
                    })
                })
            }),
            stream_handler: Arc::new(move |_path, _cancel| {
                let n = sc.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if n == 0 {
                        let ev1 = r#"event: client_event
id: 1
data: {"event_id":"e1","event_type":"user","sequence_num":1,"source":"client","payload":{"type":"user","uuid":"u1","message":{"content":"hi"}},"created_at":"2026-01-01T00:00:00Z"}

event: client_event
id: 2
data: {"event_id":"e2","event_type":"user","sequence_num":2,"source":"client","payload":{"type":"user","uuid":"u1","message":{"content":"dup"}},"created_at":"2026-01-01T00:00:00Z"}

event: client_event
id: 3
data: {"event_id":"e3","event_type":"control_response","sequence_num":3,"source":"client","payload":{"type":"control_response","response":{"request_id":"req_1"}},"created_at":"2026-01-01T00:00:00Z"}

"#;
                        return Ok(RcOpenStreamAnswer {
                            status: 200,
                            chunks: Some(segments_body(vec![Bytes::from(ev1)])),
                        });
                    }
                    // Second open hits 404 => SessionEnded
                    Ok(RcOpenStreamAnswer {
                        status: 404,
                        chunks: None,
                    })
                })
            }),
        });

        let listener_slot: Arc<Mutex<Option<RcMirrorWorkerListener>>> = Arc::new(Mutex::new(None));
        let ls = Arc::clone(&listener_slot);
        let inj_c = Arc::clone(&injected);
        let claims = RcPendingClaims::new();
        assert!(claims.claim("req_already"));

        let worker = Arc::new(RcUpstreamWorker::new(
            ports,
            BTreeMap::new(),
            BTreeMap::new(),
        ));
        let handle = start_rc_mirror(RcMirrorDeps {
            worker,
            mirror_session_id: "cse_mirror_1".to_owned(),
            local: RcMirrorLocal {
                subscribe_worker_events: Arc::new(move |cb| {
                    // Deliver a pre-bridge event immediately!
                    let mut m = Map::new();
                    m.insert("type".to_owned(), Value::String("assistant".to_owned()));
                    cb(&m);
                    *ls.lock().unwrap() = Some(cb);
                    Box::new(|| {})
                }),
                inject_client_event: Arc::new(move |p| {
                    inj_c.lock().unwrap().push(p);
                }),
            },
            claims: claims.clone(),
            sleep: Arc::new(|_| Box::pin(async {})),
            retry_ms: 1,
            log: None,
        });

        assert_eq!(handle.done().await, RcMirrorEnd::EndedUpstream);
        tokio::time::sleep(Duration::from_millis(20)).await;
        // u1 delivered once, dup skipped, req_1 delivered & claimed.
        let inj = injected.lock().unwrap().clone();
        assert_eq!(inj.len(), 2);
        assert_eq!(inj[0]["uuid"], json!("u1"));
        assert_eq!(inj[1]["response"]["request_id"], json!("req_1"));
        assert!(!claims.claim("req_1"));
        assert_eq!(posted.lock().unwrap().len(), 1);
        assert_eq!(
            acked.lock().unwrap().as_slice(),
            &["e1".to_owned(), "e2".to_owned(), "e3".to_owned()]
        );

        // Exceeding MIRROR_MAX_CONSECUTIVE_FAILURES yields GaveUp.
        let fail_count = Arc::new(AtomicUsize::new(0));
        let fc = Arc::clone(&fail_count);
        let bad_ports = Arc::new(MockMirrorPorts {
            req_handler: Arc::new(move |_| {
                fc.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err("network down".to_owned()) })
            }),
            stream_handler: Arc::new(|_, _| {
                Box::pin(async {
                    Ok(RcOpenStreamAnswer {
                        status: 200,
                        chunks: Some(full_body(Bytes::new())),
                    })
                })
            }),
        });
        let h2 = start_rc_mirror(RcMirrorDeps {
            worker: Arc::new(RcUpstreamWorker::new(
                bad_ports,
                BTreeMap::new(),
                BTreeMap::new(),
            )),
            mirror_session_id: "cse_mirror_fail".to_owned(),
            local: RcMirrorLocal {
                subscribe_worker_events: Arc::new(|_| Box::new(|| {})),
                inject_client_event: Arc::new(|_| {}),
            },
            claims: RcPendingClaims::new(),
            sleep: Arc::new(|_| Box::pin(async {})),
            retry_ms: 1,
            log: None,
        });
        assert_eq!(h2.done().await, RcMirrorEnd::GaveUp);
        assert_eq!(
            fail_count.load(Ordering::SeqCst),
            MIRROR_MAX_CONSECUTIVE_FAILURES as usize
        );
    }

    #[tokio::test]
    async fn stop_mirrors_within_bounds_slow_archives() {
        let start = tokio::time::Instant::now();
        stop_mirrors_within(
            vec![
                Box::pin(async { tokio::time::sleep(Duration::from_secs(5)).await }),
                Box::pin(async {}),
            ],
            25,
        )
        .await;
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}
