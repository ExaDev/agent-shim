//! Remote Control client-half write payloads, target routing, validation, and
//! upstream delivery matching `src/frontdoor/rcWrites.ts` and `src/frontdoor/connectEffects.ts`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_net::connect::CONNECT_INTERCEPT_HOST;
use agent_shim_net::http_client::{HttpTarget, PooledHttpClient};
use agent_shim_net::http_server::random_uuid_v4;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use serde_json::{Map, Value, json};

use crate::control_api::{
    RcAnswerDecision, RcFailure, RcLifecycleResult, RcReadFileOptions, RcTitleResult,
    RcWriteResult, rc_session_not_observed_message,
};
use crate::rc_questions::{
    RcPendingQuestion, parse_rc_question_choices, resolve_rc_question_answers,
};

/// Default request timeout for client-half Remote Control API writes and reads.
pub const DEFAULT_RC_UPSTREAM_TIMEOUT_MS: u64 = 15_000;
/// Operator note explaining how Claude Code treats messages injected by the frontdoor.
pub const RC_SEND_DELIVERY_NOTE: &str = "Claude Code reads it as a message from another session, not as a person typing in an attached client, because the service stamps it with the session's own client platform. Whether it reaches the model is the receiving session's crossSessionInbound setting: with none set, a session that bypasses permission prompts holds it for approval, since the write cannot attest a permission mode.";
/// SDK-accepted permission modes for `control_request.subtype = "set_permission_mode"`.
pub const RC_PERMISSION_MODES: [&str; 6] = [
    "default",
    "acceptEdits",
    "bypassPermissions",
    "plan",
    "dontAsk",
    "auto",
];
/// SDK-accepted `get_context_usage.detail` values.
pub const RC_CONTEXT_USAGE_DETAILS: [&str; 2] = ["summary", "full"];
/// SDK-accepted `read_file.encoding` values (`"utf-8"` / `"base64"`).
pub const RC_READ_FILE_ENCODINGS: [&str; 2] = ["utf-8", "base64"];

const DEFAULT_HTTPS_PORT: u16 = 443;
const RC_CONNECTION_DISCONNECTED: &str = "disconnected";
const RC_STATUS_ARCHIVED: &str = "archived";

/// Boxed future helper matching control-plane async traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Network target for Remote Control client/stream/worker HTTP dials (`RcDialTarget` in
/// `src/frontdoor/connectEffects.ts`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcDialTarget {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub servername: Option<String>,
    pub ca: Vec<String>,
    pub reject_unauthorized: bool,
}

impl RcDialTarget {
    /// Production Anthropic API endpoint (`api.anthropic.com:443` over TLS).
    #[must_use]
    pub fn default_anthropic() -> Self {
        Self {
            host: CONNECT_INTERCEPT_HOST.to_owned(),
            port: DEFAULT_HTTPS_PORT,
            tls: true,
            servername: None,
            ca: Vec::new(),
            reject_unauthorized: true,
        }
    }

    /// Plain HTTP or HTTPS loopback target helper for tests and local stand-ins.
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16, tls: bool) -> Self {
        Self {
            host: host.into(),
            port,
            tls,
            servername: None,
            ca: Vec::new(),
            reject_unauthorized: true,
        }
    }

    /// HTTP `Host` header / TLS SNI name presented to the target.
    #[must_use]
    pub fn host_header(&self) -> &str {
        self.servername.as_deref().unwrap_or(&self.host)
    }

    /// Converts into [`HttpTarget`] for [`PooledHttpClient`].
    #[must_use]
    pub fn to_http_target(&self) -> HttpTarget {
        let mut target = if self.tls {
            HttpTarget::https(self.host.clone(), self.port)
        } else {
            HttpTarget::http(self.host.clone(), self.port)
        };
        target.servername = Some(self.host_header().to_owned());
        target.extra_ca_pems = self.ca.clone();
        target.reject_unauthorized = self.reject_unauthorized;
        target
    }
}

impl Default for RcDialTarget {
    fn default() -> Self {
        Self::default_anthropic()
    }
}

/// Lifecycle action on `/v1/code/sessions/{id}/{action}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RcSessionLifecycleAction {
    Archive,
    Unarchive,
}

impl RcSessionLifecycleAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Unarchive => "unarchive",
        }
    }
}

/// Raw HTTP answer returned by [`RcEventDial`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcDialAnswer {
    pub status: u16,
    pub body: String,
}

/// Observed session client-half credentials extracted by `RcSessionTracker` and optionally
/// persisted by `RcCredentialStore`.
///
/// Worker JWTs are tracked separately inside `RcSessionTracker` and never stored here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcObservedCredential {
    pub authorization: Option<String>,
    pub anthropic_version: Option<String>,
    pub anthropic_client_platform: Option<String>,
}

/// Metadata for an unanswered pending `control_request` inspected during `answer`.
#[derive(Clone, Debug, PartialEq)]
pub struct RcPendingAnswerMeta {
    pub request_id: String,
    pub summary: String,
    pub kind: String,
    pub tool_input: Option<Value>,
    pub is_question: bool,
    pub questions: Vec<RcPendingQuestion>,
    pub unanswerable: Option<String>,
    pub oversized: bool,
}

/// Scoped RAII guard releasing an in-flight answer claim when [`answer_rc_control_request`] settles.
pub struct RcPendingClaimToken {
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl RcPendingClaimToken {
    #[must_use]
    pub fn new(release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            release: Some(Box::new(release)),
        }
    }
}

impl Drop for RcPendingClaimToken {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// Tracker/state operations consumed by client-half Remote Control writes.
pub trait RcWriteStatePort: Send + Sync {
    fn credential_of(&self, session_id: &str) -> Option<RcObservedCredential>;
    fn note_sequence_nums(&self, session_id: &str, sequence_nums: &[f64]);
    fn pending_meta_of(&self, session_id: &str, request_id: &str) -> Option<RcPendingAnswerMeta>;
    fn claim_pending(&self, session_id: &str, request_id: &str) -> Option<RcPendingClaimToken>;
    fn complete_pending(&self, session_id: &str, request_id: &str) -> bool;
}

/// Outbound HTTP dial abstraction used by all client-half RC write & read operations
/// (`RcEventDial` in `src/frontdoor/rcWrites.ts`).
pub trait RcEventDial: Send + Sync {
    fn write_events<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>>;

    fn write_teleport_events<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>>;

    fn read_session<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>>;

    fn post_session_lifecycle<'a>(
        &'a self,
        session_id: &'a str,
        action: RcSessionLifecycleAction,
        headers: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>>;

    fn put_session_title<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>>;
}

type TargetResolver = Arc<dyn Fn() -> Option<RcDialTarget> + Send + Sync>;
type EventDialFactory = Arc<dyn Fn(RcDialTarget) -> Arc<dyn RcEventDial> + Send + Sync>;
type CachedEventDial = Option<(RcDialTarget, Arc<dyn RcEventDial>)>;

/// Late-binding [`RcEventDial`] wrapper resolving [`RcDialTarget`] at call time and caching the
/// built dial for identical targets (`lateRcEventDial` in `src/frontdoor/connectEffects.ts`).
#[derive(Clone)]
pub struct LateRcEventDial {
    resolve: TargetResolver,
    make_dial: EventDialFactory,
    cached: Arc<Mutex<CachedEventDial>>,
}

impl LateRcEventDial {
    #[must_use]
    pub fn new(resolve: TargetResolver, make_dial: EventDialFactory) -> Self {
        Self {
            resolve,
            make_dial,
            cached: Arc::new(Mutex::new(None)),
        }
    }

    fn dial_for(&self) -> Arc<dyn RcEventDial> {
        let target = (self.resolve)().unwrap_or_else(RcDialTarget::default_anthropic);
        let mut guard = self.cached.lock().expect("late rc event dial lock");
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

impl RcEventDial for LateRcEventDial {
    fn write_events<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        let dial = self.dial_for();
        Box::pin(async move { dial.write_events(session_id, headers, body).await })
    }

    fn write_teleport_events<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        let dial = self.dial_for();
        Box::pin(async move { dial.write_teleport_events(session_id, headers, body).await })
    }

    fn read_session<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        let dial = self.dial_for();
        Box::pin(async move { dial.read_session(session_id, headers).await })
    }

    fn post_session_lifecycle<'a>(
        &'a self,
        session_id: &'a str,
        action: RcSessionLifecycleAction,
        headers: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        let dial = self.dial_for();
        Box::pin(async move {
            dial.post_session_lifecycle(session_id, action, headers)
                .await
        })
    }

    fn put_session_title<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        let dial = self.dial_for();
        Box::pin(async move { dial.put_session_title(session_id, headers, body).await })
    }
}

/// Real HTTP/HTTPS dialer backed by [`PooledHttpClient`].
#[derive(Clone)]
pub struct RealRcEventDial {
    target: RcDialTarget,
    client: Arc<PooledHttpClient>,
    timeout: Duration,
}

impl RealRcEventDial {
    #[must_use]
    pub fn new(target: RcDialTarget, client: Arc<PooledHttpClient>, timeout_ms: u64) -> Self {
        Self {
            target,
            client,
            timeout: Duration::from_millis(timeout_ms.max(1)),
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &BTreeMap<String, String>,
        body: Option<&str>,
    ) -> Result<RcDialAnswer, String> {
        let mut hdrs = HeaderMap::new();
        for (k, v) in headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                hdrs.insert(name, val);
            }
        }
        if let Ok(host_val) = HeaderValue::from_str(self.target.host_header()) {
            hdrs.insert(http::header::HOST, host_val);
        }
        let body_bytes = match body {
            Some(s) => Bytes::copy_from_slice(s.as_bytes()),
            None => Bytes::new(),
        };
        let http_target = self.target.to_http_target();
        let fut = self
            .client
            .send_bytes(&http_target, method, path, hdrs, body_bytes);
        let res = tokio::time::timeout(self.timeout, fut)
            .await
            .map_err(|_| format!("request timed out after {}ms", self.timeout.as_millis()))?
            .map_err(|err| err.to_string())?;
        Ok(RcDialAnswer {
            status: res.0.as_u16(),
            body: String::from_utf8_lossy(&res.2).into_owned(),
        })
    }
}

impl RcEventDial for RealRcEventDial {
    fn write_events<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let path = format!(
                "/v1/code/sessions/{}/events",
                url_encode_segment(session_id)
            );
            self.send(Method::POST, &path, headers, Some(body)).await
        })
    }

    fn write_teleport_events<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let path = format!(
                "/v1/code/sessions/{}/teleport-events",
                url_encode_segment(session_id)
            );
            self.send(Method::POST, &path, headers, Some(body)).await
        })
    }

    fn read_session<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let path = format!("/v1/code/sessions/{}", url_encode_segment(session_id));
            self.send(Method::GET, &path, headers, None).await
        })
    }

    fn post_session_lifecycle<'a>(
        &'a self,
        session_id: &'a str,
        action: RcSessionLifecycleAction,
        headers: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let path = format!(
                "/v1/code/sessions/{}/{}",
                url_encode_segment(session_id),
                action.as_str()
            );
            self.send(Method::POST, &path, headers, Some("{}")).await
        })
    }

    fn put_session_title<'a>(
        &'a self,
        session_id: &'a str,
        headers: &'a BTreeMap<String, String>,
        body: &'a str,
    ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
        Box::pin(async move {
            let path = format!("/v1/code/sessions/{}", url_encode_segment(session_id));
            self.send(Method::PUT, &path, headers, Some(body)).await
        })
    }
}

/// Percent-encodes one path segment matching RFC 3986 unreserved characters (`encodeURIComponent`
/// parity).
#[must_use]
pub fn url_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(char::from(*byte));
        } else {
            out.push('%');
            let hi = char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0');
            let lo = char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0');
            out.push(hi.to_ascii_uppercase());
            out.push(lo.to_ascii_uppercase());
        }
    }
    out
}

#[must_use]
pub fn is_rc_permission_mode(value: &str) -> bool {
    RC_PERMISSION_MODES.contains(&value)
}

#[must_use]
pub fn is_rc_context_usage_detail(value: &str) -> bool {
    RC_CONTEXT_USAGE_DETAILS.contains(&value)
}

#[must_use]
pub fn is_rc_read_file_encoding(value: &str) -> bool {
    RC_READ_FILE_ENCODINGS.contains(&value)
}

// ---------------------------------------------------------------------------
// Wire payload builders
// ---------------------------------------------------------------------------

/// Wraps one payload object into the CCR v2 `POST /v1/code/sessions/{id}/events` request body.
#[must_use]
pub fn build_rc_event_write_body(payload: Value) -> Value {
    json!({ "events": [{ "payload": payload }] })
}

/// Builds the read-receipt body `{ "event_id": ... }` or `{}`.
#[must_use]
pub fn build_rc_mark_read_body(event_id: Option<&str>) -> Value {
    match event_id {
        Some(id) => json!({ "event_id": id }),
        None => json!({}),
    }
}

/// Builds the Agent SDK `user` message payload injected into session input / teleport-events.
#[must_use]
pub fn build_rc_user_message_payload(uuid: &str, session_id: &str, content: &str) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "session_id": session_id,
        "parent_tool_use_id": Value::Null,
        "message": {
            "role": "user",
            "content": content,
        },
    })
}

/// Builds a `control_response` payload answering one pending `can_use_tool` request.
#[must_use]
pub fn build_rc_control_response_payload(
    request_id: &str,
    approve: bool,
    message: Option<&str>,
    updated_input: Option<Value>,
) -> Value {
    let inner = if approve {
        let mut resp = Map::new();
        resp.insert("behavior".to_owned(), Value::String("allow".to_owned()));
        if let Some(updated) = updated_input {
            resp.insert("updatedInput".to_owned(), updated);
        }
        Value::Object(resp)
    } else {
        json!({
            "behavior": "deny",
            "message": message.unwrap_or(""),
        })
    };
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": inner,
        },
    })
}

/// Wraps any SDK `control_request` inner body (`subtype` + args).
#[must_use]
pub fn build_rc_control_request_payload(request_id: &str, request: Value) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    })
}

#[must_use]
pub fn build_rc_interrupt_payload(request_id: &str) -> Value {
    build_rc_control_request_payload(request_id, json!({ "subtype": "interrupt" }))
}

#[must_use]
pub fn build_rc_set_model_payload(request_id: &str, model: &str) -> Value {
    build_rc_control_request_payload(
        request_id,
        json!({ "subtype": "set_model", "model": model }),
    )
}

#[must_use]
pub fn build_rc_set_permission_mode_payload(request_id: &str, mode: &str) -> Value {
    build_rc_control_request_payload(
        request_id,
        json!({ "subtype": "set_permission_mode", "mode": mode }),
    )
}

#[must_use]
pub fn build_rc_end_session_payload(request_id: &str, reason: Option<&str>) -> Value {
    let mut req = Map::new();
    req.insert(
        "subtype".to_owned(),
        Value::String("end_session".to_owned()),
    );
    if let Some(r) = reason {
        req.insert("reason".to_owned(), Value::String(r.to_owned()));
    }
    build_rc_control_request_payload(request_id, Value::Object(req))
}

#[must_use]
pub fn build_rc_get_usage_payload(request_id: &str, skip_behaviors: Option<bool>) -> Value {
    let mut req = Map::new();
    req.insert("subtype".to_owned(), Value::String("get_usage".to_owned()));
    if skip_behaviors == Some(true) {
        req.insert("skip_behaviors".to_owned(), Value::Bool(true));
    }
    build_rc_control_request_payload(request_id, Value::Object(req))
}

#[must_use]
pub fn build_rc_get_context_usage_payload(request_id: &str, detail: Option<&str>) -> Value {
    let mut req = Map::new();
    req.insert(
        "subtype".to_owned(),
        Value::String("get_context_usage".to_owned()),
    );
    if let Some(d) = detail {
        req.insert("detail".to_owned(), Value::String(d.to_owned()));
    }
    build_rc_control_request_payload(request_id, Value::Object(req))
}

#[must_use]
pub fn build_rc_read_file_payload(
    request_id: &str,
    path: &str,
    options: Option<&RcReadFileOptions>,
) -> Value {
    let mut req = Map::new();
    req.insert("subtype".to_owned(), Value::String("read_file".to_owned()));
    req.insert("path".to_owned(), Value::String(path.to_owned()));
    if let Some(opts) = options {
        if let Some(max_bytes) = opts.max_bytes {
            req.insert("max_bytes".to_owned(), Value::from(max_bytes));
        }
        if let Some(ref enc) = opts.encoding {
            req.insert("encoding".to_owned(), Value::String(enc.clone()));
        }
    }
    build_rc_control_request_payload(request_id, Value::Object(req))
}

#[must_use]
pub fn build_rc_file_suggestions_payload(request_id: &str, query: &str) -> Value {
    build_rc_control_request_payload(
        request_id,
        json!({ "subtype": "file_suggestions", "query": query }),
    )
}

#[must_use]
pub fn build_rc_mcp_status_payload(request_id: &str) -> Value {
    build_rc_control_request_payload(request_id, json!({ "subtype": "mcp_status" }))
}

#[must_use]
pub fn build_rc_mcp_reconnect_payload(request_id: &str, server_name: &str) -> Value {
    build_rc_control_request_payload(
        request_id,
        json!({ "subtype": "mcp_reconnect", "serverName": server_name }),
    )
}

#[must_use]
pub fn build_rc_mcp_authenticate_payload(
    request_id: &str,
    server_name: &str,
    redirect_uri: &str,
) -> Value {
    build_rc_control_request_payload(
        request_id,
        json!({
            "subtype": "mcp_authenticate",
            "serverName": server_name,
            "redirectUri": redirect_uri,
        }),
    )
}

#[must_use]
pub fn build_rc_mcp_oauth_callback_url_payload(
    request_id: &str,
    server_name: &str,
    callback_url: &str,
) -> Value {
    build_rc_control_request_payload(
        request_id,
        json!({
            "subtype": "mcp_oauth_callback_url",
            "serverName": server_name,
            "callbackUrl": callback_url,
        }),
    )
}

#[must_use]
pub fn build_rc_keep_alive_payload() -> Value {
    json!({ "type": "keep_alive" })
}

// ---------------------------------------------------------------------------
// Header & response helpers
// ---------------------------------------------------------------------------

/// Headers sent by a client-half read (`GET`, `openStream`, etc.).
#[must_use]
pub fn rc_read_headers(credential: &RcObservedCredential) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(ref auth) = credential.authorization {
        headers.insert("authorization".to_owned(), auth.clone());
    }
    if let Some(ref version) = credential.anthropic_version {
        headers.insert("anthropic-version".to_owned(), version.clone());
    }
    if let Some(ref platform) = credential.anthropic_client_platform {
        headers.insert("anthropic-client-platform".to_owned(), platform.clone());
    }
    headers
}

/// Headers sent by a client-half write (`content-type: application/json` + read headers).
#[must_use]
pub fn rc_write_headers(credential: &RcObservedCredential) -> BTreeMap<String, String> {
    let mut headers = rc_read_headers(credential);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    headers
}

#[allow(clippy::cast_precision_loss)]
fn parse_sequence_num_value(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Some(u as f64)
            } else {
                n.as_f64().filter(|f| f.is_finite())
            }
        }
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u64>().ok().map(|u| u as f64)
        }
        _ => None,
    }
}

/// Extracts `results[].sequence_num`, requiring every entry in non-empty `results` to parse cleanly.
#[must_use]
pub fn sequence_nums_of(body: &str) -> Option<Vec<f64>> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let results = parsed.get("results")?.as_array()?;
    if results.is_empty() {
        return None;
    }
    let mut nums = Vec::with_capacity(results.len());
    for item in results {
        let seq = item
            .get("sequence_num")
            .and_then(parse_sequence_num_value)?;
        nums.push(seq);
    }
    Some(nums)
}

/// Maps one HTTP answer from `POST /events` or `/teleport-events` to [`RcWriteResult`].
#[must_use]
pub fn rc_event_write_result_from_answer(
    answer: &RcDialAnswer,
    request_id: Option<String>,
) -> RcWriteResult {
    if !(200..300).contains(&answer.status) {
        if answer.status == 401 {
            return RcWriteResult::Err(RcFailure::upstream(format!(
                "the API refused the observed Authorization bearer for this session (HTTP 401): the bearer went stale after the door last saw the session's traffic. The session's own client refreshes it on its next call, which the door will observe, so retry once Remote Control has been active again. API answer: {}",
                answer.body
            )));
        }
        return RcWriteResult::Err(RcFailure::upstream(format!(
            "the API answered HTTP {} to the injected event: {}",
            answer.status, answer.body
        )));
    }
    let Some(sequence_nums) = sequence_nums_of(&answer.body) else {
        return RcWriteResult::Err(RcFailure::upstream(format!(
            "the API accepted the injected event but its answer named no results[].sequence_num, so delivery cannot be confirmed: {}",
            answer.body
        )));
    };
    RcWriteResult::Ok {
        sequence_nums,
        request_id,
    }
}

/// Verbose session-state message returned when only worker calls were observed.
#[must_use]
pub fn no_oauth_credential_message(session_id: &str) -> String {
    format!(
        "no claude.ai OAuth bearer has been observed for session {session_id}: only worker calls crossed this door, and the worker JWT they carry is answered 401 on the client half. Reconnect Remote Control through this door and the create's own bearer will be observed"
    )
}

fn require_oauth_headers(
    state: &dyn RcWriteStatePort,
    session_id: &str,
) -> Result<BTreeMap<String, String>, RcFailure> {
    let Some(cred) = state.credential_of(session_id) else {
        return Err(RcFailure::not_observed(rc_session_not_observed_message(
            session_id,
        )));
    };
    if cred.authorization.is_none() {
        return Err(RcFailure::session_state(no_oauth_credential_message(
            session_id,
        )));
    }
    Ok(rc_write_headers(&cred))
}

async fn deliver_rc_client_payload(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    payload: Value,
    action: &str,
    to_teleport: bool,
    request_id: Option<String>,
) -> RcWriteResult {
    let headers = match require_oauth_headers(state, session_id) {
        Ok(h) => h,
        Err(failure) => return RcWriteResult::Err(failure),
    };
    let body = match serde_json::to_string(&build_rc_event_write_body(payload)) {
        Ok(s) => s,
        Err(err) => {
            return RcWriteResult::Err(RcFailure::invalid_input(format!(
                "failed to encode Remote Control event body: {err}"
            )));
        }
    };
    let answer = match if to_teleport {
        dial.write_teleport_events(session_id, &headers, &body)
            .await
    } else {
        dial.write_events(session_id, &headers, &body).await
    } {
        Ok(ans) => ans,
        Err(err) => {
            return RcWriteResult::Err(RcFailure::upstream(format!(
                "the door could not reach the API host to {action}: {err}"
            )));
        }
    };
    let result = rc_event_write_result_from_answer(&answer, request_id);
    if let RcWriteResult::Ok {
        ref sequence_nums, ..
    } = result
    {
        state.note_sequence_nums(session_id, sequence_nums);
    }
    result
}

// ---------------------------------------------------------------------------
// Public typed operations
// ---------------------------------------------------------------------------

/// Delivers one client-half payload verbatim (`injectRcClientPayload` in `rcWrites.ts`).
pub async fn inject_rc_client_payload(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    payload: Value,
) -> RcWriteResult {
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("deliver a relayed client event to session {session_id}"),
        false,
        None,
    )
    .await
}

/// `rc.send`: injects a user text prompt into an observed Remote Control session.
pub async fn inject_rc_user_message(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    text: &str,
) -> RcWriteResult {
    let uuid = random_uuid_v4();
    let payload = build_rc_user_message_payload(&uuid, session_id, text);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("inject into session {session_id}"),
        false,
        None,
    )
    .await
}

fn question_answer_input(
    session_id: &str,
    pending: &RcPendingAnswerMeta,
    decision: &RcAnswerDecision,
) -> Result<Option<Value>, String> {
    if !pending.is_question {
        return match decision.choices {
            None => Ok(None),
            Some(_) => Err(format!(
                "control request {} is not a question (it is {}{}), so it has no options to choose; approve or deny it instead",
                pending.request_id,
                pending.kind,
                if pending.summary.is_empty() {
                    String::new()
                } else {
                    format!(": {}", pending.summary)
                }
            )),
        };
    }
    if !decision.approve {
        return match decision.choices {
            None => Ok(None),
            Some(_) => Err(
                "a denial dismisses the question and carries no choices; choose options to answer it, or deny it without them"
                    .to_owned(),
            ),
        };
    }
    if pending.oversized || pending.unanswerable.is_some() {
        let reason = if let Some(ref r) = pending.unanswerable {
            r.clone()
        } else {
            "it exceeded the request parse cap".to_owned()
        };
        return Err(format!(
            "control request {} is a question the door cannot answer ({reason}), so it cannot write an answer the worker would read correctly; answer it in the session itself, or deny it to dismiss it",
            pending.request_id
        ));
    }
    let Some(ref raw_choices) = decision.choices else {
        return Err(format!(
            "control request {} is a question, so answering it means choosing an option for each of its {} question(s); deny it to dismiss it",
            pending.request_id,
            pending.questions.len()
        ));
    };
    let Some(mut input_obj) = pending
        .tool_input
        .as_ref()
        .and_then(Value::as_object)
        .cloned()
    else {
        return Err(format!(
            "the front door holds no input for question {} on session {session_id}, so it cannot write the answer the worker expects",
            pending.request_id
        ));
    };
    let parsed_choices = parse_rc_question_choices(raw_choices)?;
    let answers = resolve_rc_question_answers(&pending.questions, &parsed_choices)?;
    let answers_obj: Map<String, Value> = answers
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    input_obj.insert("answers".to_owned(), Value::Object(answers_obj));
    Ok(Some(Value::Object(input_obj)))
}

/// `rc.answer`: approves or denies a pending `can_use_tool` / `AskUserQuestion` `control_request`.
pub async fn answer_rc_control_request(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    request_id: &str,
    decision: &RcAnswerDecision,
) -> RcWriteResult {
    let headers = match require_oauth_headers(state, session_id) {
        Ok(h) => h,
        Err(failure) => return RcWriteResult::Err(failure),
    };
    if decision.approve && decision.message.as_deref().is_some_and(|m| !m.is_empty()) {
        return RcWriteResult::Err(RcFailure::invalid_input(
            "an approval carries no text (the protocol's allow result has no message field); text is the denial message",
        ));
    }

    let Some(pending) = state.pending_meta_of(session_id, request_id) else {
        return RcWriteResult::Err(RcFailure::not_observed(format!(
            "the front door has not observed control request {request_id} pending on session {session_id}: it was answered already (by this door, by an attached client or in the session's own terminal), the worker withdrew it, or it never passed through this door"
        )));
    };

    let updated_input = match question_answer_input(session_id, &pending, decision) {
        Ok(v) => v,
        Err(msg) => return RcWriteResult::Err(RcFailure::invalid_input(msg)),
    };

    let Some(_claim_guard) = state.claim_pending(session_id, request_id) else {
        return RcWriteResult::Err(RcFailure::session_state(format!(
            "another answer to control request {request_id} on session {session_id} is being written right now; the worker takes only one, so this one was not sent"
        )));
    };

    let payload = build_rc_control_response_payload(
        request_id,
        decision.approve,
        decision.message.as_deref(),
        updated_input,
    );
    let body = match serde_json::to_string(&build_rc_event_write_body(payload)) {
        Ok(s) => s,
        Err(err) => {
            return RcWriteResult::Err(RcFailure::invalid_input(format!(
                "failed to encode control_response body: {err}"
            )));
        }
    };
    let answer = match dial.write_events(session_id, &headers, &body).await {
        Ok(ans) => ans,
        Err(err) => {
            return RcWriteResult::Err(RcFailure::upstream(format!(
                "the door could not reach the API host to answer on session {session_id}: {err}"
            )));
        }
    };
    let res = rc_event_write_result_from_answer(&answer, None);
    if let RcWriteResult::Ok {
        ref sequence_nums, ..
    } = res
    {
        state.complete_pending(session_id, request_id);
        state.note_sequence_nums(session_id, sequence_nums);
    }
    res
}

/// `rc.interrupt`: sends a `control_request` with subtype `"interrupt"`.
pub async fn interrupt_rc_session(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
) -> RcWriteResult {
    let req_id = random_uuid_v4();
    let payload = build_rc_interrupt_payload(&req_id);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("interrupt session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.setModel`: sends a `control_request` with subtype `"set_model"`.
pub async fn set_rc_session_model(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    model: &str,
) -> RcWriteResult {
    if model.is_empty() {
        return RcWriteResult::Err(RcFailure::invalid_input(
            "a set-model write needs a non-empty model id: the SDK's own field treats an omitted or null value as a reset to the session default, which this operation never sends, and an empty string is neither",
        ));
    }
    let req_id = random_uuid_v4();
    let payload = build_rc_set_model_payload(&req_id, model);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("set the model on session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.setPermissionMode`: sends a `control_request` with subtype `"set_permission_mode"`.
pub async fn set_rc_session_permission_mode(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    mode: &str,
) -> RcWriteResult {
    if !is_rc_permission_mode(mode) {
        return RcWriteResult::Err(RcFailure::invalid_input(format!(
            "permission mode must be one of: {}",
            RC_PERMISSION_MODES.join(", ")
        )));
    }
    let req_id = random_uuid_v4();
    let payload = build_rc_set_permission_mode_payload(&req_id, mode);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("set the permission mode on session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.endSession`: sends a `control_request` with subtype `"end_session"`.
pub async fn end_rc_session(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    reason: Option<&str>,
) -> RcWriteResult {
    if reason == Some("") {
        return RcWriteResult::Err(RcFailure::invalid_input(
            "an end-session write needs either no reason or a non-empty one: the worker reads an absent reason as its own unspecified form, and an empty string is neither",
        ));
    }
    let req_id = random_uuid_v4();
    let payload = build_rc_end_session_payload(&req_id, reason);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("end session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.getUsage`: sends a `control_request` with subtype `"get_usage"`.
pub async fn get_rc_session_usage(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    skip_behaviors: Option<bool>,
) -> RcWriteResult {
    let req_id = random_uuid_v4();
    let payload = build_rc_get_usage_payload(&req_id, skip_behaviors);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("request the usage of session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.getContextUsage`: sends a `control_request` with subtype `"get_context_usage"`.
pub async fn get_rc_session_context_usage(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    detail: Option<&str>,
) -> RcWriteResult {
    if let Some(d) = detail
        && !is_rc_context_usage_detail(d)
    {
        return RcWriteResult::Err(RcFailure::invalid_input(format!(
            "detail must be one of: {}",
            RC_CONTEXT_USAGE_DETAILS.join(", ")
        )));
    }
    let req_id = random_uuid_v4();
    let payload = build_rc_get_context_usage_payload(&req_id, detail);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("request the context usage of session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.readFile`: sends a `control_request` with subtype `"read_file"`.
pub async fn read_rc_session_file(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    path: &str,
    options: Option<&RcReadFileOptions>,
) -> RcWriteResult {
    if path.is_empty() {
        return RcWriteResult::Err(RcFailure::invalid_input(
            "a read-file write needs a non-empty path: the SDK's own field names the file the worker resolves against the session's cwd, and an empty string names none",
        ));
    }
    if let Some(opts) = options {
        if let Some(max_bytes) = opts.max_bytes
            && max_bytes == 0
        {
            return RcWriteResult::Err(RcFailure::invalid_input(
                "a read-file write's max-bytes is a positive whole number of bytes: the SDK's own field caps the read, and a zero or negative cap reads nothing",
            ));
        }
        if let Some(ref enc) = opts.encoding
            && !is_rc_read_file_encoding(enc)
        {
            return RcWriteResult::Err(RcFailure::invalid_input(format!(
                "encoding must be one of: {}",
                RC_READ_FILE_ENCODINGS.join(", ")
            )));
        }
    }
    let req_id = random_uuid_v4();
    let payload = build_rc_read_file_payload(&req_id, path, options);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("read {path} from session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.fileSuggestions`: sends a `control_request` with subtype `"file_suggestions"`.
pub async fn suggest_rc_session_files(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    query: &str,
) -> RcWriteResult {
    let req_id = random_uuid_v4();
    let payload = build_rc_file_suggestions_payload(&req_id, query);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("request file suggestions from session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.mcpStatus`: sends a `control_request` with subtype `"mcp_status"`.
pub async fn get_rc_session_mcp_status(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
) -> RcWriteResult {
    let req_id = random_uuid_v4();
    let payload = build_rc_mcp_status_payload(&req_id);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("request the MCP status of session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.mcpReconnect`: sends a `control_request` with subtype `"mcp_reconnect"`.
pub async fn reconnect_rc_session_mcp_server(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    server_name: &str,
) -> RcWriteResult {
    if server_name.is_empty() {
        return RcWriteResult::Err(RcFailure::invalid_input(
            "an mcp-reconnect write needs a non-empty server name: the SDK's own field names the server as mcp_status reports it, and an empty string names none",
        ));
    }
    let req_id = random_uuid_v4();
    let payload = build_rc_mcp_reconnect_payload(&req_id, server_name);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("reconnect MCP server {server_name} on session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.mcpAuthenticate`: sends a `control_request` with subtype `"mcp_authenticate"`.
pub async fn authenticate_rc_session_mcp_server(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    server_name: &str,
    redirect_uri: &str,
) -> RcWriteResult {
    if server_name.is_empty() || redirect_uri.is_empty() {
        return RcWriteResult::Err(RcFailure::invalid_input(
            "an mcp-authenticate write needs a non-empty server name and redirect URI: the CLI's own request names the server and where its OAuth flow redirects back to, and an empty string names neither",
        ));
    }
    let req_id = random_uuid_v4();
    let payload = build_rc_mcp_authenticate_payload(&req_id, server_name, redirect_uri);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("authenticate MCP server {server_name} on session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.mcpOAuthCallbackUrl`: sends a `control_request` with subtype `"mcp_oauth_callback_url"`.
pub async fn submit_rc_session_mcp_oauth_callback_url(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    server_name: &str,
    callback_url: &str,
) -> RcWriteResult {
    if server_name.is_empty() || callback_url.is_empty() {
        return RcWriteResult::Err(RcFailure::invalid_input(
            "an mcp-oauth-callback-url write needs a non-empty server name and callback URL: the CLI's own request names the server and the URL its OAuth flow landed on, and an empty string names neither",
        ));
    }
    let req_id = random_uuid_v4();
    let payload = build_rc_mcp_oauth_callback_url_payload(&req_id, server_name, callback_url);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("hand MCP server {server_name}'s OAuth callback to session {session_id}"),
        false,
        Some(req_id),
    )
    .await
}

/// `rc.keepAlive`: posts `{ "type": "keep_alive" }` over the events channel.
pub async fn send_rc_keep_alive(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
) -> RcWriteResult {
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        build_rc_keep_alive_payload(),
        &format!("keep session {session_id} alive"),
        false,
        None,
    )
    .await
}

/// `rc.teleport`: posts a marker user event onto `POST /v1/code/sessions/{id}/teleport-events`.
pub async fn teleport_rc_session(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    marker: &str,
) -> RcWriteResult {
    if marker.is_empty() {
        return RcWriteResult::Err(RcFailure::invalid_input(
            "a teleport write needs a non-empty marker: the teleport relay anchors on a marker line's uuid and string content, and an empty string carries neither",
        ));
    }
    let uuid = random_uuid_v4();
    let payload = build_rc_user_message_payload(&uuid, session_id, marker);
    deliver_rc_client_payload(
        state,
        dial,
        session_id,
        payload,
        &format!("teleport a marker into session {session_id}"),
        true,
        None,
    )
    .await
}

// ---------------------------------------------------------------------------
// Server-side session read, archive, unarchive, and rename
// ---------------------------------------------------------------------------

/// Result of `GET /v1/code/sessions/{id}` matching `RcServerStateShape`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RcServerState {
    Read {
        status: String,
        worker_status: Option<String>,
        connection_status: Option<String>,
    },
    Unknown {
        reason: String,
    },
}

impl RcServerState {
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Read {
                status,
                worker_status,
                connection_status,
            } => {
                let mut obj = Map::new();
                obj.insert("kind".to_owned(), Value::String("read".to_owned()));
                obj.insert("status".to_owned(), Value::String(status.clone()));
                if let Some(ws) = worker_status {
                    obj.insert("workerStatus".to_owned(), Value::String(ws.clone()));
                }
                if let Some(cs) = connection_status {
                    obj.insert("connectionStatus".to_owned(), Value::String(cs.clone()));
                }
                Value::Object(obj)
            }
            Self::Unknown { reason } => json!({
                "kind": "unknown",
                "reason": reason,
            }),
        }
    }
}

/// Derives the local sidebar/status session ID from the worker's upstream `cse_...` ID.
#[must_use]
pub fn rc_sidebar_session_id(session_id: &str) -> String {
    session_id
        .strip_prefix("cse_")
        .map_or_else(|| session_id.to_owned(), |s| format!("session_{s}"))
}

/// Fetches server-side session status, worker status, and connection status (`GET /v1/code/sessions/{id}`).
pub async fn read_rc_server_state(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
) -> RcServerState {
    let Some(cred) = state.credential_of(session_id) else {
        return RcServerState::Unknown {
            reason: rc_session_not_observed_message(session_id),
        };
    };
    if cred.authorization.is_none() {
        return RcServerState::Unknown {
            reason: no_oauth_credential_message(session_id),
        };
    }
    let headers = rc_read_headers(&cred);
    let ans = match dial.read_session(session_id, &headers).await {
        Ok(a) => a,
        Err(err) => {
            return RcServerState::Unknown {
                reason: format!("the door could not reach the API host to read the session: {err}"),
            };
        }
    };
    if !(200..300).contains(&ans.status) {
        return RcServerState::Unknown {
            reason: format!("the API host answered {} to the session read", ans.status),
        };
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&ans.body) else {
        return RcServerState::Unknown {
            reason: "the session read answered no status".to_owned(),
        };
    };
    let record = parsed
        .get("response_shape")
        .filter(|v| v.is_object())
        .or_else(|| parsed.get("session").filter(|v| v.is_object()))
        .unwrap_or(&parsed);
    let Some(status) = record
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return RcServerState::Unknown {
            reason: "the session read answered no status".to_owned(),
        };
    };
    RcServerState::Read {
        status: status.to_owned(),
        worker_status: record
            .get("worker_status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        connection_status: record
            .get("connection_status")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

fn lifecycle_blocker(
    action: RcSessionLifecycleAction,
    session_id: &str,
    before: &RcServerState,
) -> Option<String> {
    match before {
        RcServerState::Unknown { reason } => Some(format!(
            "the door could not confirm session {session_id} has ended, so it was not {}d ({reason}); pass --force to {} it anyway",
            action.as_str(),
            action.as_str()
        )),
        RcServerState::Read {
            status,
            connection_status,
            ..
        } => match action {
            RcSessionLifecycleAction::Unarchive => {
                if status == RC_STATUS_ARCHIVED {
                    None
                } else {
                    Some(format!(
                        "session {session_id} is not archived (the host reports it {status}); pass --force to unarchive it anyway"
                    ))
                }
            }
            RcSessionLifecycleAction::Archive => {
                if status == RC_STATUS_ARCHIVED {
                    return Some(format!(
                        "session {session_id} is already archived; pass --force to archive it again"
                    ));
                }
                match connection_status.as_deref() {
                    None => Some(format!(
                        "the host does not report session {session_id} as ended (its record names no connection status), so it was not archived; pass --force to archive it anyway"
                    )),
                    Some(cs) if cs != RC_CONNECTION_DISCONNECTED => Some(format!(
                        "session {session_id}'s worker is still connected (connection {cs}), so it was not archived: end it first with `frontdoor rc end-session`, or pass --force to archive it while it runs"
                    )),
                    Some(_) => None,
                }
            }
        },
    }
}

fn lifecycle_refused_message(
    action: RcSessionLifecycleAction,
    session_id: &str,
    answer: &RcDialAnswer,
) -> String {
    let prefix = format!(
        "the API host refused to {} session {session_id} (HTTP {})",
        action.as_str(),
        answer.status
    );
    if answer.status == 401 || answer.status == 403 {
        format!(
            "{prefix}: the door sends the session's observed bearer, which the host can refuse for a stale bearer or, when the organisation requires trusted devices, for the missing trusted-device token Claude Code adds to its own call (the \"untrusted device\" refusal); the door holds no trusted-device token. API answer: {}",
            answer.body
        )
    } else {
        format!("{prefix}: {}", answer.body)
    }
}

/// Archives one observed Remote Control session.
pub async fn archive_rc_session(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    force: bool,
) -> RcLifecycleResult {
    change_rc_session_lifecycle(
        state,
        dial,
        session_id,
        RcSessionLifecycleAction::Archive,
        force,
    )
    .await
}

/// Unarchives one observed Remote Control session.
pub async fn unarchive_rc_session(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    force: bool,
) -> RcLifecycleResult {
    change_rc_session_lifecycle(
        state,
        dial,
        session_id,
        RcSessionLifecycleAction::Unarchive,
        force,
    )
    .await
}

async fn change_rc_session_lifecycle(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    action: RcSessionLifecycleAction,
    force: bool,
) -> RcLifecycleResult {
    let headers = match require_oauth_headers(state, session_id) {
        Ok(h) => h,
        Err(failure) => return RcLifecycleResult::Err(failure),
    };
    let before = read_rc_server_state(state, dial, session_id).await;
    if !force && let Some(blocker) = lifecycle_blocker(action, session_id, &before) {
        return RcLifecycleResult::Err(RcFailure::session_state(blocker));
    }

    let ans = match dial
        .post_session_lifecycle(session_id, action, &headers)
        .await
    {
        Ok(a) => a,
        Err(err) => {
            return RcLifecycleResult::Err(RcFailure::upstream(format!(
                "the door could not reach the API host to {} session {session_id}: {err}",
                action.as_str()
            )));
        }
    };
    if !(200..300).contains(&ans.status) {
        return RcLifecycleResult::Err(RcFailure::upstream(lifecycle_refused_message(
            action, session_id, &ans,
        )));
    }
    let after = read_rc_server_state(state, dial, session_id).await;
    RcLifecycleResult::Ok {
        before: before.to_json(),
        after: after.to_json(),
    }
}

/// `rc.rename`: updates the Remote Control session's title (`PUT /v1/code/sessions/session_{id}`).
pub async fn set_rc_session_title(
    state: &dyn RcWriteStatePort,
    dial: &dyn RcEventDial,
    session_id: &str,
    title: &str,
) -> RcTitleResult {
    if title.trim().is_empty() {
        return RcTitleResult::Err(RcFailure::invalid_input("a session title cannot be empty"));
    }
    let headers = match require_oauth_headers(state, session_id) {
        Ok(h) => h,
        Err(failure) => return RcTitleResult::Err(failure),
    };
    let body = match serde_json::to_string(&json!({ "title": title })) {
        Ok(s) => s,
        Err(err) => {
            return RcTitleResult::Err(RcFailure::invalid_input(format!(
                "failed to encode title body: {err}"
            )));
        }
    };
    let sidebar_id = rc_sidebar_session_id(session_id);
    let ans = match dial.put_session_title(&sidebar_id, &headers, &body).await {
        Ok(a) => a,
        Err(err) => {
            return RcTitleResult::Err(RcFailure::upstream(format!(
                "the door could not reach the API host to title session {session_id}: {err}"
            )));
        }
    };
    if !(200..300).contains(&ans.status) {
        return RcTitleResult::Err(RcFailure::upstream(format!(
            "the API host refused to title session {session_id} (HTTP {}): {}",
            ans.status, ans.body
        )));
    }
    RcTitleResult::Ok {
        title: title.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_api::RcRefusalKind;
    use crate::rc_questions::RcQuestionOption;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeState {
        cred: Option<RcObservedCredential>,
        pending: Option<RcPendingAnswerMeta>,
        claimed: Arc<Mutex<bool>>,
        noted: Arc<Mutex<Vec<f64>>>,
        completed: Arc<Mutex<bool>>,
    }

    impl FakeState {
        fn with_oauth() -> Self {
            Self {
                cred: Some(RcObservedCredential {
                    authorization: Some("Bearer sk-ant-oat".to_owned()),
                    anthropic_version: Some("2023-06-01".to_owned()),
                    anthropic_client_platform: Some("desktop_app".to_owned()),
                }),
                pending: None,
                claimed: Arc::new(Mutex::new(false)),
                noted: Arc::new(Mutex::new(Vec::new())),
                completed: Arc::new(Mutex::new(false)),
            }
        }
    }

    impl RcWriteStatePort for FakeState {
        fn credential_of(&self, _session_id: &str) -> Option<RcObservedCredential> {
            self.cred.clone()
        }

        fn note_sequence_nums(&self, _session_id: &str, sequence_nums: &[f64]) {
            self.noted.lock().unwrap().extend_from_slice(sequence_nums);
        }

        fn pending_meta_of(
            &self,
            _session_id: &str,
            request_id: &str,
        ) -> Option<RcPendingAnswerMeta> {
            self.pending
                .as_ref()
                .filter(|p| p.request_id == request_id)
                .cloned()
        }

        fn claim_pending(
            &self,
            _session_id: &str,
            _request_id: &str,
        ) -> Option<RcPendingClaimToken> {
            let mut g = self.claimed.lock().unwrap();
            if *g {
                return None;
            }
            *g = true;
            let flag = Arc::clone(&self.claimed);
            Some(RcPendingClaimToken::new(move || {
                *flag.lock().unwrap() = false;
            }))
        }

        fn complete_pending(&self, _session_id: &str, _request_id: &str) -> bool {
            *self.completed.lock().unwrap() = true;
            true
        }
    }

    struct FakeDial {
        calls: Mutex<Vec<String>>,
        next_answer: Mutex<Result<RcDialAnswer, String>>,
        lifecycle_answer: Mutex<Option<Result<RcDialAnswer, String>>>,
        session_states: Mutex<Vec<Result<RcDialAnswer, String>>>,
    }

    impl FakeDial {
        fn ok_seq(seq: Value) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                next_answer: Mutex::new(Ok(RcDialAnswer {
                    status: 200,
                    body: json!({ "results": [{ "sequence_num": seq }] }).to_string(),
                })),
                lifecycle_answer: Mutex::new(None),
                session_states: Mutex::new(Vec::new()),
            }
        }
    }

    impl RcEventDial for FakeDial {
        fn write_events<'a>(
            &'a self,
            session_id: &'a str,
            headers: &'a BTreeMap<String, String>,
            body: &'a str,
        ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push(format!(
                    "events:{session_id}:{}|{body}",
                    headers
                        .get("anthropic-client-platform")
                        .cloned()
                        .unwrap_or_default()
                ));
                self.next_answer.lock().unwrap().clone()
            })
        }

        fn write_teleport_events<'a>(
            &'a self,
            session_id: &'a str,
            _h: &'a BTreeMap<String, String>,
            body: &'a str,
        ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("teleport:{session_id}|{body}"));
                self.next_answer.lock().unwrap().clone()
            })
        }

        fn read_session<'a>(
            &'a self,
            session_id: &'a str,
            _h: &'a BTreeMap<String, String>,
        ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("read:{session_id}"));
                let mut q = self.session_states.lock().unwrap();
                if q.is_empty() {
                    Ok(RcDialAnswer {
                        status: 200,
                        body: json!({"status": "active"}).to_string(),
                    })
                } else {
                    q.remove(0)
                }
            })
        }

        fn post_session_lifecycle<'a>(
            &'a self,
            session_id: &'a str,
            action: RcSessionLifecycleAction,
            _h: &'a BTreeMap<String, String>,
        ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("lifecycle:{session_id}:{}", action.as_str()));
                if let Some(res) = self.lifecycle_answer.lock().unwrap().take() {
                    return res;
                }
                Ok(RcDialAnswer {
                    status: 200,
                    body: "{}".to_owned(),
                })
            })
        }

        fn put_session_title<'a>(
            &'a self,
            session_id: &'a str,
            _h: &'a BTreeMap<String, String>,
            body: &'a str,
        ) -> BoxFuture<'a, Result<RcDialAnswer, String>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("title:{session_id}:{body}"));
                Ok(RcDialAnswer {
                    status: 200,
                    body: "{}".to_owned(),
                })
            })
        }
    }

    #[test]
    fn validates_sdk_enums_payloads_and_sidebar_id() {
        assert_eq!(rc_sidebar_session_id("cse_abc"), "session_abc");
        assert_eq!(rc_sidebar_session_id("session_abc"), "session_abc");
        assert!(!is_rc_read_file_encoding("utf8"));
        assert!(is_rc_read_file_encoding("utf-8"));
        assert!(is_rc_read_file_encoding("base64"));
        assert_eq!(build_rc_keep_alive_payload(), json!({"type": "keep_alive"}));
        assert_eq!(
            build_rc_get_usage_payload("r1", Some(true)),
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "get_usage", "skip_behaviors": true}})
        );
        assert_eq!(
            build_rc_read_file_payload(
                "r2",
                "a.rs",
                Some(&RcReadFileOptions {
                    max_bytes: Some(4096),
                    encoding: Some("utf-8".to_owned()),
                })
            ),
            json!({
                "type": "control_request",
                "request_id": "r2",
                "request": {"subtype": "read_file", "path": "a.rs", "max_bytes": 4096, "encoding": "utf-8"}
            })
        );
    }

    #[test]
    fn sequence_nums_require_all_entries_valid() {
        let ok = rc_event_write_result_from_answer(
            &RcDialAnswer {
                status: 200,
                body: r#"{"results":[{"sequence_num":"6"},{"sequence_num":7}]}"#.to_owned(),
            },
            None,
        );
        assert_eq!(
            ok,
            RcWriteResult::Ok {
                sequence_nums: vec![6.0, 7.0],
                request_id: None
            }
        );

        let mixed_invalid = sequence_nums_of(r#"{"results":[{"sequence_num":1},{}]}"#);
        assert_eq!(mixed_invalid, None);
    }

    #[tokio::test]
    async fn late_dial_caches_by_target_and_rebuilds_on_target_change() {
        let current = Arc::new(Mutex::new(Some(RcDialTarget::new(
            "127.0.0.1",
            4000,
            false,
        ))));
        let builds = Arc::new(AtomicUsize::new(0));
        let current_cb = Arc::clone(&current);
        let builds_cb = Arc::clone(&builds);
        let late = LateRcEventDial::new(
            Arc::new(move || current_cb.lock().unwrap().clone()),
            Arc::new(move |_| {
                builds_cb.fetch_add(1, Ordering::Relaxed);
                Arc::new(FakeDial::ok_seq(json!(1)))
            }),
        );
        let empty = BTreeMap::new();
        assert!(late.write_events("s", &empty, "{}").await.is_ok());
        assert!(late.write_events("s", &empty, "{}").await.is_ok());
        assert_eq!(builds.load(Ordering::Relaxed), 1);

        *current.lock().unwrap() = Some(RcDialTarget::new("127.0.0.1", 4001, false));
        assert!(late.write_events("s", &empty, "{}").await.is_ok());
        assert_eq!(builds.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn injects_answers_releases_claim_on_every_exit_and_renames_with_session_prefix() {
        let mut state = FakeState::with_oauth();
        let dial = FakeDial::ok_seq(json!(412));

        let res = inject_rc_user_message(&state, &dial, "cse_1", "hello").await;
        assert_eq!(
            res,
            RcWriteResult::Ok {
                sequence_nums: vec![412.0],
                request_id: None
            }
        );
        assert_eq!(*state.noted.lock().unwrap(), vec![412.0]);

        // Unobserved pending request returns not_observed (404), not session_state.
        let missing = answer_rc_control_request(
            &state,
            &dial,
            "cse_1",
            "req_missing",
            &RcAnswerDecision {
                approve: true,
                message: None,
                choices: None,
            },
        )
        .await;
        assert!(matches!(
            missing,
            RcWriteResult::Err(RcFailure {
                refusal: Some(RcRefusalKind::NotObserved),
                ..
            })
        ));

        // Question answer releases claim even on success (allowing subsequent retries if ever called again).
        state.pending = Some(RcPendingAnswerMeta {
            request_id: "req_q".to_owned(),
            summary: "Go?".to_owned(),
            kind: "AskUserQuestion".to_owned(),
            tool_input: Some(json!({"questions": [{"question": "Go?"}]})),
            is_question: true,
            questions: vec![RcPendingQuestion {
                question: "Go?".to_owned(),
                header: None,
                options: vec![RcQuestionOption {
                    label: "Yes".to_owned(),
                    description: None,
                }],
                multi_select: false,
            }],
            unanswerable: None,
            oversized: false,
        });
        let answered = answer_rc_control_request(
            &state,
            &dial,
            "cse_1",
            "req_q",
            &RcAnswerDecision {
                approve: true,
                message: None,
                choices: Some(json!([[1]])),
            },
        )
        .await;
        assert!(matches!(answered, RcWriteResult::Ok { .. }));
        assert!(!*state.claimed.lock().unwrap());
        assert!(*state.completed.lock().unwrap());

        // Rename converts cse_1 -> session_1 and preserves exact title.
        let renamed = set_rc_session_title(&state, &dial, "cse_1", "  Keep Spaces  ").await;
        assert_eq!(
            renamed,
            RcTitleResult::Ok {
                title: "  Keep Spaces  ".to_owned()
            }
        );
        assert!(
            dial.calls
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .starts_with("title:session_1:")
        );

        // Archive returns JSON before/after state.
        {
            let mut q = dial.session_states.lock().unwrap();
            q.push(Ok(RcDialAnswer {
                status: 200,
                body: json!({"status": "active", "connection_status": "disconnected"}).to_string(),
            }));
            q.push(Ok(RcDialAnswer {
                status: 200,
                body: json!({"status": "archived", "connection_status": "disconnected"})
                    .to_string(),
            }));
        }
        let archived = archive_rc_session(&state, &dial, "cse_1", false).await;
        assert_eq!(
            archived,
            RcLifecycleResult::Ok {
                before: json!({"kind": "read", "status": "active", "connectionStatus": "disconnected"}),
                after: json!({"kind": "read", "status": "archived", "connectionStatus": "disconnected"}),
            }
        );

        // Trusted-device refusal surfaced on 403 lifecycle error.
        {
            let mut q = dial.session_states.lock().unwrap();
            q.push(Ok(RcDialAnswer {
                status: 200,
                body: json!({"status": "active", "connection_status": "disconnected"}).to_string(),
            }));
            *dial.lifecycle_answer.lock().unwrap() = Some(Ok(RcDialAnswer {
                status: 403,
                body: "untrusted device".to_owned(),
            }));
        }
        let refused = archive_rc_session(&state, &dial, "cse_1", false).await;
        assert!(
            matches!(refused, RcLifecycleResult::Err(e) if e.message.contains("trusted-device"))
        );
    }
}
