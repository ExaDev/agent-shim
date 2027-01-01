//! Remote Control client stream attachment (`SseParser`, `RcStreamDial`, `RcStreamHub`) and upstream worker client (`RcUpstreamPorts`, `RcUpstreamWorker`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_net::http_client::{BoxBody, PooledHttpClient, empty_body, full_body};
use agent_shim_net::http_server::random_uuid_v4;
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, Request};
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, mpsc, watch};

use crate::events::{RcEventFanout, RcStreamEvent};
use crate::rc_sessions::{RcCredentialStore, RcSessionTracker};
use crate::rc_writes::{
    BoxFuture, RcDialAnswer, RcDialTarget, RcWriteStatePort, build_rc_mark_read_body,
    rc_read_headers, url_encode_segment,
};

/// Exponential backoff sequence (ms) after stream disconnects or transient 401/5xx failures.
pub const RC_STREAM_BACKOFF_MS: [u64; 5] = [1_000, 2_000, 5_000, 15_000, 30_000];
/// Default presence pulse interval (ms) while an attachment stays connected.
pub const RC_PRESENCE_INTERVAL_MS: u64 = 30_000;
/// Maximum buffered line bytes inside [`SseParser`] before guarding against unbounded lines (`4 MiB`).
pub const SSE_LINE_CAP_BYTES: usize = 4 * 1024 * 1024;

// ===========================================================================
// 1. Streaming SSE Parser & Client Envelope Decoder
// ===========================================================================

/// One dispatched Server-Sent Event frame (`event:`, optional `id:`, non-empty joined `data:`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseParsedEvent {
    pub event: Option<String>,
    pub id: Option<String>,
    pub data: String,
}

/// Incremental UTF-8/BOM-aware Server-Sent Events parser splitting `\r`, `\n`, and `\r\n` across
/// arbitrary network chunk boundaries (`createSseParser`).
pub struct SseParser {
    utf8_tail: Vec<u8>,
    saw_first_char: bool,
    pending_cr: bool,
    current_line: String,
    event_name: Option<String>,
    last_id: Option<String>,
    data_lines: Vec<String>,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    #[must_use]
    pub fn new() -> Self {
        Self {
            utf8_tail: Vec::new(),
            saw_first_char: false,
            pending_cr: false,
            current_line: String::new(),
            event_name: None,
            last_id: None,
            data_lines: Vec::new(),
        }
    }

    /// Feeds raw bytes into the SSE parser and returns any completed events.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseParsedEvent> {
        if bytes.is_empty() {
            return Vec::new();
        }
        let mut combined;
        let slice = if self.utf8_tail.is_empty() {
            bytes
        } else {
            combined = std::mem::take(&mut self.utf8_tail);
            combined.extend_from_slice(bytes);
            &combined
        };

        let mut out = Vec::new();
        let mut pos = 0_usize;
        while pos < slice.len() {
            match std::str::from_utf8(&slice[pos..]) {
                Ok(valid) => {
                    self.feed_str(valid, &mut out);
                    pos = slice.len();
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid = std::str::from_utf8(&slice[pos..pos + valid_len])
                            .expect("validated UTF-8 prefix");
                        self.feed_str(valid, &mut out);
                        pos += valid_len;
                    }
                    if let Some(err_len) = err.error_len() {
                        // Invalid UTF-8 byte sequence: skip and emit U+FFFD replacement char cleanly.
                        self.feed_str("\u{FFFD}", &mut out);
                        pos += err_len;
                    } else {
                        // Incomplete trailing UTF-8 sequence across chunks: hold until next feed.
                        self.utf8_tail.extend_from_slice(&slice[pos..]);
                        break;
                    }
                }
            }
        }
        out
    }

    /// Feeds pre-decoded UTF-8 text into the SSE parser.
    pub fn feed_text(&mut self, text: &str) -> Vec<SseParsedEvent> {
        let mut out = Vec::new();
        self.feed_str(text, &mut out);
        out
    }

    /// Flushes any buffered trailing event at EOF (`\n`).
    pub fn finish(&mut self) -> Vec<SseParsedEvent> {
        let mut out = Vec::new();
        if !self.utf8_tail.is_empty() {
            self.utf8_tail.clear();
            self.feed_str("\u{FFFD}", &mut out);
        }
        if !self.current_line.is_empty() || !self.data_lines.is_empty() {
            if !self.current_line.is_empty() {
                let line = std::mem::take(&mut self.current_line);
                self.process_line(&line, &mut out);
            }
            if !self.data_lines.is_empty() {
                self.dispatch_event(&mut out);
            }
        }
        out
    }

    fn feed_str(&mut self, text: &str, out: &mut Vec<SseParsedEvent>) {
        let mut chars = text.chars();
        if !self.saw_first_char {
            self.saw_first_char = true;
            if let Some(first) = chars.next()
                && first != '\u{FEFF}'
            {
                self.push_char(first, out);
            }
        }
        for ch in chars {
            self.push_char(ch, out);
        }
    }

    fn push_char(&mut self, ch: char, out: &mut Vec<SseParsedEvent>) {
        if self.pending_cr {
            self.pending_cr = false;
            if ch == '\n' {
                return;
            }
        }
        if ch == '\r' {
            self.pending_cr = true;
            let line = std::mem::take(&mut self.current_line);
            self.process_line(&line, out);
        } else if ch == '\n' {
            let line = std::mem::take(&mut self.current_line);
            self.process_line(&line, out);
        } else if self.current_line.len() + ch.len_utf8() <= SSE_LINE_CAP_BYTES {
            self.current_line.push(ch);
        }
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<SseParsedEvent>) {
        if line.is_empty() {
            self.dispatch_event(out);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, raw_val) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event_name = Some(raw_val.to_owned()),
            "data" => self.data_lines.push(raw_val.to_owned()),
            "id" if !raw_val.contains('\0') => {
                self.last_id = Some(raw_val.to_owned());
            }
            _ => {}
        }
    }

    fn dispatch_event(&mut self, out: &mut Vec<SseParsedEvent>) {
        let event = self.event_name.take();
        if self.data_lines.is_empty() {
            return;
        }
        let data = std::mem::take(&mut self.data_lines).join("\n");
        out.push(SseParsedEvent {
            event,
            id: self.last_id.clone(),
            data,
        });
    }
}

/// Validates one SSE event as a CCR `client_event` envelope (`parseRcStreamEnvelope`), normalizing
/// digit-string `sequence_num` values to JSON integers.
#[must_use]
pub fn parse_rc_stream_envelope(event: &SseParsedEvent) -> Option<Value> {
    if event.event.as_deref() != Some("client_event") {
        return None;
    }
    let mut parsed: Value = serde_json::from_str(&event.data).ok()?;
    let obj = parsed.as_object_mut()?;
    let event_type = obj.get("event_type").and_then(Value::as_str)?;
    let source = obj.get("source").and_then(Value::as_str)?;
    if event_type.is_empty() || source.is_empty() {
        return None;
    }
    let seq_num = match obj.get("sequence_num")? {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u64>().ok()?
        }
        _ => return None,
    };
    obj.insert("sequence_num".to_owned(), Value::from(seq_num));
    Some(parsed)
}

// ===========================================================================
// 2. Stream Dial Abstraction (RcStreamDial, RealRcStreamDial, LateRcStreamDial)
// ===========================================================================

/// Streaming response opened by [`RcStreamDial::open_stream`].
pub struct RcOpenStreamAnswer {
    pub status: u16,
    pub chunks: Option<BoxBody>,
}

/// Outbound HTTP/SSE stream abstraction for Remote Control client attachments (`RcStreamDial`).
pub trait RcStreamDial: Send + Sync {
    fn announce_presence<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        client_id: &'a str,
        clear: bool,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>>;

    fn mark_read<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        event_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>>;

    fn open_stream<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        from_sequence_num: Option<u64>,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>>;
}

type StreamTargetResolver = Arc<dyn Fn() -> Option<RcDialTarget> + Send + Sync>;
type StreamDialFactory = Arc<dyn Fn(RcDialTarget) -> Arc<dyn RcStreamDial> + Send + Sync>;
type CachedStreamDial = Option<(RcDialTarget, Arc<dyn RcStreamDial>)>;

/// Late-binding [`RcStreamDial`] wrapper caching per resolved [`RcDialTarget`].
#[derive(Clone)]
pub struct LateRcStreamDial {
    resolve: StreamTargetResolver,
    make_dial: StreamDialFactory,
    cached: Arc<Mutex<CachedStreamDial>>,
}

impl LateRcStreamDial {
    #[must_use]
    pub fn new(resolve: StreamTargetResolver, make_dial: StreamDialFactory) -> Self {
        Self {
            resolve,
            make_dial,
            cached: Arc::new(Mutex::new(None)),
        }
    }

    fn dial_for(&self) -> Arc<dyn RcStreamDial> {
        let target = (self.resolve)().unwrap_or_else(RcDialTarget::default_anthropic);
        let mut guard = self.cached.lock().expect("late rc stream dial lock");
        if let Some((ref existing_target, ref dial)) = *guard
            && *existing_target == target
        {
            return Arc::clone(dial);
        }
        let dial = (self.make_dial)(target.clone());
        *guard = Some((target, Arc::clone(&dial)));
        dial
    }
}

impl RcStreamDial for LateRcStreamDial {
    fn announce_presence<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        client_id: &'a str,
        clear: bool,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        let dial = self.dial_for();
        Box::pin(async move {
            dial.announce_presence(session_id, headers, client_id, clear)
                .await
        })
    }

    fn mark_read<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        event_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        let dial = self.dial_for();
        Box::pin(async move { dial.mark_read(session_id, headers, event_id).await })
    }

    fn open_stream<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        from_sequence_num: Option<u64>,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>> {
        let dial = self.dial_for();
        Box::pin(async move {
            dial.open_stream(session_id, headers, from_sequence_num, cancel)
                .await
        })
    }
}

/// Real HTTP/HTTPS SSE dialer backed by [`PooledHttpClient`].
#[derive(Clone)]
pub struct RealRcStreamDial {
    target: RcDialTarget,
    client: Arc<PooledHttpClient>,
    connect_timeout: Duration,
}

impl RealRcStreamDial {
    #[must_use]
    pub fn new(target: RcDialTarget, client: Arc<PooledHttpClient>, timeout_ms: u64) -> Self {
        Self {
            target,
            client,
            connect_timeout: Duration::from_millis(timeout_ms.max(1)),
        }
    }

    fn build_request(
        &self,
        method: Method,
        path: &str,
        headers: &BTreeMap<String, String>,
        body: Option<String>,
    ) -> Result<Request<BoxBody>, String> {
        let mut builder = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                builder = builder.header(name, val);
            }
        }
        builder = builder.header(http::header::HOST, self.target.host_header());
        let req_body = match body {
            Some(s) => {
                builder = builder.header(http::header::CONTENT_LENGTH, s.len().to_string());
                full_body(Bytes::from(s))
            }
            None => empty_body(),
        };
        builder.body(req_body).map_err(|err| err.to_string())
    }

    async fn send_buffered(
        &self,
        method: Method,
        path: &str,
        headers: &BTreeMap<String, String>,
        body: Option<String>,
    ) -> Result<RcDialAnswer, String> {
        let req = self.build_request(method, path, headers, body)?;
        let http_target = self.target.to_http_target();
        let fut = self
            .client
            .send_with_connect_timeout(&http_target, req, self.connect_timeout);
        let resp = tokio::time::timeout(self.connect_timeout, fut)
            .await
            .map_err(|_| {
                format!(
                    "request timed out after {}ms",
                    self.connect_timeout.as_millis()
                )
            })?
            .map_err(|err| err.to_string())?;
        let status = resp.status().as_u16();
        let bytes = tokio::time::timeout(self.connect_timeout, resp.into_body().collect())
            .await
            .map_err(|_| "response body read timed out".to_owned())?
            .map_err(|err| err.to_string())?
            .to_bytes();
        Ok(RcDialAnswer {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

impl RcStreamDial for RealRcStreamDial {
    fn announce_presence<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        client_id: &'a str,
        clear: bool,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let mut hdrs = headers.clone();
            hdrs.insert("content-type".to_owned(), "application/json".to_owned());
            let body = serde_json::to_string(&json!({ "client_id": client_id, "clear": clear }))
                .map_err(|err| err.to_string())?;
            let path = format!(
                "/v1/code/sessions/{}/client/presence",
                url_encode_segment(session_id)
            );
            self.send_buffered(Method::POST, &path, &hdrs, Some(body))
                .await
        })
    }

    fn mark_read<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        event_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let mut hdrs = headers.clone();
            hdrs.insert("content-type".to_owned(), "application/json".to_owned());
            let body = serde_json::to_string(&build_rc_mark_read_body(event_id))
                .map_err(|err| err.to_string())?;
            let path = format!(
                "/v1/code/sessions/{}/mark_read",
                url_encode_segment(session_id)
            );
            self.send_buffered(Method::POST, &path, &hdrs, Some(body))
                .await
        })
    }

    fn open_stream<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        from_sequence_num: Option<u64>,
        mut cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>> {
        Box::pin(async move {
            let mut hdrs = headers.clone();
            let path = match from_sequence_num {
                Some(seq) => {
                    hdrs.insert("last-event-id".to_owned(), seq.to_string());
                    format!(
                        "/v1/code/sessions/{}/events/stream?from_sequence_num={seq}",
                        url_encode_segment(session_id)
                    )
                }
                None => format!(
                    "/v1/code/sessions/{}/events/stream",
                    url_encode_segment(session_id)
                ),
            };
            let req = self.build_request(Method::GET, &path, &hdrs, None)?;
            let http_target = self.target.to_http_target();
            let send_fut =
                self.client
                    .send_with_connect_timeout(&http_target, req, self.connect_timeout);
            let resp = tokio::select! {
                res = send_fut => res.map_err(|err| err.to_string())?,
                _ = cancel.changed() => {
                    return Err("stream open cancelled".to_owned());
                }
            };
            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                let _ =
                    tokio::time::timeout(Duration::from_secs(2), resp.into_body().collect()).await;
                return Ok(RcOpenStreamAnswer {
                    status,
                    chunks: None,
                });
            }
            Ok(RcOpenStreamAnswer {
                status,
                chunks: Some(resp.into_body()),
            })
        })
    }
}

// ===========================================================================
// 3. Singleton Attachment Hub
// ===========================================================================

/// Configuration for [`RcStreamHub`].
#[derive(Clone)]
pub struct RcStreamHubConfig {
    pub dial: Arc<dyn RcStreamDial>,
    pub fanout: RcEventFanout,
    pub tracker: Arc<RcSessionTracker>,
    pub store: Option<Arc<dyn RcCredentialStore>>,
    pub backoff_ms: Vec<u64>,
    pub presence_interval_ms: u64,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

struct SessionTaskControl {
    cancel_tx: watch::Sender<bool>,
    wake_notify: Arc<Notify>,
}

struct HubInner {
    closed: bool,
    tasks: HashMap<String, SessionTaskControl>,
}

/// Maintains at most one live SSE attachment per tracked session, forwarding client events onto `fanout` and `tracker`, sending read receipts (skipping `mark_read` events), waking on OAuth refresh, and persisting sequence cursors only at attachment boundaries.
pub struct RcStreamHub {
    cfg: Arc<RcStreamHubConfig>,
    inner: Arc<Mutex<HubInner>>,
}

impl RcStreamHub {
    #[must_use]
    pub fn new(mut cfg: RcStreamHubConfig) -> Arc<Self> {
        if cfg.backoff_ms.is_empty() {
            cfg.backoff_ms = RC_STREAM_BACKOFF_MS.to_vec();
        }
        Arc::new(Self {
            cfg: Arc::new(cfg),
            inner: Arc::new(Mutex::new(HubInner {
                closed: false,
                tasks: HashMap::new(),
            })),
        })
    }

    /// Ensures one attachment task is active for `session_id` (or wakes the existing one).
    pub fn attach(self: &Arc<Self>, session_id: &str) {
        let mut inner = self.inner.lock().expect("rc stream hub lock");
        if inner.closed {
            return;
        }
        if let Some(ctrl) = inner.tasks.get(session_id) {
            ctrl.wake_notify.notify_one();
            return;
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let wake_notify = Arc::new(Notify::new());
        inner.tasks.insert(
            session_id.to_owned(),
            SessionTaskControl {
                cancel_tx,
                wake_notify: Arc::clone(&wake_notify),
            },
        );
        drop(inner);

        let cfg = Arc::clone(&self.cfg);
        let hub_inner = Arc::clone(&self.inner);
        let sid = session_id.to_owned();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                run_session_attachment(cfg, hub_inner, sid, cancel_rx, wake_notify).await;
            });
        }
    }

    /// Wakes an attached session immediately (e.g., after observing a refreshed OAuth bearer).
    pub fn notify_oauth_refreshed(&self, session_id: &str) {
        if let Ok(inner) = self.inner.lock()
            && let Some(ctrl) = inner.tasks.get(session_id)
        {
            ctrl.wake_notify.notify_one();
        }
    }

    /// Synchronizes active attachments with [`RcSessionTracker::list`], detaching sessions no
    /// longer tracked and attaching tracked sessions that now hold a client `authorization` bearer.
    pub fn reconcile(self: &Arc<Self>) {
        let tracked = self.cfg.tracker.list();
        let live: HashSet<String> = tracked
            .iter()
            .filter_map(|s| s.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let stale: Vec<String> = {
            let Ok(inner) = self.inner.lock() else {
                return;
            };
            if inner.closed {
                return;
            }
            inner
                .tasks
                .keys()
                .filter(|id| !live.contains(id.as_str()))
                .cloned()
                .collect()
        };
        for id in stale {
            self.detach(&id);
        }
        for id in live {
            let has_task = self
                .inner
                .lock()
                .ok()
                .is_some_and(|g| g.closed || g.tasks.contains_key(&id));
            if has_task {
                continue;
            }
            if self
                .cfg
                .tracker
                .credential_of(&id)
                .and_then(|c| c.authorization)
                .is_some()
            {
                self.attach(&id);
            }
        }
    }

    /// Permanently detaches `session_id` (clearing presence and stopping retries).
    pub fn detach(&self, session_id: &str) {
        let removed = {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            inner.tasks.remove(session_id)
        };
        if let Some(ctrl) = removed {
            let _ = ctrl.cancel_tx.send(true);
            ctrl.wake_notify.notify_one();
        }
    }

    /// Stops every active attachment (clearing presence best-effort) and prevents new attaches.
    pub fn close(&self) {
        let drained: Vec<SessionTaskControl> = {
            let Ok(mut inner) = self.inner.lock() else {
                return;
            };
            inner.closed = true;
            inner.tasks.drain().map(|(_, v)| v).collect()
        };
        for ctrl in drained {
            let _ = ctrl.cancel_tx.send(true);
            ctrl.wake_notify.notify_one();
        }
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.inner.lock().map_or(0, |g| g.tasks.len())
    }
}

/// How one attempt to hold a session's stream open ended, when it did not fail.
enum AttemptEnd {
    Dropped,
    Unauthorized,
}

/// One client the door is to one session: its own id, and the cursor it last stored.
struct Attachment {
    cfg: Arc<RcStreamHubConfig>,
    session_id: String,
    client_id: String,
    stored_cursor: Mutex<Option<u64>>,
    /// Set while receipts fail, so a host that refuses them is named once and not once a chunk.
    receipts_failing: Arc<AtomicBool>,
}

impl Attachment {
    fn log(&self, line: &str) {
        (self.cfg.log)(&format!("rc stream {}: {line}", self.session_id));
    }

    /// Stores how far the session's events have been filed, at the end of an attempt and not once an event.
    fn persist_cursor(&self) {
        let Some(store) = &self.cfg.store else {
            return;
        };
        if let Some(cursor) = self.cfg.tracker.highest_sequence_num_of(&self.session_id)
            && let Ok(mut stored) = self.stored_cursor.lock()
            && *stored != Some(cursor)
        {
            store.write_cursor(&self.session_id, cursor);
            *stored = Some(cursor);
        }
    }

    /// Tells the host the last event of a chunk was read. Nothing waits for it, so a slow host holds no event back.
    fn send_receipt(&self, headers: &BTreeMap<String, String>, event_id: String) {
        let cfg = Arc::clone(&self.cfg);
        let failing = Arc::clone(&self.receipts_failing);
        let (session_id, headers) = (self.session_id.clone(), headers.clone());
        tokio::spawn(async move {
            match cfg
                .dial
                .mark_read(&session_id, &headers, Some(&event_id))
                .await
            {
                Ok(_) => failing.store(false, Ordering::Release),
                Err(error) => {
                    if !failing.swap(true, Ordering::AcqRel) {
                        (cfg.log)(&format!(
                            "rc stream {session_id}: the read receipt for event {event_id} could not be sent ({error}); further receipt failures stay quiet until one lands"
                        ));
                    }
                }
            }
        });
    }

    async fn clear_presence(&self) {
        let credential = self
            .cfg
            .tracker
            .credential_of(&self.session_id)
            .or_else(|| {
                self.cfg
                    .store
                    .as_ref()
                    .and_then(|store| store.read(&self.session_id))
            });
        if let Some(credential) = credential.filter(|held| held.authorization.is_some()) {
            // The host forgets a client that stops announcing itself, so a failure costs nothing.
            let _ = self
                .cfg
                .dial
                .announce_presence(
                    &self.session_id,
                    &rc_read_headers(&credential),
                    &self.client_id,
                    true,
                )
                .await;
        }
    }

    /// Files one chunk's events and returns the id of the last one a receipt is owed for. A receipt is itself an event of the stream, and answering it would never end.
    fn file(&self, events: Vec<SseParsedEvent>) -> Option<String> {
        let mut last = None;
        for event in events {
            let Some(envelope) = parse_rc_stream_envelope(&event) else {
                continue;
            };
            self.cfg
                .tracker
                .file_stream_event(&self.session_id, &envelope);
            if envelope.get("event_type").and_then(Value::as_str) != Some("mark_read")
                && let Some(id) = envelope.get("event_id").and_then(Value::as_str)
            {
                last = Some(id.to_owned());
            }
            self.cfg.fanout.publish(&RcStreamEvent {
                session: self.session_id.clone(),
                envelope,
            });
        }
        last
    }

    /// Announces the client, holds the stream open and files what it carries until it ends.
    async fn attempt(
        &self,
        headers: &BTreeMap<String, String>,
        cancel: watch::Receiver<bool>,
    ) -> Result<AttemptEnd, String> {
        let cfg = &self.cfg;
        let presence = cfg
            .dial
            .announce_presence(&self.session_id, headers, &self.client_id, false)
            .await?;
        if presence.status == 401 {
            return Ok(AttemptEnd::Unauthorized);
        }
        if !(200..300).contains(&presence.status) {
            return Err(format!(
                "the presence call answered HTTP {}: {}",
                presence.status, presence.body
            ));
        }
        let cursor = cfg
            .tracker
            .highest_sequence_num_of(&self.session_id)
            .or_else(|| {
                cfg.store
                    .as_ref()
                    .and_then(|store| store.read_cursor(&self.session_id))
            });
        let answer = cfg
            .dial
            .open_stream(&self.session_id, headers, cursor, cancel)
            .await?;
        if answer.status == 401 {
            return Ok(AttemptEnd::Unauthorized);
        }
        if !(200..300).contains(&answer.status) {
            return Err(format!(
                "the client read stream answered HTTP {}",
                answer.status
            ));
        }
        self.log(&format!(
            "attached as client {}{}",
            self.client_id,
            cursor.map_or_else(
                || ", reading from the stream's own head".to_owned(),
                |cursor| format!(", resuming after sequence number {cursor}")
            )
        ));
        let Some(mut body) = answer.chunks else {
            return Ok(AttemptEnd::Dropped);
        };
        let mut parser = SseParser::new();
        let mut presence_tick =
            tokio::time::interval(Duration::from_millis(cfg.presence_interval_ms.max(100)));
        presence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        presence_tick.tick().await;
        loop {
            tokio::select! {
                frame = body.frame() => match frame {
                    Some(frame) => {
                        let frame = frame.map_err(|error| error.to_string())?;
                        if let Some(data) = frame.data_ref()
                            && let Some(event_id) = self.file(parser.feed(data))
                        {
                            self.send_receipt(headers, event_id);
                        }
                    }
                    None => return Ok(AttemptEnd::Dropped),
                },
                _ = presence_tick.tick() => {
                    // A pulse that fails is made again at the next one, and the stream says when the session is lost.
                    let _ = cfg
                        .dial
                        .announce_presence(&self.session_id, headers, &self.client_id, false)
                        .await;
                }
            }
        }
    }

    /// Keeps the session attached until the tracker gives it up or its client credential is no longer known. A bearer the host refused twice is not tried again until a fresh one is observed.
    async fn run(&self, cancel: &watch::Receiver<bool>, wake: &Notify) {
        let mut refused: Option<String> = None;
        let mut retried_unauthorized = false;
        let mut backoff = self.cfg.backoff_ms.iter().copied();
        let last_backoff = self.cfg.backoff_ms.last().copied().unwrap_or(0);
        loop {
            let tracked = self
                .cfg
                .tracker
                .list()
                .iter()
                .any(|held| held.get("id").and_then(Value::as_str) == Some(&self.session_id));
            let credential = self.cfg.tracker.credential_of(&self.session_id);
            let Some((credential, bearer)) = credential
                .filter(|_| tracked)
                .and_then(|held| held.authorization.clone().map(|bearer| (held, bearer)))
            else {
                self.log(if tracked {
                    "the attachment ended (the session's client credential is no longer known)"
                } else {
                    "the attachment ended (the tracker gave up on the session)"
                });
                return;
            };
            if refused.as_ref() == Some(&bearer) {
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(last_backoff)) => {}
                    () = wake.notified() => {}
                }
                continue;
            }
            let ended = self
                .attempt(&rc_read_headers(&credential), cancel.clone())
                .await;
            self.persist_cursor();
            match ended {
                Ok(AttemptEnd::Dropped) => {
                    self.log("the stream ended of its own accord, reconnecting");
                    retried_unauthorized = false;
                    backoff = self.cfg.backoff_ms.iter().copied();
                }
                // The session's own client can have refreshed the bearer meanwhile, so one refusal is tried again at once.
                Ok(AttemptEnd::Unauthorized) if !retried_unauthorized => {
                    retried_unauthorized = true;
                }
                Ok(AttemptEnd::Unauthorized) => {
                    self.log("the client read stream refused the observed Authorization bearer past one retry; waiting for a fresh one");
                    refused = Some(bearer);
                    retried_unauthorized = false;
                }
                Err(error) => {
                    self.log(&format!("attachment failed ({error}); backing off"));
                    retried_unauthorized = false;
                    let wait = backoff.next().unwrap_or(last_backoff);
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_millis(wait)) => {}
                        () = wake.notified() => {}
                    }
                }
            }
        }
    }
}

async fn run_session_attachment(
    cfg: Arc<RcStreamHubConfig>,
    hub_inner: Arc<Mutex<HubInner>>,
    session_id: String,
    mut cancel_rx: watch::Receiver<bool>,
    wake_notify: Arc<Notify>,
) {
    let attachment = Attachment {
        cfg,
        session_id,
        client_id: random_uuid_v4(),
        stored_cursor: Mutex::new(None),
        receipts_failing: Arc::new(AtomicBool::new(false)),
    };
    let cancel = cancel_rx.clone();
    let stopped = tokio::select! {
        () = attachment.run(&cancel, &wake_notify) => false,
        _ = cancel_rx.wait_for(|stopped| *stopped) => true,
    };
    attachment.persist_cursor();
    // A stopped attachment was already let go, and another may hold its place.
    if !stopped && let Ok(mut inner) = hub_inner.lock() {
        inner.tasks.remove(&attachment.session_id);
    }
    attachment.clear_presence().await;
}

// ===========================================================================
// 4. Upstream Worker Client
// ===========================================================================

/// HTTP response returned by [`RcUpstreamPorts::request`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcUpstreamHttpResponse {
    pub status: u16,
    pub body: String,
    pub retry_after_seconds: Option<u64>,
}

/// Request parameters passed into [`RcUpstreamPorts::request`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcUpstreamRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
}

/// Low-level HTTP/SSE transport for [`RcUpstreamWorker`] (`RcUpstreamPorts`).
pub trait RcUpstreamPorts: Send + Sync {
    fn request<'a>(
        &'a self,
        req: RcUpstreamRequest,
    ) -> BoxFuture<'a, Result<RcUpstreamHttpResponse, String>>;

    fn open_stream<'a>(
        &'a self,
        path: &'a str,
        headers: &'a BTreeMap<String, String>,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>>;
}

/// Production [`RcUpstreamPorts`] backed by [`PooledHttpClient`] over an exemption-safe [`RcDialTarget`].
#[derive(Clone)]
pub struct RealRcUpstreamPorts {
    target: RcDialTarget,
    client: Arc<PooledHttpClient>,
    timeout: Duration,
}

impl RealRcUpstreamPorts {
    #[must_use]
    pub fn new(target: RcDialTarget, client: Arc<PooledHttpClient>, timeout_ms: u64) -> Self {
        Self {
            target,
            client,
            timeout: Duration::from_millis(timeout_ms.max(1)),
        }
    }

    fn build_request(
        &self,
        method: Method,
        path: &str,
        headers: &BTreeMap<String, String>,
        body: Option<&str>,
    ) -> Result<Request<BoxBody>, String> {
        let mut builder = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                builder = builder.header(name, val);
            }
        }
        builder = builder.header(http::header::HOST, self.target.host_header());
        let body_box = match body {
            Some(s) => {
                builder = builder.header(http::header::CONTENT_LENGTH, s.len().to_string());
                full_body(Bytes::copy_from_slice(s.as_bytes()))
            }
            None => empty_body(),
        };
        builder.body(body_box).map_err(|err| err.to_string())
    }
}

impl RcUpstreamPorts for RealRcUpstreamPorts {
    fn request<'a>(
        &'a self,
        req: RcUpstreamRequest,
    ) -> BoxFuture<'a, Result<RcUpstreamHttpResponse, String>> {
        Box::pin(async move {
            let method = req
                .method
                .parse::<Method>()
                .map_err(|err| format!("invalid method {:?}: {err}", req.method))?;
            let http_req =
                self.build_request(method, &req.path, &req.headers, req.body.as_deref())?;
            let target = self.target.to_http_target();
            let resp = tokio::time::timeout(
                self.timeout,
                self.client
                    .send_with_connect_timeout(&target, http_req, self.timeout),
            )
            .await
            .map_err(|_| "upstream worker request timed out".to_owned())?
            .map_err(|err| err.to_string())?;
            let status = resp.status().as_u16();
            let retry_after_seconds = resp
                .headers()
                .get(http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let bytes = tokio::time::timeout(self.timeout, resp.into_body().collect())
                .await
                .map_err(|_| "upstream worker body read timed out".to_owned())?
                .map_err(|err| err.to_string())?
                .to_bytes();
            Ok(RcUpstreamHttpResponse {
                status,
                body: String::from_utf8_lossy(&bytes).into_owned(),
                retry_after_seconds,
            })
        })
    }

    fn open_stream<'a>(
        &'a self,
        path: &'a str,
        headers: &'a BTreeMap<String, String>,
        mut cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>> {
        Box::pin(async move {
            let http_req = self.build_request(Method::GET, path, headers, None)?;
            let target = self.target.to_http_target();
            let fut = self
                .client
                .send_with_connect_timeout(&target, http_req, self.timeout);
            let resp = tokio::select! {
                r = fut => r.map_err(|err| err.to_string())?,
                _ = cancel.changed() => return Err("worker stream cancelled".to_owned()),
            };
            let status = resp.status().as_u16();
            if !(200..300).contains(&status) {
                let _ =
                    tokio::time::timeout(Duration::from_secs(2), resp.into_body().collect()).await;
                return Ok(RcOpenStreamAnswer {
                    status,
                    chunks: None,
                });
            }
            Ok(RcOpenStreamAnswer {
                status,
                chunks: Some(resp.into_body()),
            })
        })
    }
}

/// Worker bridge grant minted by `POST /v1/code/sessions/{id}/bridge`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcWorkerBridge {
    pub worker_jwt: String,
    pub worker_epoch: u64,
    pub expires_in_seconds: u64,
}

/// Decoded `client_event` received by a worker reading `/worker/events/stream`.
#[derive(Clone, Debug, PartialEq)]
pub struct RcWorkerClientEvent {
    pub event_id: String,
    pub sequence_num: u64,
    pub event_type: String,
    pub payload: Value,
}

/// Error categories returned by [`RcUpstreamWorker`] matching `RcUpstream{Ended,Refused,Throttled,Malformed}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RcUpstreamErrorKind {
    SessionEnded,
    AuthRefused,
    Throttled,
    Malformed,
    Other,
}

/// Structured failure returned by [`RcUpstreamWorker`] operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcUpstreamError {
    pub kind: RcUpstreamErrorKind,
    pub status: Option<u16>,
    pub retry_after_seconds: Option<u64>,
    pub message: String,
}

impl std::fmt::Display for RcUpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RcUpstreamError {}

impl RcUpstreamError {
    /// What a refused call means to a relay. Only a conflict says the session is over, and only an unauthorised answer that the bridge has to be made again: any other refusal can pass, so the relay tries again.
    fn from_status(resp: &RcUpstreamHttpResponse, action: &str) -> Self {
        let status = resp.status;
        let (kind, message) = match status {
            401 | 409 => (
                if status == 409 {
                    RcUpstreamErrorKind::SessionEnded
                } else {
                    RcUpstreamErrorKind::AuthRefused
                },
                format!("the upstream refused the Remote Control worker call with {status}"),
            ),
            429 => (
                RcUpstreamErrorKind::Throttled,
                format!("the upstream throttled the Remote Control worker call with {status}"),
            ),
            _ => (
                RcUpstreamErrorKind::Other,
                format!("the upstream answered {status} to {action}"),
            ),
        };
        Self {
            kind,
            status: Some(status),
            retry_after_seconds: resp.retry_after_seconds,
            message,
        }
    }

    fn malformed(msg: impl Into<String>) -> Self {
        Self {
            kind: RcUpstreamErrorKind::Malformed,
            status: None,
            retry_after_seconds: None,
            message: msg.into(),
        }
    }

    fn transport(action: &str, err: String) -> Self {
        Self {
            kind: RcUpstreamErrorKind::Other,
            status: None,
            retry_after_seconds: None,
            message: format!("{action} failed: {err}"),
        }
    }
}

/// Typed upstream worker client for CCR v2 sessions.
pub struct RcUpstreamWorker {
    ports: Arc<dyn RcUpstreamPorts>,
    login_headers: BTreeMap<String, String>,
    client_headers: BTreeMap<String, String>,
}

impl RcUpstreamWorker {
    #[must_use]
    pub fn new(
        ports: Arc<dyn RcUpstreamPorts>,
        login_headers: BTreeMap<String, String>,
        client_headers: BTreeMap<String, String>,
    ) -> Self {
        Self {
            ports,
            login_headers,
            client_headers,
        }
    }

    fn worker_headers(&self, bridge: &RcWorkerBridge) -> BTreeMap<String, String> {
        let mut h = self.client_headers.clone();
        h.insert(
            "authorization".to_owned(),
            format!("Bearer {}", bridge.worker_jwt),
        );
        h.insert("content-type".to_owned(), "application/json".to_owned());
        h
    }

    fn login_json_headers(&self) -> BTreeMap<String, String> {
        let mut h = self.login_headers.clone();
        h.insert("content-type".to_owned(), "application/json".to_owned());
        h
    }

    /// Creates a new CCR v2 code session under login credentials (`POST /v1/code/sessions`).
    pub async fn create(&self, title: &str) -> Result<String, RcUpstreamError> {
        let body = serde_json::to_string(&json!({
            "title": title,
            "tags": ["remote-control-repl"],
            "bridge": {},
            "config": {},
        }))
        .map_err(|e| RcUpstreamError::malformed(e.to_string()))?;
        let resp = self
            .ports
            .request(RcUpstreamRequest {
                method: "POST".to_owned(),
                path: "/v1/code/sessions".to_owned(),
                headers: self.login_json_headers(),
                body: Some(body),
            })
            .await
            .map_err(|e| RcUpstreamError::transport("creating a session", e))?;
        if !(200..300).contains(&resp.status) {
            return Err(RcUpstreamError::from_status(&resp, "creating a session"));
        }
        let parsed: Value = serde_json::from_str(&resp.body).map_err(|_| {
            RcUpstreamError::malformed(
                "the upstream answered a session create without a session id",
            )
        })?;
        parsed
            .get("session")
            .and_then(|s| s.get("id"))
            .and_then(Value::as_str)
            .or_else(|| parsed.get("id").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                RcUpstreamError::malformed(
                    "the upstream answered a session create without a session id",
                )
            })
    }

    /// Bridges into `session_id` to mint a worker JWT (`POST /v1/code/sessions/{id}/bridge`).
    pub async fn bridge(&self, session_id: &str) -> Result<RcWorkerBridge, RcUpstreamError> {
        let path = format!(
            "/v1/code/sessions/{}/bridge",
            url_encode_segment(session_id)
        );
        let resp = self
            .ports
            .request(RcUpstreamRequest {
                method: "POST".to_owned(),
                path,
                headers: self.login_json_headers(),
                body: Some("{}".to_owned()),
            })
            .await
            .map_err(|e| RcUpstreamError::transport("bridging a session", e))?;
        if !(200..300).contains(&resp.status) {
            return Err(RcUpstreamError::from_status(&resp, "bridging a session"));
        }
        let parsed: Value = serde_json::from_str(&resp.body).map_err(|_| {
            RcUpstreamError::malformed(
                "the upstream answered a bridge without a worker JWT, epoch and expiry",
            )
        })?;
        let worker_jwt = parsed
            .get("worker_jwt")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RcUpstreamError::malformed(
                    "the upstream answered a bridge without a worker JWT, epoch and expiry",
                )
            })?
            .to_owned();
        let worker_epoch = match parsed.get("worker_epoch") {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                s.parse::<u64>().ok()
            }
            _ => None,
        }
        .ok_or_else(|| {
            RcUpstreamError::malformed(
                "the upstream answered a bridge without a worker JWT, epoch and expiry",
            )
        })?;
        let expires_in_seconds = parsed
            .get("expires_in")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                RcUpstreamError::malformed(
                    "the upstream answered a bridge without a worker JWT, epoch and expiry",
                )
            })?;
        Ok(RcWorkerBridge {
            worker_jwt,
            worker_epoch,
            expires_in_seconds,
        })
    }

    /// Registers or updates worker status (`PUT /v1/code/sessions/{id}/worker`).
    pub async fn put_worker(
        &self,
        session_id: &str,
        bridge: &RcWorkerBridge,
        mut fields: Map<String, Value>,
    ) -> Result<(), RcUpstreamError> {
        fields.insert("worker_epoch".to_owned(), Value::from(bridge.worker_epoch));
        let body = serde_json::to_string(&Value::Object(fields))
            .map_err(|e| RcUpstreamError::malformed(e.to_string()))?;
        let path = format!(
            "/v1/code/sessions/{}/worker",
            url_encode_segment(session_id)
        );
        let resp = self
            .ports
            .request(RcUpstreamRequest {
                method: "PUT".to_owned(),
                path,
                headers: self.worker_headers(bridge),
                body: Some(body),
            })
            .await
            .map_err(|e| RcUpstreamError::transport("reporting worker state", e))?;
        if !(200..300).contains(&resp.status) {
            return Err(RcUpstreamError::from_status(
                &resp,
                "reporting worker state",
            ));
        }
        Ok(())
    }

    /// Posts worker output events (`POST /v1/code/sessions/{id}/worker/events`).
    pub async fn post_events(
        &self,
        session_id: &str,
        bridge: &RcWorkerBridge,
        events: Vec<Value>,
    ) -> Result<(), RcUpstreamError> {
        let body = serde_json::to_string(&json!({
            "events": events,
            "worker_epoch": bridge.worker_epoch,
        }))
        .map_err(|e| RcUpstreamError::malformed(e.to_string()))?;
        let path = format!(
            "/v1/code/sessions/{}/worker/events",
            url_encode_segment(session_id)
        );
        let resp = self
            .ports
            .request(RcUpstreamRequest {
                method: "POST".to_owned(),
                path,
                headers: self.worker_headers(bridge),
                body: Some(body),
            })
            .await
            .map_err(|e| RcUpstreamError::transport("posting worker events", e))?;
        if !(200..300).contains(&resp.status) {
            return Err(RcUpstreamError::from_status(&resp, "posting worker events"));
        }
        Ok(())
    }

    /// Acknowledges event delivery (`POST /v1/code/sessions/{id}/worker/events/delivery`).
    pub async fn post_delivery(
        &self,
        session_id: &str,
        bridge: &RcWorkerBridge,
        event_ids: &[String],
    ) -> Result<(), RcUpstreamError> {
        let updates: Vec<Value> = event_ids
            .iter()
            .map(|id| json!({ "event_id": id, "status": "received" }))
            .collect();
        let body = serde_json::to_string(&json!({
            "worker_epoch": bridge.worker_epoch,
            "updates": updates,
        }))
        .map_err(|e| RcUpstreamError::malformed(e.to_string()))?;
        let path = format!(
            "/v1/code/sessions/{}/worker/events/delivery",
            url_encode_segment(session_id)
        );
        let resp = self
            .ports
            .request(RcUpstreamRequest {
                method: "POST".to_owned(),
                path,
                headers: self.worker_headers(bridge),
                body: Some(body),
            })
            .await
            .map_err(|e| RcUpstreamError::transport("acknowledging delivery", e))?;
        if !(200..300).contains(&resp.status) {
            return Err(RcUpstreamError::from_status(
                &resp,
                "acknowledging delivery",
            ));
        }
        Ok(())
    }

    /// Sends one worker heartbeat (`POST /v1/code/sessions/{id}/worker/heartbeat`), returning the
    /// server's requested heartbeat interval in seconds.
    pub async fn heartbeat(
        &self,
        session_id: &str,
        bridge: &RcWorkerBridge,
        idle_seconds: f64,
        interval_seconds: u64,
    ) -> Result<u64, RcUpstreamError> {
        let body = serde_json::to_string(&json!({
            "session_id": session_id,
            "worker_epoch": bridge.worker_epoch,
            "idle_seconds": idle_seconds,
            "current_interval_seconds": interval_seconds,
            "supports_heartbeat_probe": true,
        }))
        .map_err(|e| RcUpstreamError::malformed(e.to_string()))?;
        let path = format!(
            "/v1/code/sessions/{}/worker/heartbeat",
            url_encode_segment(session_id)
        );
        let resp = self
            .ports
            .request(RcUpstreamRequest {
                method: "POST".to_owned(),
                path,
                headers: self.worker_headers(bridge),
                body: Some(body),
            })
            .await
            .map_err(|e| RcUpstreamError::transport("a heartbeat", e))?;
        if !(200..300).contains(&resp.status) {
            return Err(RcUpstreamError::from_status(&resp, "a heartbeat"));
        }
        serde_json::from_str::<Value>(&resp.body)
            .ok()
            .and_then(|v| v.get("heartbeat_interval_seconds").and_then(Value::as_u64))
            .ok_or_else(|| {
                RcUpstreamError::malformed(
                    "the upstream answered a heartbeat without the next interval",
                )
            })
    }

    /// Sets session title under login credentials (`PUT /v1/code/sessions/{id}`).
    pub async fn retitle(&self, session_id: &str, title: &str) -> Result<(), RcUpstreamError> {
        let body = serde_json::to_string(&json!({ "title": title }))
            .map_err(|e| RcUpstreamError::malformed(e.to_string()))?;
        let path = format!("/v1/code/sessions/{}", url_encode_segment(session_id));
        let resp = self
            .ports
            .request(RcUpstreamRequest {
                method: "PUT".to_owned(),
                path,
                headers: self.login_json_headers(),
                body: Some(body),
            })
            .await
            .map_err(|e| RcUpstreamError::transport("retitling a session", e))?;
        if !(200..300).contains(&resp.status) {
            return Err(RcUpstreamError::from_status(&resp, "retitling a session"));
        }
        Ok(())
    }

    /// Archives a session under login credentials (`POST /v1/code/sessions/{id}/archive`).
    pub async fn archive(&self, session_id: &str) -> Result<(), RcUpstreamError> {
        let path = format!(
            "/v1/code/sessions/{}/archive",
            url_encode_segment(session_id)
        );
        let resp = self
            .ports
            .request(RcUpstreamRequest {
                method: "POST".to_owned(),
                path,
                headers: self.login_json_headers(),
                body: Some("{}".to_owned()),
            })
            .await
            .map_err(|e| RcUpstreamError::transport("archiving a session", e))?;
        if !(200..300).contains(&resp.status) {
            return Err(RcUpstreamError::from_status(&resp, "archiving a session"));
        }
        Ok(())
    }

    /// Streams `client_event` SSE frames from `GET /v1/code/sessions/{id}/worker/events/stream`.
    pub async fn read_client_events(
        &self,
        session_id: &str,
        bridge: &RcWorkerBridge,
        after_sequence_num: Option<u64>,
        mut on_event: impl FnMut(RcWorkerClientEvent),
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(), RcUpstreamError> {
        let mut headers = self.worker_headers(bridge);
        headers.insert("accept".to_owned(), "text/event-stream".to_owned());
        let path = match after_sequence_num {
            Some(seq) => {
                headers.insert("last-event-id".to_owned(), seq.to_string());
                format!(
                    "/v1/code/sessions/{}/worker/events/stream?from_sequence_num={seq}",
                    url_encode_segment(session_id)
                )
            }
            None => format!(
                "/v1/code/sessions/{}/worker/events/stream",
                url_encode_segment(session_id)
            ),
        };
        let open = self
            .ports
            .open_stream(&path, &headers, cancel.clone())
            .await
            .map_err(|e| RcUpstreamError::transport("opening the worker stream", e))?;
        if !(200..300).contains(&open.status) {
            return Err(RcUpstreamError::from_status(
                &RcUpstreamHttpResponse {
                    status: open.status,
                    body: String::new(),
                    retry_after_seconds: None,
                },
                "opening the worker stream",
            ));
        }
        let Some(mut body) = open.chunks else {
            return Ok(());
        };
        let mut parser = SseParser::new();
        loop {
            tokio::select! {
                frame_opt = body.frame() => {
                    match frame_opt {
                        Some(Ok(frame)) => {
                            if let Some(data) = frame.data_ref() {
                                for sse_ev in parser.feed(data) {
                                    if let Some(client_ev) = parse_worker_client_event(&sse_ev) {
                                        on_event(client_ev);
                                    }
                                }
                            }
                        }
                        Some(Err(err)) => {
                            return Err(RcUpstreamError::transport("reading worker stream", err.to_string()));
                        }
                        None => break,
                    }
                }
                _ = cancel.changed() => break,
            }
        }
        Ok(())
    }
}

fn parse_worker_client_event(ev: &SseParsedEvent) -> Option<RcWorkerClientEvent> {
    if ev.event.as_deref() != Some("client_event") {
        return None;
    }
    let parsed: Value = serde_json::from_str(&ev.data).ok()?;
    let obj = parsed.as_object()?;
    let sequence_num = match obj.get("sequence_num")? {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u64>().ok()?
        }
        _ => return None,
    };
    let event_type = obj
        .get("event_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let event_id = obj.get("event_id").and_then(Value::as_str)?.to_owned();
    let payload = obj
        .get("payload")
        .filter(|payload| payload.is_object())?
        .clone();
    Some(RcWorkerClientEvent {
        event_id,
        sequence_num,
        event_type,
        payload,
    })
}

/// Helper converting in-memory SSE text chunks into a [`BoxBody`] for stream tests.
#[must_use]
pub fn sse_chunks_body(chunks: Vec<&str>) -> BoxBody {
    let (tx, rx) = mpsc::channel(chunks.len().max(1));
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let owned: Vec<Bytes> = chunks
            .into_iter()
            .map(|c| Bytes::copy_from_slice(c.as_bytes()))
            .collect();
        handle.spawn(async move {
            for c in owned {
                if tx.send(Ok(c)).await.is_err() {
                    break;
                }
            }
        });
    }
    agent_shim_net::http_client::channel_body(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rc_sessions::{ObservedRcExchangeInput, RcTrackerConfig};
    use crate::state::RealDoorFs;
    use std::io;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("agent-shim-rc-stream-{}-{n}", std::process::id()));
            let _ = std::fs::create_dir_all(&p);
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sse_parser_handles_bom_split_crlf_utf8_comments_and_last_id() {
        let mut parser = SseParser::new();
        // Leading UTF-8 BOM + emoji split across two feeds + \r/\n split + comment + string seq.
        let frame = "\u{FEFF}:keepalive\r\nevent: client_event\r\nid: 9\rdata: {\"event_type\":\"user\",\"sequence_num\":\"9\",\"source\":\"client\",\"text\":\"\u{1F600}\"}\r\n\r\n";
        let bytes = frame.as_bytes();
        // Cut right inside the 4-byte UTF-8 emoji sequence.
        let cut = bytes.len() - 7;
        let e1 = parser.feed(&bytes[..cut]);
        assert!(e1.is_empty());
        let e2 = parser.feed(&bytes[cut..]);
        assert_eq!(e2.len(), 1);
        assert_eq!(e2[0].event.as_deref(), Some("client_event"));
        assert_eq!(e2[0].id.as_deref(), Some("9"));
        let env = parse_rc_stream_envelope(&e2[0]).expect("valid envelope");
        assert_eq!(env["sequence_num"], json!(9));
        assert_eq!(env["text"], json!("\u{1F600}"));
    }

    #[tokio::test]
    async fn stream_hub_skips_mark_read_loop_wakes_on_401_and_persists_cursor_on_detach() {
        let tmp = TempDir::new();
        let store = Arc::new(crate::rc_sessions::FsRcCredentialStore::new(
            Arc::new(RealDoorFs),
            tmp.0.clone(),
        ));
        let tracker = RcSessionTracker::new(RcTrackerConfig {
            store: Some(Arc::clone(&store) as Arc<dyn RcCredentialStore>),
            ..RcTrackerConfig::default()
        });
        let sid = "cse_00000000-0000-4000-8000-000000000010";
        let obs = tracker
            .observe_exchange(&ObservedRcExchangeInput {
                method: "POST".to_owned(),
                url: "/v1/code/sessions".to_owned(),
                headers: BTreeMap::from([(
                    "authorization".to_owned(),
                    "Bearer sk-ant-oat-old".to_owned(),
                )]),
                identity: None,
            })
            .unwrap();
        obs.on_response(200, &BTreeMap::new());
        obs.on_body_chunk(json!({"session": {"id": sid}}).to_string().as_bytes());
        obs.on_end();

        struct ScriptedStreamDial {
            presence_clears: Mutex<Vec<bool>>,
            mark_reads: Mutex<Vec<Option<String>>>,
            stream_attempts: AtomicUsize,
            tx_hold: Mutex<Option<mpsc::Sender<Result<Bytes, io::Error>>>>,
        }
        impl RcStreamDial for ScriptedStreamDial {
            fn announce_presence<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
                _cid: &'a str,
                clear: bool,
            ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
                Box::pin(async move {
                    self.presence_clears.lock().unwrap().push(clear);
                    Ok(RcDialAnswer {
                        status: 200,
                        body: "{}".to_owned(),
                    })
                })
            }
            fn mark_read<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
                event_id: Option<&'a str>,
            ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
                Box::pin(async move {
                    self.mark_reads
                        .lock()
                        .unwrap()
                        .push(event_id.map(str::to_owned));
                    Ok(RcDialAnswer {
                        status: 200,
                        body: "{}".to_owned(),
                    })
                })
            }
            fn open_stream<'a>(
                &'a self,
                _s: &'a str,
                _h: &'a BTreeMap<String, String>,
                _from: Option<u64>,
                _cancel: watch::Receiver<bool>,
            ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>> {
                Box::pin(async move {
                    let n = self.stream_attempts.fetch_add(1, Ordering::Relaxed);
                    if n == 0 {
                        return Ok(RcOpenStreamAnswer {
                            status: 401,
                            chunks: None,
                        });
                    }
                    let (tx, rx) = mpsc::channel(8);
                    let ev_mark_read = "event: client_event\nid: 10\ndata: {\"event_id\":\"e10\",\"event_type\":\"mark_read\",\"sequence_num\":10,\"source\":\"client\"}\n\n";
                    let ev_msg = "event: client_event\nid: 11\ndata: {\"event_id\":\"e11\",\"event_type\":\"user\",\"sequence_num\":11,\"source\":\"client\",\"payload\":{\"type\":\"user\"}}\n\n";
                    let _ = tx.send(Ok(Bytes::from(ev_mark_read))).await;
                    let _ = tx.send(Ok(Bytes::from(ev_msg))).await;
                    *self.tx_hold.lock().unwrap() = Some(tx);
                    Ok(RcOpenStreamAnswer {
                        status: 200,
                        chunks: Some(agent_shim_net::http_client::channel_body(rx)),
                    })
                })
            }
        }

        let dial = Arc::new(ScriptedStreamDial {
            presence_clears: Mutex::new(Vec::new()),
            mark_reads: Mutex::new(Vec::new()),
            stream_attempts: AtomicUsize::new(0),
            tx_hold: Mutex::new(None),
        });
        let fanout = RcEventFanout::new();
        let received = Arc::new(Mutex::new(Vec::new()));
        let rec_cb = Arc::clone(&received);
        let _guard = fanout.subscribe(Some(sid), move |ev| {
            rec_cb.lock().unwrap().push(ev.clone());
        });

        let hub = RcStreamHub::new(RcStreamHubConfig {
            dial: Arc::clone(&dial) as Arc<dyn RcStreamDial>,
            fanout,
            tracker: Arc::clone(&tracker),
            store: Some(Arc::clone(&store) as Arc<dyn RcCredentialStore>),
            backoff_ms: vec![10_000],
            presence_interval_ms: 60_000,
            log: Arc::new(|_| {}),
        });
        hub.attach(sid);
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Refresh OAuth bearer while task is sleeping in 401 backoff -> immediate wake.
        let obs2 = tracker
            .observe_exchange(&ObservedRcExchangeInput {
                method: "POST".to_owned(),
                url: format!("/v1/code/sessions/{sid}/events"),
                headers: BTreeMap::from([(
                    "authorization".to_owned(),
                    concat!("Bearer sk-", "ant-oat-fresh").to_owned(),
                )]),
                identity: None,
            })
            .unwrap();
        obs2.on_response(200, &BTreeMap::new());
        obs2.on_end();
        hub.notify_oauth_refreshed(sid);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(received.lock().unwrap().len(), 2);
        // Only "e11" triggered mark_read ("e10" was event_type="mark_read" and skipped!).
        assert_eq!(
            *dial.mark_reads.lock().unwrap(),
            vec![Some("e11".to_owned())]
        );

        hub.detach(sid);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(store.read_cursor(sid), Some(11));
        assert!(dial.presence_clears.lock().unwrap().contains(&true));
    }

    #[tokio::test]
    async fn upstream_worker_maps_429_409_401_malformed_and_streams_events() {
        struct FakePorts {
            requests: Mutex<Vec<RcUpstreamRequest>>,
        }
        impl RcUpstreamPorts for FakePorts {
            fn request<'a>(
                &'a self,
                req: RcUpstreamRequest,
            ) -> BoxFuture<'a, Result<RcUpstreamHttpResponse, String>> {
                Box::pin(async move {
                    self.requests.lock().unwrap().push(req.clone());
                    match (req.method.as_str(), req.path.as_str()) {
                        ("POST", "/v1/code/sessions/cse_1/bridge") => Ok(RcUpstreamHttpResponse {
                            status: 429,
                            body: String::new(),
                            retry_after_seconds: Some(12),
                        }),
                        ("POST", "/v1/code/sessions/cse_1/worker/events") => {
                            Ok(RcUpstreamHttpResponse {
                                status: 409,
                                body: "{}".to_owned(),
                                retry_after_seconds: None,
                            })
                        }
                        ("POST", "/v1/code/sessions/cse_1/worker/events/delivery") => {
                            Ok(RcUpstreamHttpResponse {
                                status: 401,
                                body: "{}".to_owned(),
                                retry_after_seconds: None,
                            })
                        }
                        _ => Ok(RcUpstreamHttpResponse {
                            status: 200,
                            body: r#"{"heartbeat_interval_seconds":20}"#.to_owned(),
                            retry_after_seconds: None,
                        }),
                    }
                })
            }
            fn open_stream<'a>(
                &'a self,
                _p: &'a str,
                _h: &'a BTreeMap<String, String>,
                _c: watch::Receiver<bool>,
            ) -> BoxFuture<'a, Result<RcOpenStreamAnswer, String>> {
                Box::pin(async move {
                    let frame = "event: client_event\nid: 7\ndata: {\"event_id\":\"e7\",\"sequence_num\":7,\"event_type\":\"user\",\"source\":\"client\",\"payload\":{\"type\":\"user\"}}\n\n";
                    Ok(RcOpenStreamAnswer {
                        status: 200,
                        chunks: Some(sse_chunks_body(vec![
                            ":keepalive\n\n",
                            &frame[..20],
                            &frame[20..],
                        ])),
                    })
                })
            }
        }

        let ports = Arc::new(FakePorts {
            requests: Mutex::new(Vec::new()),
        });
        let worker = RcUpstreamWorker::new(
            ports,
            BTreeMap::from([("authorization".to_owned(), "Bearer login".to_owned())]),
            BTreeMap::new(),
        );
        let bridge_err = worker.bridge("cse_1").await.unwrap_err();
        assert_eq!(bridge_err.kind, RcUpstreamErrorKind::Throttled);
        assert_eq!(bridge_err.retry_after_seconds, Some(12));

        let dummy_bridge = RcWorkerBridge {
            worker_jwt: "jwt-1".to_owned(),
            worker_epoch: 4,
            expires_in_seconds: 3600,
        };
        assert_eq!(
            worker
                .post_events("cse_1", &dummy_bridge, vec![])
                .await
                .unwrap_err()
                .kind,
            RcUpstreamErrorKind::SessionEnded
        );
        assert_eq!(
            worker
                .post_delivery("cse_1", &dummy_bridge, &["e1".to_owned()])
                .await
                .unwrap_err()
                .kind,
            RcUpstreamErrorKind::AuthRefused
        );

        let mut events = Vec::new();
        let (_tx, rx) = watch::channel(false);
        worker
            .read_client_events("cse_1", &dummy_bridge, Some(6), |ev| events.push(ev), rx)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].sequence_num, 7);
        assert_eq!(events[0].event_id, "e7");
    }
}
