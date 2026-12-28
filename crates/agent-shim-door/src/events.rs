//! Frontdoor event backbone (`eventHub.ts`), launch lifecycle publisher (`launchEvents.ts`),
//! door health publisher (`doorHealthEvents.ts`), expiring-quota publisher (`quotaExpiringEvents.ts`),
//! Remote Control fan-out (`rcStream.ts`), and supervised session event log (`rcEventLog.ts`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};

use agent_shim_core::usage::windows::UsageSnapshot;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, watch};

use crate::keepers::QuotaExpiringTracker;
use crate::state::FrontDoorSessionSummary;

/// Source tag for Remote Control client stream events on [`DoorEventHub`].
pub const DOOR_EVENT_SOURCE_RC: &str = "rc";
/// Source tag for frontdoor launch lifecycle events on [`DoorEventHub`].
pub const LAUNCH_EVENT_SOURCE: &str = "launch";
/// Source tag for usage snapshot updates on [`DoorEventHub`].
pub const USAGE_EVENT_SOURCE: &str = "usage";
/// Source tag for frontdoor supervisor health events on [`DoorEventHub`].
pub const DOOR_HEALTH_EVENT_SOURCE: &str = "door";
/// Source tag for expiring-quota notices on [`DoorEventHub`].
pub const QUOTA_EXPIRING_EVENT_SOURCE: &str = "quota-expiring";

/// Maximum events buffered per slow pull subscriber (`DOOR_EVENT_BUFFER_EVENTS`).
pub const DOOR_EVENT_BUFFER_EVENTS: usize = 100;

/// Fraction of a quota window's length inside which an unspent window emits an expiring notice.
pub const QUOTA_EXPIRING_WINDOW_FRACTION: f64 = 1.0 / 30.0;

/// Excerpt length budget for pending control request summaries.
pub const RC_PENDING_SUMMARY_EXCERPT_CHARS: usize = 300;
/// Maximum UTF-16 code units kept for event IDs / labels / state strings.
pub const RC_SESSION_EVENT_TOKEN_MAX_CHARS: usize = 255;
/// Maximum UTF-16 code units kept for pending birth summaries.
pub const RC_SESSION_EVENT_SUMMARY_MAX_CHARS: usize =
    RC_SESSION_EVENT_TOKEN_MAX_CHARS + 1 + RC_PENDING_SUMMARY_EXCERPT_CHARS + 3;
/// Maximum UTF-16 code units permitted for a generation UUID string.
const RC_SESSION_EVENT_GENERATION_MAX_CHARS: usize = 36;
const CURSOR_SEPARATOR: char = '.';
const CUT_MARKER: &str = "...";
const CONTROL_BODY_CAP_BYTES: usize = 10_485_760;

/// Maximum serialized/UTF-16 budget of a single stored session event.
pub const RC_SESSION_EVENT_MAX_BYTES: usize = (RC_SESSION_EVENT_GENERATION_MAX_CHARS
    + 1
    + 16
    + RC_SESSION_EVENT_TOKEN_MAX_CHARS
    + 15
    + RC_SESSION_EVENT_TOKEN_MAX_CHARS
    + RC_SESSION_EVENT_TOKEN_MAX_CHARS
    + RC_SESSION_EVENT_SUMMARY_MAX_CHARS)
    * 2
    + 2 * 8;

/// Maximum retained entries in [`RcSessionEventLog`].
pub const RC_SESSION_EVENT_LOG_CAPACITY: usize =
    CONTROL_BODY_CAP_BYTES / RC_SESSION_EVENT_MAX_BYTES;

const RESYNC_ADVICE: &str = "cursor expired, resync from status: read `rc status` for every session's present state, then resume after the head this answer names";

// ===========================================================================
// DoorEventHub
// ===========================================================================

/// Single event published across [`DoorEventHub`].
#[derive(Clone, Debug, PartialEq)]
pub struct DoorEvent {
    pub source: String,
    pub sequence: u64,
    pub payload: Value,
}

impl DoorEvent {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "source": self.source,
            "sequence": self.sequence,
            "payload": self.payload,
        })
    }
}

type DoorEventCallback = Arc<dyn Fn(&DoorEvent) + Send + Sync>;

struct DoorSubscriptionEntry {
    id: u64,
    sources: Option<Vec<String>>,
    callback: DoorEventCallback,
}

#[derive(Default)]
struct DoorHubState {
    next_id: u64,
    registered: BTreeSet<String>,
    sequences: BTreeMap<String, u64>,
    subscribers: Vec<DoorSubscriptionEntry>,
}

/// Asynchronous multi-source event hub with per-source monotonic sequencing.
#[derive(Clone, Default)]
pub struct DoorEventHub {
    state: Arc<Mutex<DoorHubState>>,
}

/// Handle returned by [`DoorEventHub::publisher`].
#[derive(Clone)]
pub struct DoorEventPublisher {
    source: String,
    state: Arc<Mutex<DoorHubState>>,
}

/// Guard that detaches a [`DoorEventHub`] callback subscription on drop or explicit detach.
pub struct DoorSubscriptionGuard {
    id: u64,
    state: Arc<Mutex<DoorHubState>>,
    detached: bool,
}

impl DoorSubscriptionGuard {
    pub fn detach(mut self) {
        self.remove_now();
    }

    fn remove_now(&mut self) {
        if self.detached {
            return;
        }
        self.detached = true;
        let mut guard = self.state.lock().expect("door hub lock");
        guard.subscribers.retain(|entry| entry.id != self.id);
    }
}

impl Drop for DoorSubscriptionGuard {
    fn drop(&mut self) {
        self.remove_now();
    }
}

struct StreamQueue {
    queue: VecDeque<DoorEvent>,
    closed: bool,
}

/// Pull stream over [`DoorEventHub`] with a bounded drop-oldest buffer (`DOOR_EVENT_BUFFER_EVENTS`).
pub struct DoorEventStream {
    inner: Arc<Mutex<StreamQueue>>,
    notify: Arc<Notify>,
    guard: Option<DoorSubscriptionGuard>,
}

impl DoorEventHub {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `source` (idempotently sharing the same sequence counter) and returns its publisher.
    #[must_use]
    pub fn publisher(&self, source: &str) -> DoorEventPublisher {
        {
            let mut guard = self.state.lock().expect("door hub lock");
            guard.registered.insert(source.to_owned());
        }
        DoorEventPublisher {
            source: source.to_owned(),
            state: Arc::clone(&self.state),
        }
    }

    /// Sorted list of all registered source names.
    #[must_use]
    pub fn sources(&self) -> Vec<String> {
        let guard = self.state.lock().expect("door hub lock");
        guard.registered.iter().cloned().collect()
    }

    /// Adds a synchronous subscriber for `sources` (`None` = all sources).
    #[must_use]
    pub fn subscribe<F>(&self, sources: Option<&[String]>, callback: F) -> DoorSubscriptionGuard
    where
        F: Fn(&DoorEvent) + Send + Sync + 'static,
    {
        let mut guard = self.state.lock().expect("door hub lock");
        guard.next_id += 1;
        let id = guard.next_id;
        guard.subscribers.push(DoorSubscriptionEntry {
            id,
            sources: sources.map(|s| s.to_vec()),
            callback: Arc::new(callback),
        });
        DoorSubscriptionGuard {
            id,
            state: Arc::clone(&self.state),
            detached: false,
        }
    }

    /// Opens a pull stream over [`DoorEventHub`] with a bounded drop-oldest buffer.
    #[must_use]
    pub fn stream(&self, sources: Option<&[String]>) -> DoorEventStream {
        let inner = Arc::new(Mutex::new(StreamQueue {
            queue: VecDeque::with_capacity(DOOR_EVENT_BUFFER_EVENTS),
            closed: false,
        }));
        let notify = Arc::new(Notify::new());
        let inner_cb = Arc::clone(&inner);
        let notify_cb = Arc::clone(&notify);
        let guard = self.subscribe(sources, move |event| {
            let mut q = inner_cb.lock().expect("stream queue lock");
            if q.closed {
                return;
            }
            if q.queue.len() >= DOOR_EVENT_BUFFER_EVENTS {
                q.queue.pop_front();
            }
            q.queue.push_back(event.clone());
            notify_cb.notify_one();
        });
        DoorEventStream {
            inner,
            notify,
            guard: Some(guard),
        }
    }
}

impl DoorEventPublisher {
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn publish(&self, payload: Value) {
        let (event, targets) = {
            let mut guard = self.state.lock().expect("door hub lock");
            let next_seq = guard.sequences.get(&self.source).copied().unwrap_or(0) + 1;
            guard.sequences.insert(self.source.clone(), next_seq);
            let event = DoorEvent {
                source: self.source.clone(),
                sequence: next_seq,
                payload,
            };
            let targets: Vec<DoorEventCallback> = guard
                .subscribers
                .iter()
                .filter(|sub| {
                    sub.sources
                        .as_ref()
                        .is_none_or(|allowed| allowed.iter().any(|s| s == &self.source))
                })
                .map(|sub| Arc::clone(&sub.callback))
                .collect();
            (event, targets)
        };
        for cb in targets {
            cb(&event);
        }
    }
}

impl DoorEventStream {
    /// Pulls the next buffered event, waiting until arrival or returning `None` once closed.
    pub async fn next(&self) -> Option<DoorEvent> {
        loop {
            let notified = self.notify.notified();
            {
                let mut q = self.inner.lock().expect("stream queue lock");
                if let Some(ev) = q.queue.pop_front() {
                    return Some(ev);
                }
                if q.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// Closes the stream, clears buffered items, and detaches from the hub.
    pub fn close(&mut self) {
        {
            let mut q = self.inner.lock().expect("stream queue lock");
            q.closed = true;
            q.queue.clear();
        }
        self.guard.take();
        self.notify.notify_waiters();
    }
}

impl Drop for DoorEventStream {
    fn drop(&mut self) {
        self.close();
    }
}

// ===========================================================================
// LaunchEventPublisher, DoorHealthPublisher, QuotaExpiringPublisher
// ===========================================================================

/// Diffs session registry snapshots on each supervisor tick and publishes launch lifecycle events.
pub struct LaunchEventPublisher {
    publisher: DoorEventPublisher,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    known: Mutex<Option<BTreeMap<u32, FrontDoorSessionSummary>>>,
}

impl LaunchEventPublisher {
    #[must_use]
    pub fn new(hub: &DoorEventHub, now_ms: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        Self {
            publisher: hub.publisher(LAUNCH_EVENT_SOURCE),
            now_ms,
            known: Mutex::new(None),
        }
    }

    /// Observes the current registry listing (before prune) and the PIDs removed by prune.
    pub fn observe(&self, sessions: &[FrontDoorSessionSummary], pruned: &[u32]) {
        let mut listed = BTreeMap::new();
        for s in sessions {
            listed.insert(s.pid, *s);
        }
        let pruned_set: BTreeSet<u32> = pruned.iter().copied().collect();
        let next_known: BTreeMap<u32, FrontDoorSessionSummary> = listed
            .iter()
            .filter(|(pid, _)| !pruned_set.contains(pid))
            .map(|(pid, s)| (*pid, *s))
            .collect();

        let previous = {
            let mut guard = self.known.lock().expect("launch publisher lock");
            let prev = guard.take();
            *guard = Some(next_known);
            prev
        };
        let Some(previous) = previous else {
            return;
        };

        let mut events = Vec::new();
        for &pid in pruned {
            if let Some(session) = listed.get(&pid) {
                events.push(json!({
                    "kind": "pruned",
                    "pid": pid,
                    "startedAt": session.started_at,
                    "observedAt": (self.now_ms)(),
                }));
            }
        }
        for (pid, session) in &previous {
            if !listed.contains_key(pid) && !pruned_set.contains(pid) {
                events.push(json!({
                    "kind": "ended",
                    "pid": pid,
                    "startedAt": session.started_at,
                    "observedAt": (self.now_ms)(),
                }));
            }
        }
        for (pid, session) in &listed {
            if !previous.contains_key(pid) && !pruned_set.contains(pid) {
                events.push(json!({
                    "kind": "registered",
                    "pid": pid,
                    "startedAt": session.started_at,
                    "observedAt": (self.now_ms)(),
                }));
            }
        }
        for payload in events {
            self.publisher.publish(payload);
        }
    }
}

/// Listener kind in a `listenerFailed` door health event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoorListenerKind {
    Provider,
    Connect,
    Direct,
}

impl DoorListenerKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Connect => "connect",
            Self::Direct => "direct",
        }
    }
}

/// Publishes supervisor lifecycle health events onto `DOOR_HEALTH_EVENT_SOURCE` (`"door"`).
#[derive(Clone)]
pub struct DoorHealthPublisher {
    publisher: DoorEventPublisher,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pid: u32,
}

impl DoorHealthPublisher {
    #[must_use]
    pub fn new(hub: &DoorEventHub, now_ms: Arc<dyn Fn() -> f64 + Send + Sync>, pid: u32) -> Self {
        Self {
            publisher: hub.publisher(DOOR_HEALTH_EVENT_SOURCE),
            now_ms,
            pid,
        }
    }

    pub fn generation(&self, provider_port: u16, connect_port: u16, direct_port: u16) {
        self.publisher.publish(json!({
            "kind": "generation",
            "pid": self.pid,
            "providerPort": provider_port,
            "connectPort": connect_port,
            "directPort": direct_port,
            "observedAt": (self.now_ms)(),
        }));
    }

    pub fn listener_failed(&self, listener: DoorListenerKind, message: &str) {
        self.publisher.publish(json!({
            "kind": "listenerFailed",
            "pid": self.pid,
            "listener": listener.as_str(),
            "message": message,
            "observedAt": (self.now_ms)(),
        }));
    }

    pub fn idle_shutdown(&self) {
        self.publisher.publish(json!({
            "kind": "idleShutdown",
            "pid": self.pid,
            "observedAt": (self.now_ms)(),
        }));
    }

    pub fn binary_turnover(&self) {
        self.publisher.publish(json!({
            "kind": "binaryTurnover",
            "pid": self.pid,
            "observedAt": (self.now_ms)(),
        }));
    }

    pub fn superseded(&self, owner_pid: u32) {
        self.publisher.publish(json!({
            "kind": "superseded",
            "pid": self.pid,
            "ownerPid": owner_pid,
            "observedAt": (self.now_ms)(),
        }));
    }

    pub fn drained(&self) {
        self.publisher.publish(json!({
            "kind": "drained",
            "pid": self.pid,
            "observedAt": (self.now_ms)(),
        }));
    }
}

/// Builds a `usage` event payload from `snapshot` plus `id` (`snapshot.identity`) and optional `name`.
#[must_use]
pub fn usage_change_event_of(snapshot: &UsageSnapshot, name: Option<&str>) -> Value {
    let mut obj = match snapshot.to_json() {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    obj.insert("id".to_owned(), Value::String(snapshot.identity.clone()));
    if let Some(n) = name {
        obj.insert("name".to_owned(), Value::String(n.to_owned()));
    }
    Value::Object(obj)
}

/// Subscribes to `usage` events on [`DoorEventHub`] and publishes expiring-quota notices.
/// Reuses [`QuotaExpiringTracker`] from `crate::keepers`.
pub type IdentityNameLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct QuotaExpiringPublisher {
    publisher: DoorEventPublisher,
    tracker: Arc<Mutex<QuotaExpiringTracker>>,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    name_of: IdentityNameLookup,
    _usage_sub: DoorSubscriptionGuard,
}

impl QuotaExpiringPublisher {
    #[must_use]
    pub fn new(
        hub: &DoorEventHub,
        seed: &[UsageSnapshot],
        now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
        name_of: IdentityNameLookup,
    ) -> Self {
        let publisher = hub.publisher(QUOTA_EXPIRING_EVENT_SOURCE);
        let tracker = Arc::new(Mutex::new(QuotaExpiringTracker::new(seed)));
        let tracker_cb = Arc::clone(&tracker);
        let sources = [USAGE_EVENT_SOURCE.to_owned()];
        let usage_sub = hub.subscribe(Some(&sources), move |event| {
            if let Some(snap) = UsageSnapshot::from_json(&event.payload) {
                tracker_cb
                    .lock()
                    .expect("quota expiring tracker lock")
                    .on_snapshot(&snap);
            }
        });
        Self {
            publisher,
            tracker,
            now_ms,
            name_of,
            _usage_sub: usage_sub,
        }
    }

    /// Scans all held windows and emits newly expiring notices to [`QUOTA_EXPIRING_EVENT_SOURCE`].
    pub fn check(&self) {
        let now = (self.now_ms)();
        let name_of = Arc::clone(&self.name_of);
        let emitted = {
            let mut guard = self.tracker.lock().expect("quota expiring tracker lock");
            guard.check(now, &|id| name_of(id))
        };
        for ev in emitted {
            self.publisher.publish(ev.to_json());
        }
    }
}

// ===========================================================================
// RcEventFanout
// ===========================================================================

/// Single event emitted from a Remote Control session's client read stream.
#[derive(Clone, Debug, PartialEq)]
pub struct RcStreamEvent {
    pub session: String,
    pub envelope: Value,
}

impl RcStreamEvent {
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "session": self.session,
            "envelope": self.envelope,
        })
    }

    #[must_use]
    pub fn sequence_num(&self) -> Option<i64> {
        self.envelope
            .get("sequence_num")
            .and_then(Value::as_i64)
            .or_else(|| {
                self.envelope
                    .get("sequence_num")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<i64>().ok())
            })
    }
}

type RcStreamCallback = Arc<dyn Fn(&RcStreamEvent) + Send + Sync>;

struct RcFanoutSub {
    id: u64,
    session: Option<String>,
    cb: RcStreamCallback,
}

#[derive(Default)]
struct RcFanoutState {
    next_id: u64,
    subs: Vec<RcFanoutSub>,
    mirror: Option<DoorEventPublisher>,
}

/// Synchronous Remote Control stream fan-out, optionally mirrored onto [`DoorEventHub`].
#[derive(Clone, Default)]
pub struct RcEventFanout {
    state: Arc<Mutex<RcFanoutState>>,
}

/// Detaches an [`RcEventFanout`] listener on drop or explicit detach.
pub struct RcFanoutGuard {
    id: u64,
    state: Arc<Mutex<RcFanoutState>>,
    detached: bool,
}

impl RcFanoutGuard {
    pub fn detach(mut self) {
        self.remove_now();
    }

    fn remove_now(&mut self) {
        if self.detached {
            return;
        }
        self.detached = true;
        let mut guard = self.state.lock().expect("rc fanout lock");
        guard.subs.retain(|s| s.id != self.id);
    }
}

impl Drop for RcFanoutGuard {
    fn drop(&mut self) {
        self.remove_now();
    }
}

impl RcEventFanout {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Delivers `event` to all matching RC subscribers, then mirrors onto the door hub if bridged.
    pub fn publish(&self, event: &RcStreamEvent) {
        let (targets, mirror) = {
            let guard = self.state.lock().expect("rc fanout lock");
            let targets: Vec<RcStreamCallback> = guard
                .subs
                .iter()
                .filter(|sub| sub.session.as_deref().is_none_or(|s| s == event.session))
                .map(|sub| Arc::clone(&sub.cb))
                .collect();
            (targets, guard.mirror.clone())
        };
        for cb in targets {
            cb(event);
        }
        if let Some(hub_pub) = mirror {
            hub_pub.publish(event.to_json());
        }
    }

    /// Subscribes to RC events (`session = None` matches every session).
    #[must_use]
    pub fn subscribe<F>(&self, session: Option<&str>, cb: F) -> RcFanoutGuard
    where
        F: Fn(&RcStreamEvent) + Send + Sync + 'static,
    {
        let mut guard = self.state.lock().expect("rc fanout lock");
        guard.next_id += 1;
        let id = guard.next_id;
        guard.subs.push(RcFanoutSub {
            id,
            session: session.map(str::to_owned),
            cb: Arc::new(cb),
        });
        RcFanoutGuard {
            id,
            state: Arc::clone(&self.state),
            detached: false,
        }
    }
}

/// Bridges `fanout` so every published [`RcStreamEvent`] also publishes under `"rc"` on `hub`.
#[must_use]
pub fn rc_fanout_on_door_hub(fanout: &RcEventFanout, hub: &DoorEventHub) -> RcEventFanout {
    let mirror = hub.publisher(DOOR_EVENT_SOURCE_RC);
    let mut guard = fanout.state.lock().expect("rc fanout lock");
    guard.mirror = Some(mirror);
    drop(guard);
    fanout.clone()
}

// ===========================================================================
// RcSessionEventLog & Follower
// ===========================================================================

/// Why a tracked Remote Control session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RcSessionEndReason {
    Expired,
    Archived,
    Conflict,
}

impl RcSessionEndReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Archived => "archived",
            Self::Conflict => "conflict",
        }
    }
}

/// Why a pending control request retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RcPendingRetireReason {
    Answered,
    Withdrawn,
    WorkerStopped,
    SessionEnded,
}

impl RcPendingRetireReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Withdrawn => "withdrawn",
            Self::WorkerStopped => "worker-stopped",
            Self::SessionEnded => "session-ended",
        }
    }
}

/// Unstamped Remote Control state transition emitted by `rc_sessions`.
#[derive(Clone, Debug, PartialEq)]
pub enum RcSessionTransition {
    SessionAppeared {
        session: String,
        at: f64,
    },
    SessionEnded {
        session: String,
        reason: RcSessionEndReason,
        at: f64,
    },
    WorkerState {
        session: String,
        state: String,
        previous: Option<String>,
        at: f64,
    },
    PendingBorn {
        session: String,
        request_id: String,
        kind: String,
        summary: String,
        at: f64,
    },
    PendingRetired {
        session: String,
        request_id: String,
        reason: RcPendingRetireReason,
        at: f64,
    },
}

/// Cursor-stamped entry retained inside [`RcSessionEventLog`].
#[derive(Clone, Debug, PartialEq)]
pub struct RcSessionEvent {
    pub cursor: String,
    pub sequence: u64,
    pub transition: RcSessionTransition,
}

impl RcSessionEvent {
    #[must_use]
    pub fn session(&self) -> &str {
        match &self.transition {
            RcSessionTransition::SessionAppeared { session, .. }
            | RcSessionTransition::SessionEnded { session, .. }
            | RcSessionTransition::WorkerState { session, .. }
            | RcSessionTransition::PendingBorn { session, .. }
            | RcSessionTransition::PendingRetired { session, .. } => session,
        }
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        match &self.transition {
            RcSessionTransition::SessionAppeared { session, at } => json!({
                "kind": "session-appeared",
                "cursor": self.cursor,
                "sequence": self.sequence,
                "session": session,
                "at": at,
            }),
            RcSessionTransition::SessionEnded {
                session,
                reason,
                at,
            } => json!({
                "kind": "session-ended",
                "cursor": self.cursor,
                "sequence": self.sequence,
                "session": session,
                "reason": reason.as_str(),
                "at": at,
            }),
            RcSessionTransition::WorkerState {
                session,
                state,
                previous,
                at,
            } => {
                let mut obj = Map::new();
                obj.insert("kind".to_owned(), Value::String("worker-state".to_owned()));
                obj.insert("cursor".to_owned(), Value::String(self.cursor.clone()));
                obj.insert("sequence".to_owned(), json!(self.sequence));
                obj.insert("session".to_owned(), Value::String(session.clone()));
                obj.insert("state".to_owned(), Value::String(state.clone()));
                if let Some(prev) = previous {
                    obj.insert("previous".to_owned(), Value::String(prev.clone()));
                }
                obj.insert("at".to_owned(), json!(at));
                Value::Object(obj)
            }
            RcSessionTransition::PendingBorn {
                session,
                request_id,
                kind,
                summary,
                at,
            } => json!({
                "kind": "pending-born",
                "cursor": self.cursor,
                "sequence": self.sequence,
                "session": session,
                "requestId": request_id,
                "type": kind,
                "summary": summary,
                "at": at,
            }),
            RcSessionTransition::PendingRetired {
                session,
                request_id,
                reason,
                at,
            } => json!({
                "kind": "pending-retired",
                "cursor": self.cursor,
                "sequence": self.sequence,
                "session": session,
                "requestId": request_id,
                "reason": reason.as_str(),
                "at": at,
            }),
        }
    }
}

/// Cursor-paged read response matching `RcSessionEventsReadOutputSchema`.
#[derive(Clone, Debug, PartialEq)]
pub enum RcSessionEventReadResult {
    Ok {
        events: Vec<RcSessionEvent>,
        cursor: String,
        more: bool,
        head: String,
    },
    Expired {
        message: String,
        head: String,
    },
}

impl RcSessionEventReadResult {
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Ok {
                events,
                cursor,
                more,
                head,
            } => json!({
                "status": "ok",
                "events": events.iter().map(RcSessionEvent::to_json).collect::<Vec<_>>(),
                "cursor": cursor,
                "more": more,
                "head": head,
            }),
            Self::Expired { message, head } => json!({
                "status": "expired",
                "message": message,
                "head": head,
            }),
        }
    }
}

/// Error returned when resuming after a cursor that fell out of retention or belongs to another door generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcSessionEventCursorExpiredError {
    pub message: String,
    pub head: String,
}

impl fmt::Display for RcSessionEventCursorExpiredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RcSessionEventCursorExpiredError {}

/// Truncates `text` to at most `max_utf16_units` UTF-16 code units, appending `"..."` if cut
/// and never splitting a surrogate pair (non-BMP scalar stays whole or is omitted cleanly).
fn bounded_utf16(text: &str, max_utf16_units: usize) -> String {
    let total_utf16: usize = text.chars().map(char::len_utf16).sum();
    if total_utf16 <= max_utf16_units {
        return text.to_owned();
    }
    let keep_budget = max_utf16_units.saturating_sub(CUT_MARKER.len());
    let mut used = 0usize;
    let mut byte_end = 0usize;
    for ch in text.chars() {
        let w = ch.len_utf16();
        if used + w > keep_budget {
            break;
        }
        used += w;
        byte_end += ch.len_utf8();
    }
    let mut out = String::with_capacity(byte_end + CUT_MARKER.len());
    out.push_str(&text[..byte_end]);
    out.push_str(CUT_MARKER);
    out
}

fn bounded_transition(transition: &RcSessionTransition) -> RcSessionTransition {
    match transition {
        RcSessionTransition::SessionAppeared { session, at } => {
            RcSessionTransition::SessionAppeared {
                session: bounded_utf16(session, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
                at: *at,
            }
        }
        RcSessionTransition::SessionEnded {
            session,
            reason,
            at,
        } => RcSessionTransition::SessionEnded {
            session: bounded_utf16(session, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
            reason: *reason,
            at: *at,
        },
        RcSessionTransition::WorkerState {
            session,
            state,
            previous,
            at,
        } => RcSessionTransition::WorkerState {
            session: bounded_utf16(session, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
            state: bounded_utf16(state, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
            previous: previous
                .as_deref()
                .map(|p| bounded_utf16(p, RC_SESSION_EVENT_TOKEN_MAX_CHARS)),
            at: *at,
        },
        RcSessionTransition::PendingBorn {
            session,
            request_id,
            kind,
            summary,
            at,
        } => RcSessionTransition::PendingBorn {
            session: bounded_utf16(session, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
            request_id: bounded_utf16(request_id, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
            kind: bounded_utf16(kind, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
            summary: bounded_utf16(summary, RC_SESSION_EVENT_SUMMARY_MAX_CHARS),
            at: *at,
        },
        RcSessionTransition::PendingRetired {
            session,
            request_id,
            reason,
            at,
        } => RcSessionTransition::PendingRetired {
            session: bounded_utf16(session, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
            request_id: bounded_utf16(request_id, RC_SESSION_EVENT_TOKEN_MAX_CHARS),
            reason: *reason,
            at: *at,
        },
    }
}

fn cursor_of(generation: &str, sequence: u64) -> String {
    format!("{generation}{CURSOR_SEPARATOR}{sequence}")
}

fn parse_cursor(cursor: &str) -> Option<(&str, u64)> {
    let at = cursor.rfind(CURSOR_SEPARATOR)?;
    if at == 0 {
        return None;
    }
    let digits = &cursor[at + 1..];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seq = digits.parse::<u64>().ok()?;
    Some((&cursor[..at], seq))
}

struct RcEventLogInner {
    generation: String,
    capacity: usize,
    events: VecDeque<RcSessionEvent>,
    last_sequence: u64,
    closed: bool,
}

impl RcEventLogInner {
    fn head(&self) -> String {
        cursor_of(&self.generation, self.last_sequence)
    }

    fn expired(&self, reason: &str) -> RcSessionEventReadResult {
        RcSessionEventReadResult::Expired {
            message: format!("{reason}; {RESYNC_ADVICE}"),
            head: self.head(),
        }
    }

    fn read(
        &self,
        since: Option<&str>,
        session: Option<&str>,
        limit: Option<usize>,
    ) -> RcSessionEventReadResult {
        let mut after = 0u64;
        if let Some(cursor) = since {
            let Some((gen_part, seq)) = parse_cursor(cursor) else {
                return self.expired(&format!("\"{cursor}\" is not a cursor this door issues"));
            };
            if gen_part != self.generation {
                return self.expired(&format!(
                    "the cursor \"{cursor}\" was issued by another generation of the front door, whose events this one never held"
                ));
            }
            if seq > self.last_sequence {
                return self.expired(&format!(
                    "the cursor \"{cursor}\" names an event past this door's newest"
                ));
            }
            let oldest = self
                .events
                .front()
                .map_or(self.last_sequence + 1, |e| e.sequence);
            if seq + 1 < oldest {
                return self.expired(&format!(
                    "the events after \"{cursor}\" have been evicted (the log retains the newest {} and the oldest it still holds is \"{}\")",
                    self.capacity,
                    cursor_of(&self.generation, oldest)
                ));
            }
            after = seq;
        }

        let mut selected: Vec<RcSessionEvent> = Vec::new();
        let mut cursor = self.head();
        let mut more = false;
        for event in &self.events {
            if event.sequence <= after || session.is_some_and(|s| event.session() != s) {
                continue;
            }
            if limit.is_some_and(|lim| selected.len() == lim) {
                more = true;
                if let Some(last) = selected.last() {
                    cursor.clone_from(&last.cursor);
                }
                break;
            }
            selected.push(event.clone());
        }
        RcSessionEventReadResult::Ok {
            events: selected,
            cursor,
            more,
            head: self.head(),
        }
    }
}

/// Bounded in-memory supervision log of Remote Control session transitions.
#[derive(Clone)]
pub struct RcSessionEventLog {
    inner: Arc<Mutex<RcEventLogInner>>,
    epoch_tx: Arc<watch::Sender<u64>>,
}

impl RcSessionEventLog {
    /// Creates a log stamped with `generation` holding at most `capacity` entries.
    ///
    /// # Errors
    ///
    /// Returns an error if `generation` contains `.` or exceeds 36 UTF-16 code units.
    pub fn new(generation: String, capacity: usize) -> Result<Self, String> {
        if generation.contains(CURSOR_SEPARATOR) {
            return Err(format!(
                "a door generation id must not contain \"{CURSOR_SEPARATOR}\", which separates a cursor's generation from its sequence"
            ));
        }
        if generation.chars().map(char::len_utf16).sum::<usize>()
            > RC_SESSION_EVENT_GENERATION_MAX_CHARS
        {
            return Err(format!(
                "a door generation id must be at most {RC_SESSION_EVENT_GENERATION_MAX_CHARS} characters, a UUID's length"
            ));
        }
        let (epoch_tx, _) = watch::channel(0u64);
        Ok(Self {
            inner: Arc::new(Mutex::new(RcEventLogInner {
                generation,
                capacity,
                events: VecDeque::with_capacity(capacity.min(256)),
                last_sequence: 0,
                closed: false,
            })),
            epoch_tx: Arc::new(epoch_tx),
        })
    }

    pub fn append(&self, transition: RcSessionTransition) {
        {
            let mut guard = self.inner.lock().expect("rc event log lock");
            guard.last_sequence += 1;
            let seq = guard.last_sequence;
            let cursor = cursor_of(&guard.generation, seq);
            guard.events.push_back(RcSessionEvent {
                cursor,
                sequence: seq,
                transition: bounded_transition(&transition),
            });
            while guard.events.len() > guard.capacity {
                guard.events.pop_front();
            }
        }
        self.epoch_tx.send_modify(|v| *v += 1);
    }

    #[must_use]
    pub fn head(&self) -> String {
        self.inner.lock().expect("rc event log lock").head()
    }

    #[must_use]
    pub fn read(
        &self,
        since: Option<&str>,
        session: Option<&str>,
        limit: Option<usize>,
    ) -> RcSessionEventReadResult {
        self.inner
            .lock()
            .expect("rc event log lock")
            .read(since, session, limit)
    }

    /// Marks the log closed, waking all waiting followers to drain and exit cleanly. Idempotent.
    pub fn close(&self) {
        let already = {
            let mut guard = self.inner.lock().expect("rc event log lock");
            if guard.closed {
                true
            } else {
                guard.closed = true;
                false
            }
        };
        if !already {
            self.epoch_tx.send_modify(|v| *v += 1);
        }
    }

    #[must_use]
    pub fn closed(&self) -> bool {
        self.inner.lock().expect("rc event log lock").closed
    }

    /// Current active follower watch receiver count (mirrors listener attachment tracking).
    #[must_use]
    pub fn active_followers(&self) -> usize {
        self.epoch_tx.receiver_count()
    }
}

/// Reason [`RcSessionEventFollower::next`] terminated with an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RcEventFollowError {
    Expired(RcSessionEventCursorExpiredError),
    Cancelled,
}

impl fmt::Display for RcEventFollowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired(e) => e.fmt(f),
            Self::Cancelled => f.write_str("follower cancelled"),
        }
    }
}

impl std::error::Error for RcEventFollowError {}

/// Incremental live follower over [`RcSessionEventLog`].
pub struct RcSessionEventFollower {
    log: RcSessionEventLog,
    cursor: String,
    session: Option<String>,
    pending: VecDeque<RcSessionEvent>,
    rx: watch::Receiver<u64>,
    cancel: watch::Receiver<bool>,
}

/// Creates a follower whose start cursor is fixed synchronously at call time.
#[must_use]
pub fn follow_rc_session_events(
    log: &RcSessionEventLog,
    since: Option<&str>,
    session: Option<String>,
    cancel: watch::Receiver<bool>,
) -> RcSessionEventFollower {
    let cursor = since.map(str::to_owned).unwrap_or_else(|| log.head());
    RcSessionEventFollower {
        log: log.clone(),
        cursor,
        session,
        pending: VecDeque::new(),
        rx: log.epoch_tx.subscribe(),
        cancel,
    }
}

impl RcSessionEventFollower {
    /// Checks synchronously whether the current start cursor is valid without waiting for events.
    ///
    /// # Errors
    ///
    /// Returns [`RcSessionEventCursorExpiredError`] if `cursor` cannot be honoured.
    pub fn check_start_cursor(&self) -> Result<(), RcSessionEventCursorExpiredError> {
        match self
            .log
            .read(Some(&self.cursor), self.session.as_deref(), None)
        {
            RcSessionEventReadResult::Ok { .. } => Ok(()),
            RcSessionEventReadResult::Expired { message, head } => {
                Err(RcSessionEventCursorExpiredError { message, head })
            }
        }
    }

    /// Pulls the next event, replaying gaps first and then waiting cleanly until append, close, or cancel.
    ///
    /// # Errors
    ///
    /// Returns `Expired` when the cursor falls outside retention, or `Cancelled` when `cancel` fires.
    pub async fn next(&mut self) -> Result<Option<RcSessionEvent>, RcEventFollowError> {
        loop {
            if *self.cancel.borrow() {
                return Err(RcEventFollowError::Cancelled);
            }
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            let (closed_before_read, read_result) = {
                let guard = self.log.inner.lock().expect("rc event log lock");
                let closed = guard.closed;
                // Mark current watch generation seen before releasing lock so no append is missed.
                let _ = self.rx.borrow_and_update();
                let res = guard.read(Some(&self.cursor), self.session.as_deref(), None);
                (closed, res)
            };
            match read_result {
                RcSessionEventReadResult::Expired { message, head } => {
                    return Err(RcEventFollowError::Expired(
                        RcSessionEventCursorExpiredError { message, head },
                    ));
                }
                RcSessionEventReadResult::Ok { events, cursor, .. } => {
                    if !events.is_empty() {
                        self.cursor = cursor.clone();
                        self.pending.extend(events);
                        if let Some(first) = self.pending.pop_front() {
                            return Ok(Some(first));
                        }
                    }
                    self.cursor = cursor;
                    if closed_before_read {
                        return Ok(None);
                    }
                }
            }
            tokio::select! {
                biased;
                res = self.cancel.changed() => {
                    if res.is_err() || *self.cancel.borrow() {
                        return Err(RcEventFollowError::Cancelled);
                    }
                }
                res = self.rx.changed() => {
                    if res.is_err() && self.log.closed() {
                        return Ok(None);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agent_shim_core::iso_time::iso_of;
    use agent_shim_core::usage::FIVE_HOUR_WINDOW_MS;
    use agent_shim_core::usage::rate_limit::{QuotaWindow, UnifiedRateLimit};
    use agent_shim_core::usage::windows::{ProviderUsageState, RateLimitState, UsageSnapshot};

    use super::*;

    const GEN: &str = "00000000-0000-4000-8000-0000000000aa";
    const OTHER_GEN: &str = "00000000-0000-4000-8000-0000000000bb";
    const SESSION_A: &str = "cse_00000000-0000-4000-8000-00000000000a";
    const SESSION_B: &str = "cse_00000000-0000-4000-8000-00000000000b";

    #[tokio::test]
    async fn door_event_hub_filters_sequences_per_source_and_drops_oldest_over_buffer() {
        let hub = DoorEventHub::new();
        let p1 = hub.publisher("first");
        let p2 = hub.publisher("second");

        let received = Arc::new(Mutex::new(Vec::<DoorEvent>::new()));
        let rec_clone = Arc::clone(&received);
        let guard = hub.subscribe(Some(&["first".to_owned()]), move |ev| {
            rec_clone.lock().expect("lock").push(ev.clone());
        });

        p1.publish(json!({ "step": 1 }));
        p2.publish(json!({ "step": "ignored" }));
        hub.publisher("first").publish(json!({ "step": 2 }));
        guard.detach();
        p1.publish(json!({ "step": 3 }));

        let list = received.lock().expect("lock").clone();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].sequence, 1);
        assert_eq!(list[1].sequence, 2);
        assert_eq!(hub.sources(), vec!["first", "second"]);

        let mut stream = hub.stream(Some(&["first".to_owned()]));
        for step in 1..=(DOOR_EVENT_BUFFER_EVENTS + 5) {
            p1.publish(json!({ "step": step }));
        }
        let first_survived = stream.next().await.expect("event");
        assert_eq!(first_survived.payload["step"], 6);
        stream.close();
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn launch_event_publisher_diffs_and_orders_departures_before_arrivals() {
        let hub = DoorEventHub::new();
        let received = Arc::new(Mutex::new(Vec::new()));
        let rec = Arc::clone(&received);
        let _sub = hub.subscribe(None, move |ev| {
            rec.lock().expect("lock").push(ev.clone());
        });

        let clock = Arc::new(AtomicUsize::new(1000));
        let clock_cb = Arc::clone(&clock);
        #[allow(clippy::cast_precision_loss)]
        let publisher = LaunchEventPublisher::new(
            &hub,
            Arc::new(move || clock_cb.load(Ordering::SeqCst) as f64),
        );

        let entry = |pid: u32, started_at: u64| FrontDoorSessionSummary {
            pid,
            started_at,
            supervisor_pid: None,
        };

        publisher.observe(&[entry(302, 200)], &[]);
        assert!(received.lock().expect("lock").is_empty());

        clock.store(2000, Ordering::SeqCst);
        publisher.observe(&[entry(301, 100), entry(303, 300), entry(304, 400)], &[303]);

        let pairs: Vec<(String, u64)> = received
            .lock()
            .expect("lock")
            .iter()
            .map(|e| {
                (
                    e.payload["kind"].as_str().expect("kind").to_owned(),
                    e.payload["pid"].as_u64().expect("pid"),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("pruned".to_owned(), 303),
                ("ended".to_owned(), 302),
                ("registered".to_owned(), 301),
                ("registered".to_owned(), 304),
            ]
        );
    }

    #[test]
    fn door_health_and_quota_expiring_publishers_emit_expected_events() {
        let hub = DoorEventHub::new();
        let usage_pub = hub.publisher(USAGE_EVENT_SOURCE);
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev_clone = Arc::clone(&events);
        let _sub = hub.subscribe(None, move |e| {
            ev_clone.lock().expect("lock").push(e.clone())
        });

        let now = 1_791_374_400_000.0_f64;
        #[allow(clippy::cast_precision_loss)]
        let span_final = (FIVE_HOUR_WINDOW_MS as f64) * QUOTA_EXPIRING_WINDOW_FRACTION;
        let reset_at = now + span_final - 1_000.0;

        let health = DoorHealthPublisher::new(&hub, Arc::new(move || now), 42);
        health.generation(8001, 8002, 8003);
        health.listener_failed(DoorListenerKind::Connect, "EADDRINUSE");

        let mk_snap = |resets_ms: f64| UsageSnapshot {
            identity: "work".to_owned(),
            updated_at: iso_of(now).expect("iso"),
            account: None,
            providers: BTreeMap::from([(
                "anthropic".to_owned(),
                ProviderUsageState {
                    last_request_at: Some(iso_of(now).expect("iso")),
                    last_status: Some(200),
                    last_model: None,
                    rate_limit: Some(RateLimitState {
                        observed_at: iso_of(now).expect("iso"),
                        headers: BTreeMap::new(),
                        unified: Some(UnifiedRateLimit {
                            five_hour: Some(QuotaWindow {
                                utilization: Some(0.5),
                                resets_at: Some(iso_of(resets_ms).expect("iso")),
                                status: Some("allowed".to_owned()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        plan_windows_unavailable_at: None,
                    }),
                    last_limit: None,
                    quota: None,
                },
            )]),
        };

        let expiring = QuotaExpiringPublisher::new(
            &hub,
            &[],
            Arc::new(move || now),
            Arc::new(|id| (id == "work").then(|| "client".to_owned())),
        );
        let usage_ev = usage_change_event_of(&mk_snap(reset_at), Some("client"));
        assert_eq!(usage_ev["id"], "work");
        assert_eq!(usage_ev["name"], "client");
        usage_pub.publish(usage_ev);

        expiring.check();
        expiring.check();

        let captured = events.lock().expect("lock");
        let exp: Vec<_> = captured
            .iter()
            .filter(|e| e.source == QUOTA_EXPIRING_EVENT_SOURCE)
            .collect();
        assert_eq!(exp.len(), 1);
        assert_eq!(exp[0].payload["id"], "work");
        assert_eq!(exp[0].payload["name"], "client");
        assert_eq!(exp[0].payload["window"], "fiveHour");

        let dh: Vec<_> = captured
            .iter()
            .filter(|e| e.source == DOOR_HEALTH_EVENT_SOURCE)
            .collect();
        assert_eq!(dh.len(), 2);
        assert_eq!(dh[0].payload["kind"], "generation");
        assert_eq!(dh[1].payload["kind"], "listenerFailed");
    }

    #[test]
    fn rc_event_fanout_mirrors_onto_door_hub() {
        let hub = DoorEventHub::new();
        let hub_events = Arc::new(Mutex::new(Vec::new()));
        let hub_clone = Arc::clone(&hub_events);
        let _h = hub.subscribe(Some(&[DOOR_EVENT_SOURCE_RC.to_owned()]), move |e| {
            hub_clone.lock().expect("lock").push(e.clone());
        });

        let fanout = rc_fanout_on_door_hub(&RcEventFanout::new(), &hub);
        let direct = Arc::new(Mutex::new(Vec::new()));
        let direct_clone = Arc::clone(&direct);
        let _d = fanout.subscribe(Some(SESSION_A), move |e| {
            direct_clone.lock().expect("lock").push(e.clone());
        });

        let ev_a = RcStreamEvent {
            session: SESSION_A.to_owned(),
            envelope: json!({ "event_type": "user", "sequence_num": 5, "source": "worker" }),
        };
        let ev_b = RcStreamEvent {
            session: SESSION_B.to_owned(),
            envelope: json!({ "event_type": "user", "sequence_num": 6, "source": "worker" }),
        };
        fanout.publish(&ev_a);
        fanout.publish(&ev_b);

        assert_eq!(direct.lock().expect("lock").len(), 1);
        let mirrored = hub_events.lock().expect("lock");
        assert_eq!(mirrored.len(), 2);
        assert_eq!(mirrored[0].source, DOOR_EVENT_SOURCE_RC);
        assert_eq!(mirrored[0].payload["session"], SESSION_A);
        assert_eq!(mirrored[1].payload["session"], SESSION_B);
    }

    #[tokio::test]
    async fn rc_session_event_log_truncates_utf16_safely_pages_and_follows_cursors() {
        assert!(RcSessionEventLog::new(format!("{GEN}0"), 10).is_err());
        assert!(RcSessionEventLog::new("a.b".to_owned(), 10).is_err());

        let log = RcSessionEventLog::new(GEN.to_owned(), 3).expect("log");
        assert_eq!(log.head(), format!("{GEN}.0"));

        let kept_units = RC_SESSION_EVENT_TOKEN_MAX_CHARS - CUT_MARKER.len();
        let over = format!("{}{}", "a".repeat(kept_units - 1), "\u{1F600}".repeat(20));
        log.append(RcSessionTransition::WorkerState {
            session: SESSION_A.to_owned(),
            state: over,
            previous: None,
            at: 1.0,
        });
        let read1 = log.read(None, None, None);
        let RcSessionEventReadResult::Ok { events, .. } = read1 else {
            panic!("expected ok read");
        };
        let RcSessionTransition::WorkerState { ref state, .. } = events[0].transition else {
            panic!("expected worker state");
        };
        assert_eq!(state, &format!("{}...", "a".repeat(kept_units - 1)));

        for at in 2..=5 {
            log.append(RcSessionTransition::SessionAppeared {
                session: SESSION_B.to_owned(),
                at: f64::from(at),
            });
        }

        // Window of 3 retains 3, 4, 5: since 2 is valid, since 1 is expired.
        match log.read(Some(&format!("{GEN}.2")), None, Some(2)) {
            RcSessionEventReadResult::Ok {
                events,
                cursor,
                more,
                head,
            } => {
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].sequence, 3);
                assert_eq!(cursor, format!("{GEN}.4"));
                assert!(more);
                assert_eq!(head, format!("{GEN}.5"));
            }
            RcSessionEventReadResult::Expired { .. } => panic!("since .2 should be valid"),
        }

        match log.read(Some(&format!("{GEN}.1")), None, None) {
            RcSessionEventReadResult::Expired { message, head } => {
                assert!(message.contains("cursor expired, resync from status"));
                assert_eq!(head, format!("{GEN}.5"));
            }
            RcSessionEventReadResult::Ok { .. } => panic!("since .1 must expire"),
        }
        assert!(matches!(
            log.read(Some(&format!("{OTHER_GEN}.1")), None, None),
            RcSessionEventReadResult::Expired { .. }
        ));
        assert!(matches!(
            log.read(Some("not-a-cursor"), None, None),
            RcSessionEventReadResult::Expired { .. }
        ));

        let (_tx, cancel_rx) = watch::channel(false);
        let mut follower =
            follow_rc_session_events(&log, Some(&format!("{GEN}.4")), None, cancel_rx);
        follower.check_start_cursor().expect("valid cursor");
        let first = follower.next().await.expect("ok").expect("event 5");
        assert_eq!(first.sequence, 5);

        let log_bg = log.clone();
        tokio::spawn(async move {
            log_bg.append(RcSessionTransition::SessionAppeared {
                session: SESSION_A.to_owned(),
                at: 6.0,
            });
            log_bg.close();
        });
        let live = follower.next().await.expect("ok").expect("event 6");
        assert_eq!(live.sequence, 6);
        assert!(follower.next().await.expect("ok").is_none());
    }
}
