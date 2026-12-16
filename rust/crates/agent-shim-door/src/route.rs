//! Front-door routing primitives, internal header identification & stripping,
//! `Content-Length` / `Content-Encoding` / 128 MiB Messages limit guards, buffered response
//! transforms, and request-class parsing matching `src/frontdoor/route.ts`, `contentLength.ts`,
//! `messagesBodyLimit.ts`, `requestEncoding.ts`, `bufferingRoutedResponse.ts`, and
//! `mainLoopRoute.ts::requestClassOf`.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::header::{CONTENT_ENCODING, CONTENT_LENGTH};
use http::{HeaderMap, HeaderValue, Method};
use tokio::sync::watch;

use agent_shim_core::numbers::js_number_string;
use agent_shim_net::http_client::BoxBody;

pub use agent_shim_core::launcher_core::flags::{
    AUTH_HEADER, CLIENT_SESSION_HEADER, HEADROOM_BASE_URL_HEADER, HEADROOM_FLAG_HEADER,
    HOP_ID_HEADER, HOP_SECRET_HEADER, IDENTITY_HEADER, INTERNAL_HEADER_NAMES, PROJECT_ID_HEADER,
    PROVIDER_HEADER, SELF_HOSTED_HEADER, SERVED_MODEL_HEADER, SESSION_HEADER,
};

use crate::logged_text::quoted_for_log;
use crate::state::FrontDoorLaunch;

/// Path prefix carrying explicit per-provider routing targets (`/providers/<name>/<rest>`).
pub const PROVIDER_PATH_PREFIX: &str = "/providers/";

/// Maximum Messages request body size buffered or edited in memory (`128 MiB`).
pub const MESSAGES_BODY_LIMIT_BYTES: usize = 128 * 1024 * 1024;

const CLIENT_REQUEST_CLASS_HEADER: &str = "x-claude-code-request-class";
const CLIENT_AGENT_ID_HEADER: &str = "x-claude-code-agent-id";
const VALID_REQUEST_CLASSES: [&str; 7] = [
    "main",
    "subagent",
    "workflow",
    "compaction",
    "auxiliary",
    "side_reply",
    "unknown",
];

/// Session identity attributes extracted from internal launcher/surface headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionIdentity {
    pub identity: Option<String>,
    pub session_id: Option<String>,
    pub provider: Option<String>,
    pub headroom: bool,
    pub project_id: Option<String>,
    pub launch: Option<FrontDoorLaunch>,
    pub self_hosted: bool,
}

/// Result of splitting internal routing headers out of a received request's header map.
#[derive(Clone, Debug)]
pub struct IdentifiedRequest {
    pub session: SessionIdentity,
    pub forwardable_headers: HeaderMap,
}

/// Joins all header entries for `name` (case-insensitively) with `", "` matching
/// `internalHeaderValue` in `src/frontdoor/route.ts`.
#[must_use]
pub fn internal_header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut parts = Vec::new();
    for (k, v) in headers {
        if k.as_str().eq_ignore_ascii_case(name) {
            parts.push(v.to_str().unwrap_or_default().to_owned());
        }
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Splits `headers` into internal [`SessionIdentity`] and forwardable upstream headers (stripped of
/// every [`INTERNAL_HEADER_NAMES`] entry).
#[must_use]
pub fn identify_request(headers: &HeaderMap) -> IdentifiedRequest {
    let internal: HashSet<&'static str> = INTERNAL_HEADER_NAMES.into_iter().collect();
    let mut forwardable = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        if !internal.contains(name.as_str()) {
            forwardable.append(name.clone(), value.clone());
        }
    }
    IdentifiedRequest {
        session: SessionIdentity {
            identity: internal_header_value(headers, IDENTITY_HEADER),
            session_id: internal_header_value(headers, SESSION_HEADER),
            provider: internal_header_value(headers, PROVIDER_HEADER),
            headroom: internal_header_value(headers, HEADROOM_FLAG_HEADER).as_deref() == Some("1"),
            project_id: internal_header_value(headers, PROJECT_ID_HEADER),
            launch: None,
            self_hosted: internal_header_value(headers, SELF_HOSTED_HEADER).as_deref() == Some("1"),
        },
        forwardable_headers: forwardable,
    }
}

/// Loopback HTTP origin of the direct listener (`http://127.0.0.1:<port>`).
#[must_use]
pub fn direct_origin(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn percent_decode_segment(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((h << 4) | l) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            out.push(char::from(byte));
        } else {
            out.push('%');
            let hex = |n: u8| char::from(if n < 10 { b'0' + n } else { b'A' + (n - 10) });
            out.push(hex((byte >> 4) & 0x0f));
            out.push(hex(byte & 0x0f));
        }
    }
    out
}

/// Splits `/providers/<name>/<rest>` into `(decoded_name, "/<rest>")`, or `None`.
#[must_use]
pub fn parse_provider_path(path: &str) -> Option<(String, String)> {
    let tail = path.strip_prefix(PROVIDER_PATH_PREFIX)?;
    let slash = tail.find('/')?;
    if slash == 0 {
        return None;
    }
    Some((
        percent_decode_segment(&tail[..slash]),
        tail[slash..].to_owned(),
    ))
}

/// Rewrites `/providers/<alias>/<rest>?q` to `/providers/<current>/<rest>?q` when canonical
/// provider resolution renames `alias`.
#[must_use]
pub fn with_canonical_provider_target(target: &str, canonical: &dyn Fn(&str) -> String) -> String {
    let (pathname, search) = match target.find('?') {
        Some(idx) => {
            let suffix = &target[idx..];
            let clean_search = if suffix == "?" { "" } else { suffix };
            (&target[..idx], clean_search)
        }
        None => (target, ""),
    };
    let Some((provider, rest)) = parse_provider_path(pathname) else {
        return target.to_owned();
    };
    let current = canonical(&provider);
    if current == provider {
        target.to_owned()
    } else {
        format!(
            "{PROVIDER_PATH_PREFIX}{}{rest}{search}",
            encode_uri_component(&current)
        )
    }
}

/// Clones `headers` without `content-length`, so forwarded edited requests are re-framed cleanly.
#[must_use]
pub fn without_content_length(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        if name != CONTENT_LENGTH {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

/// Returns the declared `content-length` as a non-negative integer, or `None` when absent or
/// non-numeric (matching JS `Number(declared)` comparisons where `NaN` evaluates false for `>` and `<=`).
#[must_use]
pub fn declared_length(headers: &HeaderMap) -> Option<usize> {
    let mut all = headers.get_all(CONTENT_LENGTH).iter();
    let first = all.next()?;
    if all.next().is_some() {
        return None;
    }
    first.to_str().ok()?.trim().parse::<usize>().ok()
}

/// Error message for a 413 Messages request body exceeding `limit_bytes`.
#[must_use]
pub fn body_too_large_message(limit_bytes: usize, provider: Option<&str>) -> String {
    let bytes_per_mib = 1024.0 * 1024.0;
    let mib = (limit_bytes as f64) / bytes_per_mib;
    let rounded = (mib * 100.0).round() / 100.0;
    let mib_text = js_number_string(rounded);
    let prefix = provider.map_or_else(String::new, |p| format!("provider \"{p}\": "));
    format!(
        "{prefix}the request body is larger than the limit for a Messages request, {limit_bytes} bytes ({mib_text} MiB); send a smaller body"
    )
}

/// Returns `true` for `POST` to `/v1/messages` or `/v1/messages/count_tokens` (including under
/// `/providers/<name>/...`).
#[must_use]
pub fn is_messages_request(method: &Method, pathname: &str) -> bool {
    *method == Method::POST
        && (pathname.ends_with("/v1/messages") || pathname.ends_with("/v1/messages/count_tokens"))
}

/// Returns `true` for `/v1/messages` or `/v1/messages/*` inference calls.
#[must_use]
pub fn is_messages_inference_path(pathname: &str) -> bool {
    pathname == "/v1/messages" || pathname.starts_with("/v1/messages/")
}

fn content_codings(headers: &HeaderMap) -> Vec<String> {
    let mut codings = Vec::new();
    for val in headers.get_all(CONTENT_ENCODING) {
        if let Ok(text) = val.to_str() {
            for part in text.split(',') {
                let trimmed = part.trim();
                if !trimmed.is_empty() {
                    codings.push(trimmed.to_owned());
                }
            }
        }
    }
    codings
}

/// Returns `true` when `content-encoding` contains any coding other than `"identity"`.
#[must_use]
pub fn is_encoded(headers: &HeaderMap) -> bool {
    content_codings(headers)
        .iter()
        .any(|c| !c.eq_ignore_ascii_case("identity"))
}

/// Error message for a 415 response rejecting a compressed Messages request body.
#[must_use]
pub fn encoded_request_message(headers: &HeaderMap, provider: Option<&str>) -> Option<String> {
    if !is_encoded(headers) {
        return None;
    }
    let codings: Vec<String> = content_codings(headers)
        .iter()
        .map(|c| quoted_for_log(c))
        .collect();
    let prefix = provider.map_or_else(String::new, |p| format!("provider \"{p}\": "));
    Some(format!(
        "{prefix}the request body is encoded (Content-Encoding: {}), and the model it names cannot be read from an encoded body; send it unencoded",
        codings.join(", ")
    ))
}

/// Extracts Claude Code's request class (`main`, `subagent`, `workflow`, `compaction`,
/// `auxiliary`, `side_reply`, `unknown`) with `x-claude-code-agent-id` coercion matching
/// `requestClassOf` in `src/frontdoor/mainLoopRoute.ts`.
#[must_use]
pub fn request_class_of(headers: &HeaderMap) -> Option<String> {
    let has_agent_id =
        internal_header_value(headers, CLIENT_AGENT_ID_HEADER).is_some_and(|v| !v.is_empty());
    let Some(value) = internal_header_value(headers, CLIENT_REQUEST_CLASS_HEADER) else {
        return has_agent_id.then(|| "subagent".to_owned());
    };
    let stated = if VALID_REQUEST_CLASSES.contains(&value.as_str()) {
        value
    } else {
        "unknown".to_owned()
    };
    if has_agent_id && stated == "main" {
        Some("subagent".to_owned())
    } else {
        Some(stated)
    }
}

/// Dynamic model-choice attribution reported by routers or translators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    pub requested: String,
    pub providers: Vec<String>,
}

/// Incoming routed HTTP request passed to routes and the headroom hop.
pub struct RoutedRequest {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: BoxBody,
    pub abort: watch::Receiver<bool>,
    pub session: SessionIdentity,
    pub door_scoped: bool,
}

impl std::fmt::Debug for RoutedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutedRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("door_scoped", &self.door_scoped)
            .finish_non_exhaustive()
    }
}

/// Streaming response sink observed by middleware before headers reach the socket.
pub trait RoutedResponse: Send + Sync {
    fn headers_sent(&self) -> bool;
    fn start(&self, status: u16, headers: BTreeMap<String, String>);
    fn flush(&self);
    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    fn destroy(&self);
    fn note_model_choice(&self, _choice: ModelChoice) {}
}

/// Pluggable destination route served by the front-door pipeline.
pub trait FrontDoorRoute: Send + Sync {
    fn name(&self) -> &str;
    fn headroom_eligible(&self) -> bool;
    fn headroom_upstream(&self) -> Option<&str>;
    fn observe_dispatch(&self, _request: &RoutedRequest) -> Result<(), String> {
        Ok(())
    }
    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// Transform callback invoked on bounded buffered responses (e.g. `GET /v1/mcp_servers`).
pub type ResponseTransformFn = Arc<
    dyn Fn(
            u16,
            BTreeMap<String, String>,
            String,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

struct BufferState {
    status: u16,
    headers: BTreeMap<String, String>,
    started: bool,
    chunks: Vec<u8>,
}

/// [`RoutedResponse`] wrapper holding the entire body in memory until `end()`, applying an async
/// transform and recomputing `content-length` before writing to `inner` (`bufferingRoutedResponse`).
pub struct BufferingRoutedResponse {
    inner: Arc<dyn RoutedResponse>,
    transform: ResponseTransformFn,
    state: Mutex<BufferState>,
}

impl std::fmt::Debug for BufferingRoutedResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferingRoutedResponse")
            .finish_non_exhaustive()
    }
}

impl BufferingRoutedResponse {
    #[must_use]
    pub fn new(inner: Arc<dyn RoutedResponse>, transform: ResponseTransformFn) -> Self {
        Self {
            inner,
            transform,
            state: Mutex::new(BufferState {
                status: 0,
                headers: BTreeMap::new(),
                started: false,
                chunks: Vec::new(),
            }),
        }
    }
}

impl RoutedResponse for BufferingRoutedResponse {
    fn headers_sent(&self) -> bool {
        self.inner.headers_sent()
    }

    fn start(&self, status: u16, headers: BTreeMap<String, String>) {
        if let Ok(mut g) = self.state.lock() {
            g.status = status;
            g.headers = headers;
            g.started = true;
        }
    }

    fn flush(&self) {}

    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        if let Ok(mut g) = self.state.lock() {
            g.chunks.extend_from_slice(&chunk);
        }
        Box::pin(async {})
    }

    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {
            let snapshot = {
                let Ok(mut g) = self.state.lock() else {
                    self.inner.destroy();
                    return;
                };
                if !g.started {
                    None
                } else {
                    let bytes = std::mem::take(&mut g.chunks);
                    Some((g.status, g.headers.clone(), bytes))
                }
            };
            let Some((status, mut headers, bytes)) = snapshot else {
                self.inner.end().await;
                return;
            };
            let body_text = String::from_utf8_lossy(&bytes).into_owned();
            match (self.transform)(status, headers.clone(), body_text).await {
                Ok(transformed) => {
                    headers.retain(|k, _| !k.eq_ignore_ascii_case("content-length"));
                    headers.insert("content-length".to_owned(), transformed.len().to_string());
                    self.inner.start(status, headers);
                    self.inner.write(Bytes::from(transformed)).await;
                    self.inner.end().await;
                }
                Err(_) => {
                    self.inner.destroy();
                }
            }
        })
    }

    fn destroy(&self) {
        self.inner.destroy();
    }

    fn note_model_choice(&self, choice: ModelChoice) {
        self.inner.note_model_choice(choice);
    }
}

/// Builds an Anthropic-shaped error JSON payload (`{ "type": "error", "error": { "type": ..., "message": ... } }`).
#[must_use]
pub fn error_body(status: u16, message: &str) -> String {
    let err_type = match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        _ => "api_error",
    };
    serde_json::json!({
        "type": "error",
        "error": {
            "type": err_type,
            "message": message,
        }
    })
    .to_string()
}

/// Inserts or replaces a header in a `HeaderMap` cleanly.
pub fn insert_header_str(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let (Ok(hn), Ok(hv)) = (
        http::header::HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        headers.insert(hn, hv);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::HeaderName;

    #[test]
    fn identify_request_strips_all_internal_headers_and_extracts_session() {
        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_static(IDENTITY_HEADER),
            HeaderValue::from_static("id-1"),
        );
        h.insert(
            HeaderName::from_static(SESSION_HEADER),
            HeaderValue::from_static("sess-1"),
        );
        h.insert(
            HeaderName::from_static(PROVIDER_HEADER),
            HeaderValue::from_static("z.ai"),
        );
        h.insert(
            HeaderName::from_static(HEADROOM_FLAG_HEADER),
            HeaderValue::from_static("1"),
        );
        h.insert(
            HeaderName::from_static(SELF_HOSTED_HEADER),
            HeaderValue::from_static("1"),
        );
        h.insert(
            HeaderName::from_static("x-headroom-session-id"),
            HeaderValue::from_static("evil"),
        );
        h.insert(
            HeaderName::from_static(HEADROOM_BASE_URL_HEADER),
            HeaderValue::from_static("http://evil"),
        );
        h.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_static("Bearer ok"),
        );

        let res = identify_request(&h);
        assert_eq!(res.session.identity.as_deref(), Some("id-1"));
        assert_eq!(res.session.session_id.as_deref(), Some("sess-1"));
        assert_eq!(res.session.provider.as_deref(), Some("z.ai"));
        assert!(res.session.headroom);
        assert!(res.session.self_hosted);
        assert_eq!(res.forwardable_headers.len(), 1);
        assert_eq!(
            res.forwardable_headers.get("authorization").unwrap(),
            "Bearer ok"
        );
    }

    #[test]
    fn path_canonical_and_encoding_and_request_class_helpers_match_ts() {
        let rewritten = with_canonical_provider_target(
            "/providers/old%20name/v1/messages?beta=true",
            &|name| {
                if name == "old name" {
                    "new/name".to_owned()
                } else {
                    name.to_owned()
                }
            },
        );
        assert_eq!(rewritten, "/providers/new%2Fname/v1/messages?beta=true");
        assert!(is_messages_request(
            &Method::POST,
            "/providers/x/v1/messages"
        ));
        assert!(is_messages_request(
            &Method::POST,
            "/v1/messages/count_tokens"
        ));
        assert!(!is_messages_request(&Method::GET, "/v1/messages"));

        let mut hdr = HeaderMap::new();
        hdr.insert(CONTENT_ENCODING, HeaderValue::from_static("identity, gzip"));
        assert!(is_encoded(&hdr));
        assert!(
            encoded_request_message(&hdr, Some("p"))
                .unwrap()
                .contains("\"gzip\"")
        );

        let mut rc = HeaderMap::new();
        rc.insert(
            HeaderName::from_static(CLIENT_AGENT_ID_HEADER),
            HeaderValue::from_static("a1"),
        );
        rc.insert(
            HeaderName::from_static(CLIENT_REQUEST_CLASS_HEADER),
            HeaderValue::from_static("main"),
        );
        assert_eq!(request_class_of(&rc).as_deref(), Some("subagent"));
        rc.remove(CLIENT_REQUEST_CLASS_HEADER);
        assert_eq!(request_class_of(&rc).as_deref(), Some("subagent"));
        rc.insert(
            HeaderName::from_static(CLIENT_REQUEST_CLASS_HEADER),
            HeaderValue::from_static("weird"),
        );
        assert_eq!(request_class_of(&rc).as_deref(), Some("unknown"));
    }
}
