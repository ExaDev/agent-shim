//! TLS CA-pinned HTTP client for the front door's oRPC/REST control plane and
//! bespoke Remote Control routes (`src/frontdoor/doorClient.ts`, `rcApi.ts`,
//! and `rcControl.ts`).

use std::fmt;
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_shim_core::door_api_shapes::RC_SESSION_COMMAND_MAX_WAIT_MS;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::http_client::{BoxBody, HttpTarget, PooledHttpClient, empty_body, full_body};
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};

use crate::control_api::{CONTROL_PATH_PREFIX, RC_OPENAPI_DOC_PATH, RC_ORPC_PATH_PREFIX};
use crate::state::{DoorFs, read_front_door_state};

/// Default timeout matching `COMPACT_TIMEOUT_MS` (15 minutes) for session-bound verbs.
pub const COMPACT_TIMEOUT_MS: u64 = 900_000;
/// Default response-header wait budget for ordinary control procedures (`300s`).
pub const DEFAULT_HEADERS_TIMEOUT_MS: u64 = 300_000;

/// Session-bound RPC procedure paths that wait on a supervised session's turn/goal/compaction.
pub const SESSION_COMMAND_PROCEDURES: [&str; 6] = [
    "rc/goalGet",
    "rc/goalSet",
    "rc/goalClear",
    "rc/compact",
    "rc/compactWithInstructions",
    "rc/turn",
];

/// Computes the response-header timeout in milliseconds for an RPC request, matching
/// `headersTimeoutOf` in `src/frontdoor/rcApi.ts`: ordinary procedures use
/// [`DEFAULT_HEADERS_TIMEOUT_MS`], while session-command verbs get `waitMs + DEFAULT_HEADERS_TIMEOUT_MS`
/// (defaulting to `COMPACT_TIMEOUT_MS + DEFAULT_HEADERS_TIMEOUT_MS`), capped at
/// [`RC_SESSION_COMMAND_MAX_WAIT_MS`].
#[must_use]
pub fn headers_timeout_of(url_or_path: &str, body: Option<&[u8]>) -> u64 {
    let matches_session_cmd = SESSION_COMMAND_PROCEDURES
        .iter()
        .any(|proc_name| url_or_path.ends_with(&format!("{RC_ORPC_PATH_PREFIX}/{proc_name}")));
    if !matches_session_cmd {
        return DEFAULT_HEADERS_TIMEOUT_MS;
    }
    let wait_ms = body
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .and_then(|parsed| {
            let w = parsed.get("json")?.get("waitMs")?;
            w.as_u64().or_else(|| {
                w.as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .map(|n| n as u64)
            })
        })
        .unwrap_or(COMPACT_TIMEOUT_MS);
    wait_ms
        .saturating_add(DEFAULT_HEADERS_TIMEOUT_MS)
        .min(RC_SESSION_COMMAND_MAX_WAIT_MS)
}

/// Control material needed to open an authenticated CA-pinned client to the front door.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontDoorControlMaterial {
    pub port: u16,
    pub ca: String,
    pub token: String,
}

/// Errors raised when opening or calling [`DoorClient`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontDoorClientError {
    NotServing,
    ControlMaterial(String),
    Transport(String),
    Protocol(String),
    Rpc {
        code: String,
        status: u16,
        message: String,
        data: Option<Value>,
    },
}

impl fmt::Display for FrontDoorClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotServing => f.write_str(
                "the front door is not serving: Remote Control sessions are observed only while it runs, so start a session through the door first",
            ),
            Self::ControlMaterial(msg)
            | Self::Transport(msg)
            | Self::Protocol(msg) => f.write_str(msg),
            Self::Rpc { code, message, .. } => write!(f, "{code}: {message}"),
        }
    }
}

impl std::error::Error for FrontDoorClientError {}

/// Reads the serving front door's port, CA PEM, and control token from `paths`
/// (`readFrontDoorControlMaterial`).
///
/// # Errors
///
/// Returns `NotServing` if `frontdoor/state.json` names no listening port, or
/// `ControlMaterial` if the CA certificate or control token file is missing/empty.
pub fn read_front_door_control_material(
    fs: &dyn DoorFs,
    paths: &LayoutPaths,
    purpose: &str,
) -> Result<FrontDoorControlMaterial, FrontDoorClientError> {
    let state = read_front_door_state(fs, Path::new(&paths.frontdoor_state_file), false)
        .ok()
        .flatten();
    let Some(port) = state.and_then(|s| s.port) else {
        return Err(FrontDoorClientError::NotServing);
    };
    let ca = fs
        .read_file_utf8(Path::new(&paths.frontdoor_ca_cert_file))
        .map_err(|err| {
            FrontDoorClientError::ControlMaterial(format!(
                "the front door's CA certificate could not be read at {}: {err}",
                paths.frontdoor_ca_cert_file
            ))
        })?
        .ok_or_else(|| {
            FrontDoorClientError::ControlMaterial(format!(
                "the front door's CA certificate is missing at {}, so {purpose} cannot be authenticated",
                paths.frontdoor_ca_cert_file
            ))
        })?;
    let token = fs
        .read_file_utf8(Path::new(&paths.frontdoor_control_token_file))
        .map_err(|err| {
            FrontDoorClientError::ControlMaterial(format!(
                "the serving front door's control token could not be read at {}: {err}",
                paths.frontdoor_control_token_file
            ))
        })?
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            FrontDoorClientError::ControlMaterial(format!(
                "the serving front door's control token is missing at {}",
                paths.frontdoor_control_token_file
            ))
        })?;
    Ok(FrontDoorControlMaterial { port, ca, token })
}

/// Single event received over [`DoorSseStream`].
#[derive(Clone, Debug, PartialEq)]
pub struct DoorSseEvent {
    pub id: Option<String>,
    pub event: Option<String>,
    pub data: Value,
}

/// Incremental SSE frame reader over a streaming RPC or REST response body.
pub struct DoorSseStream {
    body: BoxBody,
    buf: Vec<u8>,
    finished: bool,
}

impl DoorSseStream {
    /// Reads the next complete SSE event frame (`id`, `event`, parsed JSON `data`), or
    /// `Ok(None)` at clean EOF.
    ///
    /// # Errors
    ///
    /// Returns [`FrontDoorClientError::Rpc`] if the server emits an `event: error` frame,
    /// or [`FrontDoorClientError::Transport`]/[`Protocol`] on framing errors.
    pub async fn next_event(&mut self) -> Result<Option<DoorSseEvent>, FrontDoorClientError> {
        loop {
            if let Some(frame_bytes) = take_sse_frame(&mut self.buf) {
                if let Some(ev) = parse_sse_frame(&frame_bytes)? {
                    return Ok(Some(ev));
                }
                continue;
            }
            if self.finished {
                if !self.buf.iter().all(u8::is_ascii_whitespace) {
                    let rem = std::mem::take(&mut self.buf);
                    if let Some(ev) = parse_sse_frame(&rem)? {
                        return Ok(Some(ev));
                    }
                }
                return Ok(None);
            }
            match self.body.frame().await {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        self.buf.extend_from_slice(data);
                    }
                }
                Some(Err(err)) => {
                    return Err(FrontDoorClientError::Transport(err.to_string()));
                }
                None => {
                    self.finished = true;
                }
            }
        }
    }
}

fn take_sse_frame(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    // Handle both \n\n and \r\n\r\n delimiters.
    let lf = buf.windows(2).position(|w| w == b"\n\n");
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n");
    let (pos, delim_len) = match (lf, crlf) {
        (Some(a), Some(b)) => {
            if a < b {
                (a, 2)
            } else {
                (b, 4)
            }
        }
        (Some(a), None) => (a, 2),
        (None, Some(b)) => (b, 4),
        (None, None) => return None,
    };
    let mut frame: Vec<u8> = buf.drain(..pos + delim_len).collect();
    frame.truncate(pos);
    Some(frame)
}

fn parse_sse_frame(raw: &[u8]) -> Result<Option<DoorSseEvent>, FrontDoorClientError> {
    let text = String::from_utf8_lossy(raw);
    let mut id: Option<String> = None;
    let mut event: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("id:") {
            id = Some(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
        } else if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
        }
    }
    if data_lines.is_empty() {
        return Ok(None);
    }
    let joined = data_lines.join("\n");
    let parsed: Value = serde_json::from_str(&joined).map_err(|err| {
        FrontDoorClientError::Protocol(format!("invalid JSON in SSE data frame: {err}"))
    })?;
    let unwrapped = parsed
        .as_object()
        .and_then(|o| (o.len() == 1).then(|| o.get("json")).flatten().cloned())
        .unwrap_or(parsed);
    if event.as_deref() == Some("error") {
        let code = unwrapped
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("INTERNAL_SERVER_ERROR")
            .to_owned();
        let status = unwrapped
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(500);
        let message = unwrapped
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("stream error")
            .to_owned();
        let data = unwrapped.get("data").cloned();
        return Err(FrontDoorClientError::Rpc {
            code,
            status,
            message,
            data,
        });
    }
    Ok(Some(DoorSseEvent {
        id,
        event,
        data: unwrapped,
    }))
}

/// The longest text of an unreadable error response that is used as its message.
const INFERRED_MESSAGE_MAX_CHARS: usize = 256;

/// The error a refused call's response holds, as the oRPC client reads it: the door's error object when the body is one, else a message inferred from the body or the status, under no code.
fn rpc_error_from_body(status: StatusCode, body: &[u8]) -> FrontDoorClientError {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let error = parsed
        .as_ref()
        .map(|value| value.get("json").unwrap_or(value))
        .and_then(Value::as_object)
        .filter(|object| {
            object
                .keys()
                .all(|key| ["defined", "code", "message", "data"].contains(&key.as_str()))
        });
    if let Some(error) = error
        && let Some(code) = error.get("code").and_then(Value::as_str)
        && let Some(message) = error.get("message").and_then(Value::as_str)
    {
        return FrontDoorClientError::Rpc {
            code: code.to_owned(),
            status: status.as_u16(),
            message: message.to_owned(),
            data: error.get("data").cloned(),
        };
    }
    let candidate = match &parsed {
        Some(value) => value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned),
        None => Some(String::from_utf8_lossy(body).into_owned()),
    };
    FrontDoorClientError::Protocol(
        candidate
            .filter(|text| {
                !text.is_empty() && text.encode_utf16().count() <= INFERRED_MESSAGE_MAX_CHARS
            })
            .unwrap_or_else(|| status_message(status)),
    )
}

/// The name of the error code a status stands for, in words.
fn status_message(status: StatusCode) -> String {
    let words = match status.as_u16() {
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Supported",
        406 => "Not Acceptable",
        408 => "Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Content",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        499 => "Client Closed Request",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Malformed oRPC Response",
    };
    words.to_owned()
}

/// CA-pinned HTTPS client speaking the serving front door's oRPC/REST/OpenAPI/RC control APIs.
#[derive(Clone)]
pub struct DoorClient {
    port: u16,
    token: String,
    target: HttpTarget,
    http: Arc<PooledHttpClient>,
}

impl DoorClient {
    /// Constructs a [`DoorClient`] pinned to `ca_pem` on `127.0.0.1:port`.
    #[must_use]
    pub fn new(port: u16, ca_pem: String, token: String) -> Self {
        let target = HttpTarget {
            host: "127.0.0.1".to_owned(),
            port,
            tls: true,
            servername: None,
            extra_ca_pems: vec![ca_pem],
            ca_only: true,
            reject_unauthorized: true,
        };
        let dialer = DoorDialer::new(
            Arc::new(SourcePortRange::default_door_range()),
            Arc::new(DoorLookup::with_custom_resolver(|_| async {
                Ok(vec![Ipv4Addr::LOCALHOST])
            })),
        );
        Self {
            port,
            token,
            target,
            http: Arc::new(PooledHttpClient::new(Arc::new(dialer))),
        }
    }

    /// Reads the serving front door's state, CA certificate, and control token from `paths`
    /// and opens a pinned [`DoorClient`].
    ///
    /// # Errors
    ///
    /// Returns [`FrontDoorClientError`] if the door is not serving or control material is missing.
    pub fn from_state(fs: &dyn DoorFs, paths: &LayoutPaths) -> Result<Self, FrontDoorClientError> {
        let mat = read_front_door_control_material(fs, paths, "its typed API")?;
        Ok(Self::new(mat.port, mat.ca, mat.token))
    }

    /// Bound loopback port this client targets.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    async fn send_request(
        &self,
        method: Method,
        path_and_query: &str,
        body_bytes: Option<Bytes>,
        extra_headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<http::Response<BoxBody>, FrontDoorClientError> {
        let mut builder = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(AUTHORIZATION, format!("Bearer {}", self.token));
        for &(k, v) in extra_headers {
            builder = builder.header(k, v);
        }
        let body = if let Some(bytes) = body_bytes {
            builder = builder
                .header(CONTENT_TYPE, "application/json")
                .header(CONTENT_LENGTH, bytes.len().to_string());
            full_body(bytes)
        } else {
            empty_body()
        };
        let req = builder
            .body(body)
            .map_err(|err| FrontDoorClientError::Protocol(err.to_string()))?;
        tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            self.http.send(&self.target, req),
        )
        .await
        .map_err(|_| {
            FrontDoorClientError::Transport(format!(
                "timed out waiting {timeout_ms} ms for headers on {path_and_query}"
            ))
        })?
        .map_err(|err| FrontDoorClientError::Transport(err.to_string()))
    }

    /// Calls an oRPC procedure by `procedure_path` (e.g. `"config/identity/add"`, `"rc/list"`).
    ///
    /// # Errors
    ///
    /// Returns `Rpc` for structured API errors (`BAD_REQUEST`, `NOT_FOUND`, `CONFLICT`, etc.)
    /// or `Transport` / `Protocol` on network/JSON errors.
    pub async fn call_rpc(
        &self,
        procedure_path: &str,
        input: Option<&Value>,
    ) -> Result<Value, FrontDoorClientError> {
        let url_path = format!("{RC_ORPC_PATH_PREFIX}/{procedure_path}");
        // No input leaves `json` out, which the door reads as `undefined`; a `null` there is an input.
        let envelope = input.map_or_else(|| json!({}), |input| json!({ "json": input }));
        let wire_body = Bytes::from(envelope.to_string());
        let timeout_ms = headers_timeout_of(&url_path, Some(&wire_body));
        let resp = self
            .send_request(Method::POST, &url_path, Some(wire_body), &[], timeout_ms)
            .await?;
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| FrontDoorClientError::Transport(err.to_string()))?
            .to_bytes();
        if status != StatusCode::OK {
            return Err(rpc_error_from_body(status, &bytes));
        }
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|err| FrontDoorClientError::Protocol(format!("invalid JSON output: {err}")))?;
        Ok(parsed.get("json").cloned().unwrap_or(parsed))
    }

    /// Opens a streaming SSE RPC subscription (`events/subscribe`, `rc/subscribe`, `rcSessions/events`).
    ///
    /// # Errors
    ///
    /// Returns [`FrontDoorClientError::Rpc`] (such as `410 GONE` with `data.head` on expired cursors)
    /// when the handshake fails before streaming starts.
    pub async fn subscribe_rpc_sse(
        &self,
        procedure_path: &str,
        input: Option<&Value>,
        last_event_id: Option<&str>,
    ) -> Result<DoorSseStream, FrontDoorClientError> {
        let url_path = format!("{RC_ORPC_PATH_PREFIX}/{procedure_path}");
        // No input leaves `json` out, which the door reads as `undefined`; a `null` there is an input.
        let envelope = input.map_or_else(|| json!({}), |input| json!({ "json": input }));
        let wire_body = Bytes::from(envelope.to_string());
        let extra: Vec<(&str, &str)> = last_event_id
            .map(|id| vec![("last-event-id", id)])
            .unwrap_or_default();
        let resp = self
            .send_request(
                Method::POST,
                &url_path,
                Some(wire_body),
                &extra,
                DEFAULT_HEADERS_TIMEOUT_MS,
            )
            .await?;
        let status = resp.status();
        if status != StatusCode::OK {
            let bytes = resp
                .into_body()
                .collect()
                .await
                .map_err(|err| FrontDoorClientError::Transport(err.to_string()))?
                .to_bytes();
            return Err(rpc_error_from_body(status, &bytes));
        }
        Ok(DoorSseStream {
            body: resp.into_body(),
            buf: Vec::new(),
            finished: false,
        })
    }

    /// Fetches `/__agent-shim/orpc/openapi.json`.
    ///
    /// # Errors
    ///
    /// Refuses with [`FrontDoorClientError`] if authentication fails or TLS rejects the peer.
    pub async fn fetch_openapi(&self) -> Result<Value, FrontDoorClientError> {
        let url_path = format!("{RC_ORPC_PATH_PREFIX}{RC_OPENAPI_DOC_PATH}");
        let resp = self
            .send_request(
                Method::GET,
                &url_path,
                None,
                &[],
                DEFAULT_HEADERS_TIMEOUT_MS,
            )
            .await?;
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| FrontDoorClientError::Transport(err.to_string()))?
            .to_bytes();
        if status != StatusCode::OK {
            return Err(FrontDoorClientError::Protocol(format!(
                "the front door refused its OpenAPI document with HTTP {}",
                status.as_u16()
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|err| FrontDoorClientError::Protocol(format!("invalid OpenAPI JSON: {err}")))
    }

    /// Performs an authenticated REST call under `/__agent-shim/orpc` (e.g. `"/rest/rc/sessions"`).
    ///
    /// # Errors
    ///
    /// Returns transport/protocol errors when the HTTP request fails.
    pub async fn call_rest(
        &self,
        method: Method,
        rest_path: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value), FrontDoorClientError> {
        let full_path = format!("{RC_ORPC_PATH_PREFIX}{rest_path}");
        let bytes = body.map(|v| Bytes::from(v.to_string()));
        let resp = self
            .send_request(method, &full_path, bytes, &[], DEFAULT_HEADERS_TIMEOUT_MS)
            .await?;
        let status = resp.status();
        let raw = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| FrontDoorClientError::Transport(err.to_string()))?
            .to_bytes();
        let parsed = serde_json::from_slice(&raw)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()));
        Ok((status, parsed))
    }

    /// Calls a bespoke route under `/__agent-shim/rc` and returns its body as written, which a refusal quotes back. `body` is sent exactly as given.
    ///
    /// # Errors
    ///
    /// Returns transport errors when the HTTP request fails.
    pub async fn call_rc_control_text(
        &self,
        method: Method,
        sub_path: &str,
        body: Option<String>,
    ) -> Result<(StatusCode, String), FrontDoorClientError> {
        let full_path = format!("{CONTROL_PATH_PREFIX}{sub_path}");
        let resp = self
            .send_request(
                method,
                &full_path,
                body.map(Bytes::from),
                &[],
                DEFAULT_HEADERS_TIMEOUT_MS,
            )
            .await?;
        let status = resp.status();
        let raw = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| FrontDoorClientError::Transport(err.to_string()))?
            .to_bytes();
        Ok((status, String::from_utf8_lossy(&raw).into_owned()))
    }

    /// Calls a bespoke route under `/__agent-shim/rc` (e.g. `"/sessions"`, `"/inject"`).
    ///
    /// # Errors
    ///
    /// Returns transport/protocol errors when the HTTP request fails.
    pub async fn call_rc_control(
        &self,
        method: Method,
        sub_path: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value), FrontDoorClientError> {
        let full_path = format!("{CONTROL_PATH_PREFIX}{sub_path}");
        let bytes = body.map(|v| Bytes::from(v.to_string()));
        let resp = self
            .send_request(method, &full_path, bytes, &[], DEFAULT_HEADERS_TIMEOUT_MS)
            .await?;
        let status = resp.status();
        let raw = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| FrontDoorClientError::Transport(err.to_string()))?
            .to_bytes();
        let parsed = serde_json::from_slice(&raw)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()));
        Ok((status, parsed))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::state::{FRONT_DOOR_PROTOCOL, FrontDoorState, RealDoorFs, write_front_door_state};

    use super::*;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "agent-shim-door-client-{label}-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn headers_timeout_matches_ts_contract() {
        assert_eq!(
            headers_timeout_of("/__agent-shim/orpc/rc/list", None),
            DEFAULT_HEADERS_TIMEOUT_MS
        );
        assert_eq!(
            headers_timeout_of(
                "/__agent-shim/orpc/rc/send",
                Some(br#"{"json":{"session":"s","text":"/compact"}}"#)
            ),
            DEFAULT_HEADERS_TIMEOUT_MS
        );
        assert_eq!(
            headers_timeout_of("/other/prefix/rc/compact", None),
            DEFAULT_HEADERS_TIMEOUT_MS
        );

        for proc_name in SESSION_COMMAND_PROCEDURES {
            let path = format!("{RC_ORPC_PATH_PREFIX}/{proc_name}");
            assert_eq!(
                headers_timeout_of(&path, None),
                COMPACT_TIMEOUT_MS + DEFAULT_HEADERS_TIMEOUT_MS,
                "default session timeout for {proc_name}"
            );
            assert_eq!(
                headers_timeout_of(&path, Some(br#"{"json":{"waitMs":60000}}"#)),
                60_000 + DEFAULT_HEADERS_TIMEOUT_MS,
                "explicit waitMs timeout for {proc_name}"
            );
            assert_eq!(
                headers_timeout_of(&path, Some(br#"{"json":{"waitMs":99999999999}}"#)),
                RC_SESSION_COMMAND_MAX_WAIT_MS,
                "capped timeout for {proc_name}"
            );
        }
    }

    #[test]
    fn read_front_door_control_material_validates_state_ca_and_token() {
        let temp = TempDir::new("material");
        let paths = LayoutPaths::build(&temp.path.to_string_lossy());
        let fs = RealDoorFs;

        assert!(matches!(
            read_front_door_control_material(&fs, &paths, "its typed API"),
            Err(FrontDoorClientError::NotServing)
        ));

        let no_port_state = FrontDoorState {
            protocol: Some(FRONT_DOOR_PROTOCOL),
            supervisor_pid: Some(std::process::id()),
            port: None,
            last_port: None,
            connect_port: None,
            last_connect_port: None,
            direct_port: None,
            last_direct_port: None,
            last_error: None,
        };
        write_front_door_state(&fs, Path::new(&paths.frontdoor_state_file), &no_port_state)
            .expect("write state without port");
        assert!(matches!(
            read_front_door_control_material(&fs, &paths, "its typed API"),
            Err(FrontDoorClientError::NotServing)
        ));

        let serving_state = FrontDoorState {
            protocol: Some(FRONT_DOOR_PROTOCOL),
            supervisor_pid: Some(std::process::id()),
            port: Some(45_678),
            last_port: Some(45_678),
            connect_port: Some(45_679),
            last_connect_port: Some(45_679),
            direct_port: Some(45_680),
            last_direct_port: Some(45_680),
            last_error: None,
        };
        write_front_door_state(&fs, Path::new(&paths.frontdoor_state_file), &serving_state)
            .expect("write serving state");

        assert!(matches!(
            read_front_door_control_material(&fs, &paths, "its typed API"),
            Err(FrontDoorClientError::ControlMaterial(_))
        ));

        let ca_path = Path::new(&paths.frontdoor_ca_cert_file);
        if let Some(parent) = ca_path.parent() {
            fs.mkdirp(parent).expect("ca dir");
        }
        fs.write_file_private(
            ca_path,
            "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----\n",
        )
        .expect("write ca");

        assert!(matches!(
            read_front_door_control_material(&fs, &paths, "its typed API"),
            Err(FrontDoorClientError::ControlMaterial(_))
        ));

        let token_path = Path::new(&paths.frontdoor_control_token_file);
        fs.write_file_private(token_path, "   \n")
            .expect("write blank token");
        assert!(matches!(
            read_front_door_control_material(&fs, &paths, "its typed API"),
            Err(FrontDoorClientError::ControlMaterial(_))
        ));

        fs.write_file_private(token_path, "control-secret-tok\n")
            .expect("write token");
        let mat =
            read_front_door_control_material(&fs, &paths, "its typed API").expect("valid material");
        assert_eq!(mat.port, 45_678);
        assert!(mat.ca.contains("BEGIN CERTIFICATE"));
        assert_eq!(mat.token, "control-secret-tok");
    }

    #[test]
    fn rpc_error_from_body_unwraps_rpc_and_rest_envelopes() {
        let rpc_body = br#"{"json":{"code":"BAD_REQUEST","message":"nope","data":{"k":1}}}"#;
        assert_eq!(
            rpc_error_from_body(StatusCode::BAD_REQUEST, rpc_body),
            FrontDoorClientError::Rpc {
                code: "BAD_REQUEST".to_owned(),
                status: 400,
                message: "nope".to_owned(),
                data: Some(serde_json::json!({ "k": 1 })),
            }
        );

        let rest_body = br#"{"code":"GONE","message":"expired","data":{"head":"g.2"}}"#;
        assert_eq!(
            rpc_error_from_body(StatusCode::GONE, rest_body),
            FrontDoorClientError::Rpc {
                code: "GONE".to_owned(),
                status: 410,
                message: "expired".to_owned(),
                data: Some(serde_json::json!({ "head": "g.2" })),
            }
        );

        // The client refuses an error object with a member it does not know and words the failure from the status.
        assert_eq!(
            rpc_error_from_body(
                StatusCode::NOT_FOUND,
                br#"{"json":{"code":"X","status":404,"message":"m"}}"#
            ),
            FrontDoorClientError::Protocol("Not Found".to_owned())
        );
    }
}
