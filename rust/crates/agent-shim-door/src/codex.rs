//! Codex OAuth (`auth.json`), Sign in with ChatGPT (PKCE / JWKS RS256 / token lifecycle),
//! `codex app-server` JSON-RPC client, upstream client, and Anthropic Messages translation mount
//! matching `src/codex/{auth,siwc,siwcStore,siwcLogin,appServer,realAppServer,upstream,route}.ts`
//! and `src/frontdoor/codexMount.ts`.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, watch};

use agent_shim_core::codex_core::anthropic::{is_count_tokens_request, parse_messages_request};
use agent_shim_core::codex_core::auth::{
    CODEX_OAUTH_CLIENT_ID, CODEX_TOKEN_URL, CodexCredentials, credentials_of_auth,
    merge_refreshed_tokens, parse_codex_auth_file, parse_token_grant, refresh_token_of_auth,
};
use agent_shim_core::codex_core::events::{
    CodexErrorDetail, SseJsonParser, parse_codex_error_envelope, parse_codex_event,
};
use agent_shim_core::codex_core::quota::{
    build_usage_snapshot, quota_headers, retry_after_seconds, unified_quota_headers,
};
use agent_shim_core::codex_core::relay::{CodexRelay, render_sse_frame};
use agent_shim_core::codex_core::translate::{CodexLogin, ResolvedCodexConfig, translate_request};
use agent_shim_core::doctor::checks::{SiwcFile, SiwcGrant, parse_siwc_file};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::sha256::{hex, sha256};
use agent_shim_host::dial_target_of;
use agent_shim_net::http_client::{
    BoxBody, HttpTarget, ListenSource, PooledHttpClient, empty_body, full_body,
};
use agent_shim_net::http_server::{HttpServerHandle, random_uuid_v4, start_http_server};
use agent_shim_net::x509::{decode_base64url, random_bytes, verify_rs256_jwk};

use crate::request_scan::{CappedBody, read_capped_body};
use crate::route::{FrontDoorRoute, RoutedRequest, RoutedResponse, parse_provider_path};
use crate::state::DoorFs;

/// ChatGPT's Codex Responses endpoint.
pub const CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
/// Overall ceiling on one Codex upstream HTTP exchange (300s).
pub const CODEX_UPSTREAM_TIMEOUT_MS: u64 = 300_000;
/// Deadline on response headers before retrying once on a fresh socket (15s).
pub const CODEX_HEADERS_TIMEOUT_MS: u64 = 15_000;
/// Refresh timeout for `CODEX_TOKEN_URL` (30s).
pub const CODEX_REFRESH_TIMEOUT_MS: u64 = 30_000;
/// Request body cap for Codex translation mounts (`64 MiB`).
pub const CODEX_MAX_BODY_BYTES: usize = 67_108_864;

/// Authorization endpoint for Sign in with ChatGPT.
pub const SIWC_AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
/// Token endpoint for Sign in with ChatGPT code exchange & refresh.
pub const SIWC_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
/// Revocation endpoint (RFC 7009) called during sign-out.
pub const SIWC_REVOKE_URL: &str = "https://auth.openai.com/api/accounts/oauth/revoke";
/// Required OIDC issuer claim.
pub const SIWC_ISSUER: &str = "https://auth.openai.com";
/// Issuer JWKS URI for RS256 ID-token signature verification.
pub const SIWC_JWKS_URL: &str = "https://auth.openai.com/.well-known/jwks.json";
/// Dynamic registration client id used on first sign-in.
pub const SIWC_DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
/// Audience resource URI requested from SIWC.
pub const SIWC_RESOURCE: &str = "https://api.openai.com/v1";
/// Public Responses API endpoint spent by SIWC grants.
pub const SIWC_RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
/// Required plan-spend scope.
pub const SIWC_PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// Loopback callback port registered by OpenAI's reference integration.
pub const SIWC_CALLBACK_PORT: u16 = 1455;
/// Loopback callback path.
pub const SIWC_CALLBACK_PATH: &str = "/auth/callback";
/// Random bytes for PKCE verifier, OAuth state, and OIDC nonce.
pub const SIWC_RANDOM_BYTES: usize = 32;
/// Proactive refresh margin ahead of SIWC expiry (`60_000 ms`).
pub const SIWC_REFRESH_MARGIN_MS: f64 = 60_000.0;
/// App-server protocol target version documented against `codex app-server`.
pub const CODEX_APP_SERVER_GENERATED_AGAINST: &str = "0.160.0";
/// App-server read timeout (`30_000 ms`).
pub const CODEX_APP_SERVER_TIMEOUT_MS: u64 = 30_000;

const SIWC_SCOPES: [&str; 6] = [
    "openid",
    "profile",
    "email",
    "offline_access",
    "resource.invoke",
    "chatgpt.tokens.use.direct",
];
const SIWC_AGENT_NAME: &str = "agent-shim";
const SIWC_LOGIN_TIMEOUT_MS: u64 = 300_000;
const SIWC_TOKEN_TIMEOUT_MS: u64 = 30_000;
/// What the browser shows once the redirect has landed.
const CALLBACK_PAGE: &str = "<!doctype html><meta charset=utf-8><title>Signed in</title><p>You can close this tab and return to the terminal.</p>";
/// How long closing the callback listener waits for the page to leave before cutting the connection.
const CALLBACK_DRAIN: Duration = Duration::from_secs(1);
/// Owner read and write only: the sign-in file holds the login's tokens.
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;
const REVOKE_TIMEOUT_MS: u64 = 30_000;
const SHUTDOWN_GRACE_MS: u64 = 5_000;
const ERROR_BODY_CHARS: usize = 300;
const UPSTREAM_DETAIL_CHARS: usize = 2000;
const UPSTREAM_LOG_DETAIL_CHARS: usize = 300;
const CHARS_PER_TOKEN: usize = 4;
const MS_PER_SECOND: f64 = 1_000.0;

// ---------------------------------------------------------------------------
// Transport-neutral HTTP fetch abstraction (PooledHttpClient + testable fakes)
// ---------------------------------------------------------------------------

/// Outbound HTTP request handed to [`UpstreamFetch`].
#[derive(Clone, Debug)]
pub struct UpstreamRequest {
    pub method: Method,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub timeout_ms: Option<u64>,
    pub abort: Option<watch::Receiver<bool>>,
}

/// Streaming HTTP response returned by [`UpstreamFetch`].
pub struct UpstreamResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: BoxBody,
}

impl std::fmt::Debug for UpstreamResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamResponse")
            .field("status", &self.status)
            .field("headers_len", &self.headers.len())
            .finish_non_exhaustive()
    }
}

impl UpstreamResponse {
    #[must_use]
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    #[must_use]
    pub fn from_bytes(status: u16, headers: BTreeMap<String, String>, bytes: Bytes) -> Self {
        Self {
            status,
            headers,
            body: full_body(bytes),
        }
    }

    /// Reads the entire response body as UTF-8 text.
    ///
    /// # Errors
    ///
    /// Returns an error string if reading the response body stream fails.
    pub async fn text(self) -> Result<String, String> {
        let collected = self
            .body
            .collect()
            .await
            .map_err(|e| format!("response body error: {e}"))?
            .to_bytes();
        Ok(String::from_utf8_lossy(&collected).into_owned())
    }

    /// Reads and parses the response body as JSON.
    ///
    /// # Errors
    ///
    /// Returns an error string if reading or JSON parsing fails.
    pub async fn json(self) -> Result<Value, String> {
        let raw = self.text().await?;
        serde_json::from_str(&raw).map_err(|e| format!("invalid JSON response: {e}"))
    }
}

/// Transport error distinguishing caller abort from connection/timeout failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    Aborted(String),
    Failed(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Aborted(msg) | Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for FetchError {}

/// Async HTTP transport interface for Codex upstream, OAuth token exchange, and JWKS fetches.
pub trait UpstreamFetch: Send + Sync {
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        init: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, FetchError>> + Send + 'a>>;
}

/// Production [`UpstreamFetch`] backed by [`PooledHttpClient`].
#[derive(Clone, Debug)]
pub struct PooledUpstreamFetch {
    client: Arc<PooledHttpClient>,
}

impl PooledUpstreamFetch {
    #[must_use]
    pub fn new(client: Arc<PooledHttpClient>) -> Self {
        Self { client }
    }
}

/// Parses an HTTP/HTTPS URL into an [`HttpTarget`] and path+query target string without the `url` crate.
pub(crate) fn http_target_and_path(raw_url: &str) -> Result<(HttpTarget, String), String> {
    let (host, port) = dial_target_of(raw_url)?;
    let tls = raw_url.to_ascii_lowercase().starts_with("https://");
    let target = if tls {
        HttpTarget::https(host, port)
    } else {
        HttpTarget::http(host, port)
    };
    let uri: Uri = raw_url
        .parse()
        .map_err(|err| format!("invalid URL {raw_url:?}: {err}"))?;
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |pq| pq.as_str().to_owned());
    Ok((target, path_and_query))
}

pub(crate) fn btreemap_from_hyper_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, val) in headers {
        if let Ok(s) = val.to_str() {
            let key = name.as_str().to_owned();
            out.entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(s);
                })
                .or_insert_with(|| s.to_owned());
        }
    }
    out
}

pub(crate) async fn wait_abort(abort: Option<watch::Receiver<bool>>) {
    let Some(mut rx) = abort else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl UpstreamFetch for PooledUpstreamFetch {
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        init: UpstreamRequest,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            if init.abort.as_ref().is_some_and(|rx| *rx.borrow()) {
                return Err(FetchError::Aborted("request aborted".to_owned()));
            }
            let (target, path_and_query) = http_target_and_path(url).map_err(FetchError::Failed)?;
            let mut req_builder = Request::builder().method(init.method).uri(path_and_query);
            for (k, v) in &init.headers {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    req_builder = req_builder.header(hn, hv);
                }
            }
            let body = match init.body {
                Some(text) if !text.is_empty() => full_body(text),
                _ => empty_body(),
            };
            let req = req_builder
                .body(body)
                .map_err(|err| FetchError::Failed(err.to_string()))?;

            let send_fut = self.client.send(&target, req);
            let timeout_dur = init.timeout_ms.map(Duration::from_millis);

            let resp = tokio::select! {
                biased;
                () = wait_abort(init.abort.clone()) => {
                    return Err(FetchError::Aborted("request aborted".to_owned()));
                }
                () = async {
                    match timeout_dur {
                        Some(d) => tokio::time::sleep(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    return Err(FetchError::Failed(format!(
                        "upstream request timed out after {}ms",
                        timeout_dur.map_or(0, |d| d.as_millis())
                    )));
                }
                res = send_fut => res.map_err(|err| FetchError::Failed(err.to_string()))?,
            };
            let status = resp.status().as_u16();
            let headers = btreemap_from_hyper_headers(resp.headers());
            Ok(UpstreamResponse {
                status,
                headers,
                body: resp.into_body(),
            })
        })
    }
}

// ---------------------------------------------------------------------------
// Shared encoding / URL / query helpers
// ---------------------------------------------------------------------------

pub(crate) fn encode_base64_url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((triple >> 6) & 0x3f) as usize]));
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(triple & 0x3f) as usize]));
        }
    }
    out
}

fn form_encode_component(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if byte == b' ' {
            out.push('+');
        } else if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'*') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[(byte >> 4) as usize]));
            out.push(char::from(HEX[(byte & 0x0F) as usize]));
        }
    }
    out
}

pub(crate) fn encode_form_pairs(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode_component(k), form_encode_component(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_form_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut raw = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'+' {
            raw.push(b' ');
            idx += 1;
        } else if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2]))
        {
            raw.push((h << 4) | l);
            idx += 3;
        } else {
            raw.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

fn parse_query_params(url_or_path: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    // The first of a repeated key is the one `URLSearchParams.get` answers with.
    for (key, value) in query_pairs(url_or_path) {
        out.entry(key).or_insert(value);
    }
    out
}

/// Every pair of the query of `url_or_path`, decoded, in the order written.
fn query_pairs(url_or_path: &str) -> Vec<(String, String)> {
    let query = url_or_path
        .split_once('?')
        .map_or("", |(_, q)| q.split('#').next().unwrap_or(""));
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_form_component(key), decode_form_component(value))
        })
        .collect()
}

fn current_iso(now_ms: f64) -> String {
    iso_of(now_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

// ---------------------------------------------------------------------------
// Codex CLI auth.json store (`src/codex/auth.ts`)
// ---------------------------------------------------------------------------

/// Filesystem seam for [`CodexCliAuthStore`] and [`SiwcStore`], keeping temp write and atomic
/// rename distinct so crash-recovery orderings remain deterministically testable.
pub trait CodexAuthFs: Send + Sync {
    /// Returns file contents, or `Ok(None)` when absent.
    ///
    /// # Errors
    ///
    /// Returns an error string on I/O failures other than NotFound.
    fn read(&self, file_path: &Path) -> Result<Option<String>, String>;
    /// Writes `contents` to `file_path` with owner-only `0600` permissions.
    ///
    /// # Errors
    ///
    /// Returns an error string on failure.
    fn write_private(&self, file_path: &Path, contents: &str) -> Result<(), String>;
    /// Atomically replaces `to` with `from`.
    ///
    /// # Errors
    ///
    /// Returns an error string on failure.
    fn rename(&self, from: &Path, to: &Path) -> Result<(), String>;
}

/// Production [`CodexAuthFs`] backed by [`DoorFs`].
#[derive(Clone)]
pub struct DoorCodexAuthFs(pub Arc<dyn DoorFs>);

impl fmt::Debug for DoorCodexAuthFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DoorCodexAuthFs").finish_non_exhaustive()
    }
}

impl CodexAuthFs for DoorCodexAuthFs {
    fn read(&self, file_path: &Path) -> Result<Option<String>, String> {
        self.0.read_file_utf8(file_path).map_err(|error| {
            let syscall = if error.kind() == std::io::ErrorKind::IsADirectory {
                "read"
            } else {
                "open"
            };
            node_fs_message(&error, syscall, file_path)
        })
    }

    fn write_private(&self, file_path: &Path, contents: &str) -> Result<(), String> {
        self.0
            .write_file_private(file_path, contents)
            .map_err(|e| e.to_string())
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), String> {
        let raw = self
            .0
            .read_file_utf8(from)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing temporary auth file {}", from.display()))?;
        self.0
            .write_file_private(to, &raw)
            .map_err(|e| e.to_string())?;
        let _ = self.0.remove_recursive(from);
        Ok(())
    }
}

/// The failure of a file operation in the words Node's `fs` reports it, which is what a refused sign-in file is reported as.
fn node_fs_message(error: &std::io::Error, syscall: &str, path: &Path) -> String {
    match error.kind() {
        std::io::ErrorKind::IsADirectory => {
            format!("EISDIR: illegal operation on a directory, {syscall}")
        }
        std::io::ErrorKind::PermissionDenied => {
            format!("EACCES: permission denied, {syscall} '{}'", path.display())
        }
        _ => format!("{}: {error}", path.display()),
    }
}

/// The sign-in file on disk as the `codex login` and `codex logout` commands write it: a missing directory is made with the process's default permissions and an existing one is left as it is, the file is owner-only, and it is replaced by a rename.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealCodexAuthFs;

impl CodexAuthFs for RealCodexAuthFs {
    fn read(&self, file_path: &Path) -> Result<Option<String>, String> {
        match std::fs::read(file_path) {
            Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::IsADirectory => {
                Err(node_fs_message(&error, "read", file_path))
            }
            Err(error) => Err(node_fs_message(&error, "open", file_path)),
        }
    }

    fn write_private(&self, file_path: &Path, contents: &str) -> Result<(), String> {
        use std::io::Write as _;
        if let Some(parent) = file_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| node_fs_message(&error, "mkdir", parent))?;
        }
        let fault = |error: std::io::Error| node_fs_message(&error, "open", file_path);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, PRIVATE_FILE_MODE);
        let mut file = options.open(file_path).map_err(fault)?;
        file.write_all(contents.as_bytes()).map_err(fault)?;
        // The mode above applies only to a file the open creates, and a temporary file left by a crashed refresh keeps the one it had.
        #[cfg(unix)]
        std::fs::set_permissions(
            file_path,
            std::os::unix::fs::PermissionsExt::from_mode(PRIVATE_FILE_MODE),
        )
        .map_err(fault)?;
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<(), String> {
        std::fs::rename(from, to).map_err(|error| node_fs_message(&error, "rename", from))
    }
}

/// Raised when Codex login cannot produce a usable access token. Never includes a token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexAuthError(pub String);

impl fmt::Display for CodexAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CodexAuthError {}

/// Abstract Codex credential store shared by `~/.codex/auth.json` and SIWC.
pub trait CodexAuthStore: Send + Sync {
    fn current<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>>;
    fn refresh<'a>(
        &'a self,
        rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>>;
}

type SharedCredResult = Result<CodexCredentials, CodexAuthError>;
type InFlightCredSlot = Mutex<Option<watch::Receiver<Option<SharedCredResult>>>>;

async fn coalesce_cred_refresh<F, Fut>(slot: &InFlightCredSlot, work: F) -> SharedCredResult
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = SharedCredResult>,
{
    enum RefreshRole {
        Leader(watch::Sender<Option<SharedCredResult>>),
        Follower(watch::Receiver<Option<SharedCredResult>>),
        Unlocked,
    }

    let role = {
        let mut guard = slot.lock().ok();
        match guard.as_deref_mut() {
            Some(Some(rx)) => RefreshRole::Follower(rx.clone()),
            Some(opt @ None) => {
                let (tx, rx) = watch::channel(None);
                *opt = Some(rx);
                RefreshRole::Leader(tx)
            }
            None => RefreshRole::Unlocked,
        }
    };

    match role {
        RefreshRole::Leader(tx) => {
            let result = work().await;
            if let Ok(mut clear) = slot.lock() {
                *clear = None;
            }
            let _ = tx.send(Some(result.clone()));
            result
        }
        RefreshRole::Follower(mut rx) => loop {
            if let Some(res) = rx.borrow_and_update().clone() {
                return res;
            }
            if rx.changed().await.is_err() {
                return Err(CodexAuthError("Codex auth refresh cancelled".to_owned()));
            }
        },
        RefreshRole::Unlocked => work().await,
    }
}

/// Ports for [`CodexCliAuthStore`].
pub struct CodexCliAuthPorts {
    pub fs: Arc<dyn CodexAuthFs>,
    pub fetch: Arc<dyn UpstreamFetch>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub temp_suffix: String,
}

impl fmt::Debug for CodexCliAuthPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexCliAuthPorts")
            .field("temp_suffix", &self.temp_suffix)
            .finish_non_exhaustive()
    }
}

/// Auth store over `~/.codex/auth.json` with single in-flight refresh coalescing and race detection.
pub struct CodexCliAuthStore {
    auth_path: PathBuf,
    ports: CodexCliAuthPorts,
    in_flight: InFlightCredSlot,
}

impl fmt::Debug for CodexCliAuthStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexCliAuthStore")
            .field("auth_path", &self.auth_path)
            .finish_non_exhaustive()
    }
}

impl CodexCliAuthStore {
    #[must_use]
    pub fn new(auth_path: PathBuf, ports: CodexCliAuthPorts) -> Self {
        Self {
            auth_path,
            ports,
            in_flight: Mutex::new(None),
        }
    }

    fn read_file(&self) -> Result<Value, CodexAuthError> {
        let display = self.auth_path.display().to_string();
        let raw = self
            .ports
            .fs
            .read(&self.auth_path)
            .map_err(|e| CodexAuthError(format!("failed to read {display}: {e}")))?
            .ok_or_else(|| {
                CodexAuthError(format!(
                    "no Codex login at {display}: run `codex login` first"
                ))
            })?;
        parse_codex_auth_file(&raw, &display).map_err(CodexAuthError)
    }

    fn write_file(&self, auth: &Value) -> Result<(), CodexAuthError> {
        let mut temp_name = self.auth_path.file_name().map_or_else(
            || "auth.json".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        temp_name.push('.');
        temp_name.push_str(&self.ports.temp_suffix);
        temp_name.push_str(".tmp");
        let temp = self.auth_path.with_file_name(temp_name);
        let serialized = format!("{}\n", agent_shim_core::config_store::json_pretty(auth));
        self.ports
            .fs
            .write_private(&temp, &serialized)
            .map_err(CodexAuthError)?;
        self.ports
            .fs
            .rename(&temp, &self.auth_path)
            .map_err(CodexAuthError)?;
        Ok(())
    }

    async fn do_refresh(&self, rejected: &str) -> Result<CodexCredentials, CodexAuthError> {
        let display = self.auth_path.display().to_string();
        let before = self.read_file()?;
        if let Some(already) = credentials_of_auth(&before)
            && already.access_token != rejected
        {
            return Ok(already);
        }
        let refresh_token = refresh_token_of_auth(&before)
            .ok_or_else(|| {
                CodexAuthError(format!(
                    "no refresh token in {display}: run `codex login` first"
                ))
            })?
            .to_owned();

        let body = encode_form_pairs(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh_token),
            ("client_id", CODEX_OAUTH_CLIENT_ID),
        ]);
        let mut headers = BTreeMap::new();
        headers.insert(
            "Content-Type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        );
        let response = self
            .ports
            .fetch
            .fetch(
                CODEX_TOKEN_URL,
                UpstreamRequest {
                    method: Method::POST,
                    headers,
                    body: Some(body),
                    timeout_ms: Some(CODEX_REFRESH_TIMEOUT_MS),
                    abort: None,
                },
            )
            .await
            .map_err(|e| CodexAuthError(format!("the Codex token refresh failed: {e}")))?;

        let status = response.status;
        let ok = response.ok();
        let text = response.text().await.map_err(CodexAuthError)?;
        if !ok {
            let detail: String = text.chars().take(ERROR_BODY_CHARS).collect();
            if let Ok(latest_after_fail) = self.read_file()
                && let Some(raced) = credentials_of_auth(&latest_after_fail)
                && raced.access_token != rejected
            {
                return Ok(raced);
            }
            return Err(CodexAuthError(format!(
                "the Codex token refresh failed with HTTP {status}: {detail}"
            )));
        }

        let json_val: Value = serde_json::from_str(&text).map_err(|_| {
            CodexAuthError("the Codex token endpoint returned invalid JSON".to_owned())
        })?;
        let grant = parse_token_grant(&json_val).map_err(CodexAuthError)?;
        let latest = self.read_file()?;
        let before_access = credentials_of_auth(&before).map(|c| c.access_token);
        let current = credentials_of_auth(&latest);
        if current.is_none() && before_access.is_some() {
            return Err(CodexAuthError(
                "Codex login changed during refresh".to_owned(),
            ));
        }
        if let Some(curr) = current
            && Some(curr.access_token.as_str()) != before_access.as_deref()
        {
            return Ok(curr);
        }
        let now_iso = current_iso((self.ports.now_ms)());
        let merged = merge_refreshed_tokens(&latest, &grant, &now_iso);
        self.write_file(&merged)?;
        Ok(CodexCredentials {
            access_token: grant.access_token,
            account_id: merged
                .get("tokens")
                .and_then(|t| t.get("account_id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

impl CodexAuthStore for CodexCliAuthStore {
    fn current<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        Box::pin(async move {
            let doc = self.read_file()?;
            if let Some(creds) = credentials_of_auth(&doc) {
                return Ok(creds);
            }
            coalesce_cred_refresh(&self.in_flight, || self.do_refresh("")).await
        })
    }

    fn refresh<'a>(
        &'a self,
        rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        Box::pin(async move {
            coalesce_cred_refresh(&self.in_flight, || self.do_refresh(rejected)).await
        })
    }
}

// ---------------------------------------------------------------------------
// Sign in with ChatGPT (`src/codex/siwc.ts`, `siwcStore.ts`, `siwcLogin.ts`)
// ---------------------------------------------------------------------------

/// Error returned during Sign in with ChatGPT flows; never contains tokens or codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SiwcError {
    InvalidGrant(String),
    Other(String),
}

impl SiwcError {
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::InvalidGrant(m) | Self::Other(m) => m,
        }
    }
}

impl fmt::Display for SiwcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for SiwcError {}

/// PKCE verifier + S256 challenge pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

/// Optional returning-user hint for SIWC authorize URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReturningHint {
    pub id_token: String,
    pub login_hint: Option<String>,
}

/// Inputs to [`build_authorize_url`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizeRequest {
    pub client_id: Option<String>,
    pub agent_name: String,
    pub redirect_uri: String,
    pub state: String,
    pub nonce: String,
    pub challenge: String,
    pub returning: Option<ReturningHint>,
}

/// Extracted loopback OAuth callback parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallbackResult {
    pub code: String,
    pub client_id: Option<String>,
    pub scopes: Vec<String>,
}

/// OAuth token endpoint response normalized with `expires_at` epoch ms.
#[derive(Clone, Debug, PartialEq)]
pub struct GrantTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub expires_at: f64,
}

/// Verified OIDC ID token identity claims.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedIdentity {
    pub sub: String,
    pub email: Option<String>,
}

/// Dependencies for SIWC crypto, HTTP, and clock.
pub struct SiwcPorts {
    pub fetch: Arc<dyn UpstreamFetch>,
    pub random_bytes: Arc<dyn Fn(usize) -> Result<Vec<u8>, String> + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl fmt::Debug for SiwcPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcPorts").finish_non_exhaustive()
    }
}

impl SiwcPorts {
    #[must_use]
    pub fn with_pooled_http(client: Arc<PooledHttpClient>) -> Self {
        Self {
            fetch: Arc::new(PooledUpstreamFetch::new(client)),
            random_bytes: Arc::new(|len| random_bytes(len).map_err(|e| e.to_string())),
            now_ms: Arc::new(now_epoch_ms),
        }
    }
}

pub(crate) fn now_epoch_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_secs_f64() * MS_PER_SECOND).floor())
}

/// Generates a RFC 7636 PKCE verifier and S256 challenge.
///
/// # Errors
///
/// Returns an error if the CSPRNG fails.
pub fn new_pkce(
    random: &(impl Fn(usize) -> Result<Vec<u8>, String> + ?Sized),
) -> Result<PkcePair, SiwcError> {
    let raw = random(SIWC_RANDOM_BYTES).map_err(SiwcError::Other)?;
    let verifier = encode_base64_url(&raw);
    let digest = sha256(verifier.as_bytes());
    let challenge = encode_base64_url(&digest);
    Ok(PkcePair {
        verifier,
        challenge,
    })
}

/// Generates a random 32-byte URL-safe state or nonce token.
///
/// # Errors
///
/// Returns an error if the CSPRNG fails.
pub fn new_opaque_value(
    random: &(impl Fn(usize) -> Result<Vec<u8>, String> + ?Sized),
) -> Result<String, SiwcError> {
    let raw = random(SIWC_RANDOM_BYTES).map_err(SiwcError::Other)?;
    Ok(encode_base64_url(&raw))
}

/// Builds the browser authorization URL for Sign in with ChatGPT.
#[must_use]
pub fn build_authorize_url(request: &AuthorizeRequest) -> String {
    let client_id = request
        .client_id
        .as_deref()
        .unwrap_or(SIWC_DYNAMIC_CLIENT_ID);
    let scope = SIWC_SCOPES.join(" ");
    let mut pairs: Vec<(&str, &str)> = vec![("client_id", client_id)];
    if request.client_id.is_none() {
        pairs.push(("agent_name_hint", &request.agent_name));
    }
    if let Some(ref ret) = request.returning {
        pairs.push(("id_token_hint", &ret.id_token));
        if let Some(ref hint) = ret.login_hint {
            pairs.push(("login_hint", hint));
        }
    }
    pairs.extend_from_slice(&[
        ("response_type", "code"),
        ("redirect_uri", &request.redirect_uri),
        ("scope", &scope),
        ("resource", SIWC_RESOURCE),
        ("state", &request.state),
        ("nonce", &request.nonce),
        ("code_challenge_method", "S256"),
        ("code_challenge", &request.challenge),
    ]);
    format!("{}?{}", SIWC_AUTHORIZE_URL, encode_form_pairs(&pairs))
}

/// Parses and validates a loopback OAuth callback URL/path against `expected_state`.
///
/// # Errors
///
/// Returns [`SiwcError::Other`] on provider refusal, state mismatch, or missing code.
pub fn parse_callback(
    callback_url: &str,
    expected_state: &str,
) -> Result<CallbackResult, SiwcError> {
    let params = parse_query_params(callback_url);
    if let Some(err) = params.get("error") {
        let desc = params
            .get("error_description")
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        return Err(SiwcError::Other(format!(
            "the sign-in was refused: {err}{desc}"
        )));
    }
    if params.get("state").map(String::as_str) != Some(expected_state) {
        return Err(SiwcError::Other(
            "the sign-in callback's state did not match the request, so it was discarded"
                .to_owned(),
        ));
    }
    let code = params
        .get("code")
        .filter(|s| !s.is_empty())
        .cloned()
        .ok_or_else(|| {
            SiwcError::Other("the sign-in callback carried no authorization code".to_owned())
        })?;
    let client_id = params.get("client_id").cloned();
    let scopes = params.get("scope").map_or_else(Vec::new, |s| {
        s.split(' ')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    });
    Ok(CallbackResult {
        code,
        client_id,
        scopes,
    })
}

/// What Node's `fetch` fails with when its signal's time runs out.
const NODE_TIMEOUT_MESSAGE: &str = "The operation was aborted due to timeout";
/// What Node's `fetch` fails with when no answer could be had.
const NODE_FETCH_FAILED: &str = "fetch failed";

/// One Sign in with ChatGPT call, bounded as a whole (the answer's body included) and failing in the words Node's `fetch` fails with.
async fn siwc_call(
    ports: &SiwcPorts,
    url: &str,
    method: Method,
    headers: BTreeMap<String, String>,
    body: Option<String>,
    timeout_ms: u64,
) -> Result<(u16, String), String> {
    let call = async {
        let response = ports
            .fetch
            .fetch(
                url,
                UpstreamRequest {
                    method,
                    headers,
                    body,
                    timeout_ms: None,
                    abort: None,
                },
            )
            .await
            .map_err(|_| NODE_FETCH_FAILED.to_owned())?;
        let status = response.status;
        let text = response.text().await.map_err(|_| "terminated".to_owned())?;
        Ok((status, text))
    };
    tokio::time::timeout(Duration::from_millis(timeout_ms), call)
        .await
        .unwrap_or_else(|_| Err(NODE_TIMEOUT_MESSAGE.to_owned()))
}

fn form_headers() -> BTreeMap<String, String> {
    BTreeMap::from([(
        "Content-Type".to_owned(),
        "application/x-www-form-urlencoded".to_owned(),
    )])
}

/// Whether an error body holds `"error": "invalid_grant"`, read as text: the body kept is cut short, so it need not be whole JSON.
fn names_invalid_grant(detail: &str) -> bool {
    detail.match_indices("\"error\"").any(|(at, key)| {
        detail[at + key.len()..]
            .trim_start()
            .strip_prefix(':')
            .is_some_and(|rest| rest.trim_start().starts_with("\"invalid_grant\""))
    })
}

/// An optional text of the token endpoint's answer, which may be left out but, when given, is not empty.
fn optional_token(answer: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    answer.get(key).map_or(Ok(None), |value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| Some(text.to_owned()))
            .ok_or(())
    })
}

/// The token endpoint's answer, or `None` when it is not one.
fn grant_tokens(answer: &Value, now_ms: f64) -> Option<GrantTokens> {
    let answer = answer.as_object()?;
    let access_token = optional_token(answer, "access_token").ok()??;
    let expires_in = answer
        .get("expires_in")
        .and_then(Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)?;
    let scopes = match answer.get("scope") {
        None => None,
        Some(scope) => Some(
            scope
                .as_str()?
                .split(' ')
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
    };
    Some(GrantTokens {
        access_token,
        refresh_token: optional_token(answer, "refresh_token").ok()?,
        id_token: optional_token(answer, "id_token").ok()?,
        scopes,
        expires_at: now_ms + expires_in * MS_PER_SECOND,
    })
}

async fn post_siwc_token(
    ports: &SiwcPorts,
    mut form: Vec<(&str, &str)>,
    what: &str,
) -> Result<GrantTokens, SiwcError> {
    form.push(("resource", SIWC_RESOURCE));
    let (status, text) = siwc_call(
        ports,
        SIWC_TOKEN_URL,
        Method::POST,
        form_headers(),
        Some(encode_form_pairs(&form)),
        SIWC_TOKEN_TIMEOUT_MS,
    )
    .await
    .map_err(SiwcError::Other)?;
    if !(200..300).contains(&status) {
        let detail: String = text.chars().take(ERROR_BODY_CHARS).collect();
        let message = format!("the {what} failed with HTTP {status}: {detail}");
        return Err(if names_invalid_grant(&detail) {
            SiwcError::InvalidGrant(message)
        } else {
            SiwcError::Other(message)
        });
    }
    let answer: Value = serde_json::from_str(&text)
        .map_err(|_| SiwcError::Other(format!("the {what} returned invalid JSON")))?;
    grant_tokens(&answer, (ports.now_ms)()).ok_or_else(|| {
        SiwcError::Other(format!(
            "the {what} answered without an access token and a lifetime"
        ))
    })
}

/// Exchanges a callback authorization code + PKCE verifier for OAuth tokens.
///
/// # Errors
///
/// Returns [`SiwcError::InvalidGrant`] or [`SiwcError::Other`].
pub async fn exchange_code(
    ports: &SiwcPorts,
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<GrantTokens, SiwcError> {
    post_siwc_token(
        ports,
        vec![
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
        ],
        "authorisation code exchange",
    )
    .await
}

/// Refreshes a SIWC OAuth grant, returning rotated tokens.
///
/// # Errors
///
/// Returns [`SiwcError::InvalidGrant`] or [`SiwcError::Other`].
pub async fn refresh_tokens(
    ports: &SiwcPorts,
    client_id: &str,
    refresh_token: &str,
) -> Result<GrantTokens, SiwcError> {
    post_siwc_token(
        ports,
        vec![
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
        ],
        "token refresh",
    )
    .await
}

fn decode_jwt_segment(segment: &str) -> Result<Value, SiwcError> {
    let bytes = decode_base64url(segment)
        .map_err(|_| SiwcError::Other("the ID token has an unreadable segment".to_owned()))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| SiwcError::Other("the ID token has an unreadable segment".to_owned()))
}

/// Verifies an OpenAI OIDC RS256 ID token against [`SIWC_JWKS_URL`] and claims (`iss`, `aud`,
/// `exp`, optional `nonce`).
///
/// # Errors
///
/// Returns [`SiwcError::Other`] on malformed JWT, unsupported alg, missing JWK, invalid
/// signature, or claim mismatch.
pub async fn verify_id_token(
    ports: &SiwcPorts,
    id_token: &str,
    expected_client_id: &str,
    expected_nonce: Option<&str>,
) -> Result<VerifiedIdentity, SiwcError> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return Err(SiwcError::Other(
            "the ID token is not a three-part JWT".to_owned(),
        ));
    }
    let (header_seg, payload_seg, sig_seg) = (parts[0], parts[1], parts[2]);
    let header = decode_jwt_segment(header_seg)?;
    let alg = header
        .get("alg")
        .and_then(Value::as_str)
        .ok_or_else(|| SiwcError::Other("the ID token header is missing alg".to_owned()))?;
    let header_kid = optional_text(&header, "kid")
        .map_err(|()| SiwcError::Other("the ID token header's kid is not text".to_owned()))?;
    if alg != "RS256" {
        return Err(SiwcError::Other(format!(
            "the ID token is signed with {alg}, and only RS256 is accepted"
        )));
    }

    let (status, text) = siwc_call(
        ports,
        SIWC_JWKS_URL,
        Method::GET,
        BTreeMap::new(),
        None,
        SIWC_TOKEN_TIMEOUT_MS,
    )
    .await
    .map_err(SiwcError::Other)?;
    if !(200..300).contains(&status) {
        return Err(SiwcError::Other(format!(
            "the issuer's key set could not be fetched (HTTP {status})"
        )));
    }
    let invalid_keys = || SiwcError::Other("invalid issuer JWKS payload".to_owned());
    let key_set: Value = serde_json::from_str(&text).map_err(|_| invalid_keys())?;
    let keys = key_set
        .get("keys")
        .and_then(Value::as_array)
        .filter(|keys| {
            keys.iter().all(|key| {
                key.get("kty").is_some_and(Value::is_string) && optional_text(key, "kid").is_ok()
            })
        })
        .ok_or_else(invalid_keys)?;
    let matched_key = keys
        .iter()
        .find(|key| {
            key.get("kty").and_then(Value::as_str) == Some("RSA")
                && (header_kid.is_none() || key.get("kid").and_then(Value::as_str) == header_kid)
        })
        .ok_or_else(|| {
            SiwcError::Other(
                "the issuer's key set has no key for the ID token's signature".to_owned(),
            )
        })?;
    let n = matched_key
        .get("n")
        .and_then(Value::as_str)
        .ok_or_else(|| SiwcError::Other("issuer RSA JWK is missing modulus \"n\"".to_owned()))?;
    let e = matched_key
        .get("e")
        .and_then(Value::as_str)
        .ok_or_else(|| SiwcError::Other("issuer RSA JWK is missing exponent \"e\"".to_owned()))?;

    let signed_message = format!("{header_seg}.{payload_seg}");
    let verified = verify_rs256_jwk(n, e, signed_message.as_bytes(), sig_seg).map_err(|err| {
        SiwcError::Other(format!("the ID token's signature did not verify ({err})"))
    })?;
    if !verified {
        return Err(SiwcError::Other(
            "the ID token's signature did not verify".to_owned(),
        ));
    }

    let payload = decode_jwt_segment(payload_seg)?;
    let claims = id_token_claims(&payload).map_err(SiwcError::Other)?;
    if claims.iss != SIWC_ISSUER {
        return Err(SiwcError::Other(format!(
            "the ID token was issued by {}, not {SIWC_ISSUER}",
            claims.iss
        )));
    }
    if !claims.aud.contains(&expected_client_id) {
        return Err(SiwcError::Other(
            "the ID token was issued for a different client".to_owned(),
        ));
    }
    if claims.exp * MS_PER_SECOND <= (ports.now_ms)() {
        return Err(SiwcError::Other(
            "the ID token has already expired".to_owned(),
        ));
    }
    if expected_nonce.is_some_and(|nonce| claims.nonce != Some(nonce)) {
        return Err(SiwcError::Other(
            "the ID token's nonce did not match the request".to_owned(),
        ));
    }
    Ok(VerifiedIdentity {
        sub: claims.sub.to_owned(),
        email: claims.email.map(str::to_owned),
    })
}

/// A member that may be left out but, when given, is text.
fn optional_text<'a>(object: &'a Value, key: &str) -> Result<Option<&'a str>, ()> {
    object
        .get(key)
        .map_or(Ok(None), |value| value.as_str().map(Some).ok_or(()))
}

/// The claims of an ID token this tool reads, every one of the shape it must have before any is judged.
struct IdTokenClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    aud: Vec<&'a str>,
    exp: f64,
    nonce: Option<&'a str>,
    email: Option<&'a str>,
}

fn id_token_claims(claims: &Value) -> Result<IdTokenClaims<'_>, String> {
    let missing = |what: &str| format!("the ID token is missing {what}");
    let malformed = |what: &str| format!("the ID token's {what} is not text");
    if !claims.is_object() {
        return Err("the ID token payload is not an object".to_owned());
    }
    let audience = match claims.get("aud") {
        Some(Value::String(one)) => Some(vec![one.as_str()]),
        Some(Value::Array(many)) => many.iter().map(Value::as_str).collect(),
        _ => None,
    };
    Ok(IdTokenClaims {
        iss: claims
            .get("iss")
            .and_then(Value::as_str)
            .ok_or_else(|| missing("iss"))?,
        sub: claims
            .get("sub")
            .and_then(Value::as_str)
            .filter(|sub| !sub.is_empty())
            .ok_or_else(|| missing("sub"))?,
        aud: audience.ok_or_else(|| missing("aud"))?,
        exp: claims
            .get("exp")
            .and_then(Value::as_f64)
            .filter(|exp| exp.is_finite())
            .ok_or_else(|| missing("numeric exp"))?,
        nonce: optional_text(claims, "nonce").map_err(|()| malformed("nonce"))?,
        email: optional_text(claims, "email").map_err(|()| malformed("email"))?,
    })
}

/// Serializes a [`SiwcFile`] deterministically for atomic `0600` persistence.
#[must_use]
pub fn format_siwc_file(file: &SiwcFile) -> String {
    let mut root = Map::new();
    if let Some(ref id) = file.registered_client_id {
        root.insert("registeredClientId".to_owned(), Value::String(id.clone()));
    }
    if let Some(ref g) = file.grant {
        let mut grant_obj = Map::new();
        grant_obj.insert("clientId".to_owned(), Value::String(g.client_id.clone()));
        grant_obj.insert("sub".to_owned(), Value::String(g.sub.clone()));
        if let Some(ref email) = g.email {
            grant_obj.insert("email".to_owned(), Value::String(email.clone()));
        }
        grant_obj.insert("idToken".to_owned(), Value::String(g.id_token.clone()));
        grant_obj.insert(
            "accessToken".to_owned(),
            Value::String(g.access_token.clone()),
        );
        grant_obj.insert(
            "refreshToken".to_owned(),
            Value::String(g.refresh_token.clone()),
        );
        grant_obj.insert(
            "scopes".to_owned(),
            Value::Array(g.scopes.iter().cloned().map(Value::String).collect()),
        );
        if let Some(num) = serde_json::Number::from_f64(g.expires_at) {
            grant_obj.insert("expiresAt".to_owned(), Value::Number(num));
        }
        root.insert("grant".to_owned(), Value::Object(grant_obj));
    }
    format!(
        "{}\n",
        agent_shim_core::config_store::json_pretty(&Value::Object(root))
    )
}

/// Durable Sign in with ChatGPT credential store over `chatgpt-sign-in.json`.
pub struct SiwcStore {
    file_path: PathBuf,
    fs: Arc<dyn CodexAuthFs>,
    siwc: Arc<SiwcPorts>,
    temp_suffix: String,
    in_flight: InFlightCredSlot,
}

impl fmt::Debug for SiwcStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcStore")
            .field("file_path", &self.file_path)
            .finish_non_exhaustive()
    }
}

impl SiwcStore {
    #[must_use]
    pub fn new(
        file_path: PathBuf,
        fs: Arc<dyn CodexAuthFs>,
        siwc: Arc<SiwcPorts>,
        temp_suffix: impl Into<String>,
    ) -> Self {
        Self {
            file_path,
            fs,
            siwc,
            temp_suffix: temp_suffix.into(),
            in_flight: Mutex::new(None),
        }
    }

    /// Reads `chatgpt-sign-in.json` if present, validating strictly.
    ///
    /// # Errors
    ///
    /// Returns [`CodexAuthError`] if the file cannot be read or fails validation.
    pub fn read(&self) -> Result<Option<SiwcFile>, CodexAuthError> {
        let display = self.file_path.display().to_string();
        let Some(raw) = self.fs.read(&self.file_path).map_err(CodexAuthError)? else {
            return Ok(None);
        };
        parse_siwc_file(&raw, &display)
            .map(Some)
            .map_err(CodexAuthError)
    }

    /// Atomically writes `file` with mode `0600`.
    ///
    /// # Errors
    ///
    /// Returns [`CodexAuthError`] if writing or renaming fails.
    pub fn write(&self, file: &SiwcFile) -> Result<(), CodexAuthError> {
        let mut temp_name = self.file_path.file_name().map_or_else(
            || "chatgpt-sign-in.json".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        temp_name.push('.');
        temp_name.push_str(&self.temp_suffix);
        temp_name.push_str(".tmp");
        let temp = self.file_path.with_file_name(temp_name);
        let text = format_siwc_file(file);
        self.fs
            .write_private(&temp, &text)
            .map_err(CodexAuthError)?;
        self.fs
            .rename(&temp, &self.file_path)
            .map_err(CodexAuthError)?;
        Ok(())
    }

    fn load_signed_in(&self) -> Result<(SiwcFile, SiwcGrant), CodexAuthError> {
        let display = self.file_path.display().to_string();
        let file = self.read()?;
        let Some(f) = file else {
            return Err(CodexAuthError(format!(
                "no Sign in with ChatGPT login at {display}: run `agent-shim codex login` first"
            )));
        };
        let Some(grant) = f.grant.clone() else {
            return Err(CodexAuthError(format!(
                "no Sign in with ChatGPT login at {display}: run `agent-shim codex login` first"
            )));
        };
        if !grant.scopes.iter().any(|s| s == SIWC_PLAN_SCOPE) {
            return Err(CodexAuthError(format!(
                "the Sign in with ChatGPT login at {display} was not granted permission to use your ChatGPT plan: run `agent-shim codex login` again and allow it"
            )));
        }
        Ok((f, grant))
    }

    async fn do_refresh(&self, rejected: Option<&str>) -> Result<CodexCredentials, CodexAuthError> {
        let (_, grant) = self.load_signed_in()?;
        if let Some(rej) = rejected
            && grant.access_token != rej
        {
            return Ok(CodexCredentials {
                access_token: grant.access_token,
                account_id: None,
            });
        }
        let tokens = refresh_tokens(&self.siwc, &grant.client_id, &grant.refresh_token)
            .await
            .map_err(|e| {
                CodexAuthError(format!(
                    "{}: run `agent-shim codex login` again if the login was revoked",
                    e.message()
                ))
            })?;
        let (latest_file, latest_grant) = self.load_signed_in()?;
        if latest_grant.access_token != grant.access_token {
            return Ok(CodexCredentials {
                access_token: latest_grant.access_token,
                account_id: None,
            });
        }
        let next = SiwcGrant {
            client_id: grant.client_id,
            sub: grant.sub,
            email: grant.email,
            id_token: tokens.id_token.unwrap_or(grant.id_token),
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.unwrap_or(grant.refresh_token),
            scopes: tokens.scopes.unwrap_or(grant.scopes),
            expires_at: tokens.expires_at,
        };
        self.write(&SiwcFile {
            registered_client_id: latest_file.registered_client_id,
            grant: Some(next),
        })?;
        Ok(CodexCredentials {
            access_token: tokens.access_token,
            account_id: None,
        })
    }
}

impl CodexAuthStore for SiwcStore {
    fn current<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        Box::pin(async move {
            let (_, grant) = self.load_signed_in()?;
            if grant.expires_at - SIWC_REFRESH_MARGIN_MS <= (self.siwc.now_ms)() {
                return coalesce_cred_refresh(&self.in_flight, || self.do_refresh(None)).await;
            }
            Ok(CodexCredentials {
                access_token: grant.access_token,
                account_id: None,
            })
        })
    }

    fn refresh<'a>(
        &'a self,
        rejected: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<CodexCredentials, CodexAuthError>> + Send + 'a>> {
        Box::pin(async move {
            coalesce_cred_refresh(&self.in_flight, || self.do_refresh(Some(rejected))).await
        })
    }
}

/// Abstracts the loopback redirect listener so login is testable without binding TCP ports.
pub trait CallbackListener: Send + Sync {
    fn wait_for_callback<'a>(
        &'a self,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<String, SiwcError>> + Send + 'a>>;
    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// Real loopback HTTP callback listener for Sign in with ChatGPT.
pub struct LoopbackCallbackListener {
    rx: AsyncMutex<Option<tokio::sync::oneshot::Receiver<String>>>,
    server: AsyncMutex<Option<HttpServerHandle>>,
}

impl fmt::Debug for LoopbackCallbackListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoopbackCallbackListener")
            .finish_non_exhaustive()
    }
}

impl LoopbackCallbackListener {
    /// Listens on `port` of the loopback address for the one request that ends the sign-in: a `GET` of [`SIWC_CALLBACK_PATH`] carrying `expected_state` once. Any other request is refused and leaves the sign-in waiting. The port is the one the authorisation request names, so no other is ever taken in its place: the redirect, and its code, would go to whoever holds it.
    ///
    /// # Errors
    ///
    /// Returns [`SiwcError::Other`] if `port` cannot be listened on.
    pub async fn bind(port: u16, expected_state: String) -> Result<Self, SiwcError> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .map_err(|error| SiwcError::Other(listen_failure(port, &error)))?;
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let server = start_http_server(
            ListenSource::Inherit(listener),
            None,
            Arc::new(move |req, _addr, _abort| {
                let expected = expected_state.clone();
                let tx = Arc::clone(&tx);
                Box::pin(async move {
                    let uri = req.uri().to_string();
                    let states: Vec<String> = query_pairs(&uri)
                        .into_iter()
                        .filter_map(|(key, value)| (key == "state").then_some(value))
                        .collect();
                    if req.method() != Method::GET
                        || req.uri().path() != SIWC_CALLBACK_PATH
                        || states != [expected]
                    {
                        let mut refused = Response::new(full_body("Not found"));
                        *refused.status_mut() = StatusCode::NOT_FOUND;
                        return refused;
                    }
                    if let Ok(mut guard) = tx.lock()
                        && let Some(sender) = guard.take()
                    {
                        let _ = sender.send(uri);
                    }
                    let mut page = Response::new(full_body(CALLBACK_PAGE));
                    page.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        HeaderValue::from_static("text/html; charset=utf-8"),
                    );
                    page
                })
            }),
        )
        .await
        .map_err(|error| SiwcError::Other(error.to_string()))?;

        Ok(Self {
            rx: AsyncMutex::new(Some(rx)),
            server: AsyncMutex::new(Some(server)),
        })
    }
}

/// Why the callback port could not be listened on, as the TypeScript words it.
fn listen_failure(port: u16, error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::AddrInUse => format!(
            "port {port} is in use (another sign-in, such as `codex login`, may be running): finish or stop it and try again"
        ),
        std::io::ErrorKind::PermissionDenied => {
            format!("listen EACCES: permission denied 127.0.0.1:{port}")
        }
        _ => error.to_string(),
    }
}

impl CallbackListener for LoopbackCallbackListener {
    fn wait_for_callback<'a>(
        &'a self,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<String, SiwcError>> + Send + 'a>> {
        Box::pin(async move {
            let rx =
                self.rx.lock().await.take().ok_or_else(|| {
                    SiwcError::Other("callback listener already consumed".to_owned())
                })?;
            tokio::time::timeout(timeout, rx)
                .await
                .map_err(|_| {
                    SiwcError::Other(
                        "timed out waiting for the browser sign-in to finish".to_owned(),
                    )
                })?
                .map_err(|_| {
                    SiwcError::Other("callback listener closed before redirect".to_owned())
                })
        })
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if let Some(handle) = self.server.lock().await.take() {
                // The page answering the callback may still be on its way to the browser, so it is let out before anything is cut off.
                if tokio::time::timeout(CALLBACK_DRAIN, handle.drain())
                    .await
                    .is_err()
                {
                    handle.close().await;
                }
            }
        })
    }
}

pub type ListenCallbackFn = Arc<
    dyn Fn(
            u16,
            String,
        )
            -> Pin<Box<dyn Future<Output = Result<Box<dyn CallbackListener>, SiwcError>> + Send>>
        + Send
        + Sync,
>;

/// Opens the system browser at an address, or says why it could not be started.
pub type OpenBrowserFn = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Ports for [`run_siwc_login`].
pub struct SiwcLoginPorts {
    pub store: Arc<SiwcStore>,
    pub siwc: Arc<SiwcPorts>,
    pub listen: ListenCallbackFn,
    pub open_browser: OpenBrowserFn,
    pub print: Arc<dyn Fn(&str) + Send + Sync>,
}

impl fmt::Debug for SiwcLoginPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SiwcLoginPorts").finish_non_exhaustive()
    }
}

/// Successful Sign in with ChatGPT summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiwcLoginResult {
    pub email: Option<String>,
    pub sub: String,
}

/// Sign-out summary showing whether a local grant existed and whether OpenAI revoked it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SiwcLogoutResult {
    pub had_grant: bool,
    pub revoked: bool,
}

async fn authorize_once(
    ports: &SiwcLoginPorts,
    open: bool,
    saved_client_id: Option<&str>,
    returning: Option<&SiwcGrant>,
) -> Result<SiwcLoginResult, SiwcError> {
    let pkce = new_pkce(ports.siwc.random_bytes.as_ref())?;
    let state = new_opaque_value(ports.siwc.random_bytes.as_ref())?;
    let nonce = new_opaque_value(ports.siwc.random_bytes.as_ref())?;
    let redirect_uri = format!("http://127.0.0.1:{SIWC_CALLBACK_PORT}{SIWC_CALLBACK_PATH}");
    let url = build_authorize_url(&AuthorizeRequest {
        client_id: saved_client_id.map(str::to_owned),
        agent_name: SIWC_AGENT_NAME.to_owned(),
        redirect_uri: redirect_uri.clone(),
        state: state.clone(),
        nonce: nonce.clone(),
        challenge: pkce.challenge,
        returning: returning.map(|g| ReturningHint {
            id_token: g.id_token.clone(),
            login_hint: g.email.clone(),
        }),
    });
    let listener = (ports.listen)(SIWC_CALLBACK_PORT, state.clone()).await?;
    let outcome = async {
        (ports.print)(&format!("Sign in at: {url}"));
        if open {
            (ports.open_browser)(&url).map_err(SiwcError::Other)?;
        }
        let cb_url = listener
            .wait_for_callback(Duration::from_millis(SIWC_LOGIN_TIMEOUT_MS))
            .await?;
        let callback = parse_callback(&cb_url, &state)?;
        let client_id = callback
            .client_id
            .or_else(|| saved_client_id.map(str::to_owned))
            .ok_or_else(|| {
                SiwcError::Other(
                    "the sign-in callback carried no client id and none was stored from an earlier sign-in"
                        .to_owned(),
                )
            })?;
        let grant_before = ports
            .store
            .read()
            .map_err(|e| SiwcError::Other(e.0))?
            .and_then(|f| f.grant);
        ports
            .store
            .write(&SiwcFile {
                registered_client_id: Some(client_id.clone()),
                grant: grant_before,
            })
            .map_err(|e| SiwcError::Other(e.0))?;

        let tokens =
            exchange_code(&ports.siwc, &client_id, &callback.code, &pkce.verifier, &redirect_uri)
                .await?;
        let (Some(refresh_token), Some(id_token)) = (tokens.refresh_token, tokens.id_token) else {
            return Err(SiwcError::Other(
                "the token endpoint did not return a refresh token and an ID token, so the sign-in cannot be kept"
                    .to_owned(),
            ));
        };
        let scopes = tokens.scopes.unwrap_or(callback.scopes);
        if !scopes.iter().any(|s| s == SIWC_PLAN_SCOPE) {
            return Err(SiwcError::Other(
                "the sign-in was not granted permission to use your ChatGPT plan: run the login again and allow it"
                    .to_owned(),
            ));
        }
        let identity =
            verify_id_token(&ports.siwc, &id_token, &client_id, Some(&nonce)).await?;
        ports
            .store
            .write(&SiwcFile {
                registered_client_id: Some(client_id.clone()),
                grant: Some(SiwcGrant {
                    client_id,
                    sub: identity.sub.clone(),
                    email: identity.email.clone(),
                    id_token,
                    access_token: tokens.access_token,
                    refresh_token,
                    scopes,
                    expires_at: tokens.expires_at,
                }),
            })
            .map_err(|e| SiwcError::Other(e.0))?;
        Ok(SiwcLoginResult {
            email: identity.email,
            sub: identity.sub,
        })
    }
    .await;
    listener.close().await;
    outcome
}

/// Runs the full Sign in with ChatGPT browser OAuth + PKCE + ID-token verification flow,
/// retrying once with the issued client id if OpenAI rejects the very first code with `invalid_grant`.
///
/// # Errors
///
/// Returns [`SiwcError`] if the store cannot be read/written or the flow fails.
pub async fn run_siwc_login(
    ports: &SiwcLoginPorts,
    open: bool,
) -> Result<SiwcLoginResult, SiwcError> {
    let existing = ports.store.read().map_err(|e| SiwcError::Other(e.0))?;
    let returning = existing.and_then(|f| f.grant);
    for attempt in 0usize.. {
        let current = ports.store.read().map_err(|e| SiwcError::Other(e.0))?;
        let client_id = current
            .and_then(|f| f.registered_client_id)
            .or_else(|| returning.as_ref().map(|g| g.client_id.clone()));
        match authorize_once(
            ports,
            open,
            client_id.as_deref(),
            if attempt == 0 {
                returning.as_ref()
            } else {
                None
            },
        )
        .await
        {
            Ok(res) => return Ok(res),
            Err(SiwcError::InvalidGrant(_)) if attempt == 0 => {
                (ports.print)(
                    "OpenAI did not accept the first code, which is expected once after registering: authorising again with the registration it issued.",
                );
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("login loop returns on success or non-retriable error")
}

/// Signs out by revoking the refresh token at OpenAI (RFC 7009) and removing the local grant while
/// retaining `registeredClientId`.
///
/// # Errors
///
/// Returns [`CodexAuthError`] if reading/writing the local store fails.
pub async fn run_siwc_logout(
    store: &SiwcStore,
    siwc: &SiwcPorts,
) -> Result<SiwcLogoutResult, CodexAuthError> {
    let Some(file) = store.read()? else {
        return Ok(SiwcLogoutResult {
            had_grant: false,
            revoked: false,
        });
    };
    let Some(grant) = file.grant else {
        return Ok(SiwcLogoutResult {
            had_grant: false,
            revoked: false,
        });
    };
    let revoked = siwc_call(
        siwc,
        SIWC_REVOKE_URL,
        Method::POST,
        form_headers(),
        Some(encode_form_pairs(&[
            ("token", &grant.refresh_token),
            ("token_type_hint", "refresh_token"),
            ("client_id", &grant.client_id),
        ])),
        REVOKE_TIMEOUT_MS,
    )
    .await
    .is_ok_and(|(status, _)| (200..300).contains(&status));
    store.write(&SiwcFile {
        registered_client_id: Some(grant.client_id),
        grant: None,
    })?;
    Ok(SiwcLogoutResult {
        had_grant: true,
        revoked,
    })
}

// ---------------------------------------------------------------------------
// `codex app-server` JSON-RPC client (`src/codex/appServer.ts` & `realAppServer.ts`)
// ---------------------------------------------------------------------------

/// Errors from `codex app-server`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexAppServerError {
    Unavailable(String),
    Request {
        method: String,
        rpc_code: i64,
        detail: String,
    },
    Protocol {
        method: String,
        installed_version: Option<String>,
        detail: String,
    },
    Aborted(String),
}

impl fmt::Display for CodexAppServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => {
                write!(f, "The Codex app-server is not available: {detail}.")
            }
            Self::Request {
                method,
                rpc_code,
                detail,
            } => write!(f, "Codex app-server {method} failed ({rpc_code}): {detail}"),
            Self::Protocol {
                method,
                installed_version,
                detail,
            } => write!(
                f,
                "Codex app-server {method} answered in a shape this reader does not know (installed Codex {}, shapes generated against {CODEX_APP_SERVER_GENERATED_AGAINST}): {detail}",
                installed_version.as_deref().unwrap_or("of unknown version")
            ),
            Self::Aborted(msg) => write!(f, "the Codex app-server read was aborted: {msg}"),
        }
    }
}

impl std::error::Error for CodexAppServerError {}

/// One Codex account identity returned by `account/read` (never holds a token).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexAccount {
    ApiKey,
    Chatgpt {
        email: Option<String>,
        plan_type: String,
    },
    AmazonBedrock {
        uses_codex_managed_credentials: bool,
    },
}

/// Answer to `account/read`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexAccountRead {
    pub account: Option<CodexAccount>,
    pub requires_openai_auth: bool,
}

/// One metered window inside `account/rateLimits/read`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateLimitWindow {
    pub used_percent: f64,
    pub resets_at: Option<f64>,
    pub window_duration_mins: Option<f64>,
}

/// Snapshot of primary + secondary windows for one limit bucket.
#[derive(Clone, Debug, PartialEq)]
pub struct RateLimitSnapshot {
    pub limit_id: Option<String>,
    pub limit_name: Option<String>,
    pub plan_type: Option<String>,
    pub primary: Option<RateLimitWindow>,
    pub secondary: Option<RateLimitWindow>,
    pub rate_limit_reached_type: Option<String>,
    pub spend_control_reached: Option<bool>,
}

/// One banked reset credit grant.
#[derive(Clone, Debug, PartialEq)]
pub struct RateLimitResetCredit {
    pub id: String,
    pub granted_at: f64,
    pub expires_at: Option<f64>,
    pub reset_type: String,
    pub status: String,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// Summary of available reset credits.
#[derive(Clone, Debug, PartialEq)]
pub struct RateLimitResetCredits {
    pub available_count: f64,
    pub credits: Option<Vec<RateLimitResetCredit>>,
}

/// Answer to `account/rateLimits/read`.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexRateLimitsRead {
    pub rate_limits: RateLimitSnapshot,
    pub rate_limits_by_limit_id: Option<BTreeMap<String, RateLimitSnapshot>>,
    pub rate_limit_reset_credits: Option<RateLimitResetCredits>,
    pub account_id: Option<String>,
    pub ordinary_usage_allowed: Option<bool>,
}

/// One bidirectional JSON-RPC session with `codex app-server`.
pub trait CodexAppServerConnection: Send + Sync {
    fn send<'a>(
        &'a self,
        message: Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), CodexAppServerError>> + Send + 'a>>;
    fn receive<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>>;
    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// Spawns app-server processes.
pub type OpenAppServerFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<Box<dyn CodexAppServerConnection>, CodexAppServerError>>
            + Send
            + 'a,
    >,
>;

/// Factory spawning a `codex app-server` subprocess connection (`CodexAppServerPort`).
pub trait CodexAppServerPort: Send + Sync {
    fn open<'a>(&'a self, bin: &'a str, codex_home: &'a str) -> OpenAppServerFuture<'a>;
}

/// Caller options for [`read_codex_account`] / [`read_codex_rate_limits`].
#[derive(Clone, Debug, Default)]
pub struct CodexAppServerReadOptions {
    pub codex_home: String,
    pub bin: Option<String>,
    pub abort: Option<watch::Receiver<bool>>,
    pub timeout_ms: Option<u64>,
}

struct ChildAppServerConn {
    stdin: AsyncMutex<Option<tokio::process::ChildStdin>>,
    rx: AsyncMutex<tokio::sync::mpsc::UnboundedReceiver<Value>>,
    child: AsyncMutex<Option<tokio::process::Child>>,
}

impl CodexAppServerConnection for ChildAppServerConn {
    fn send<'a>(
        &'a self,
        message: Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), CodexAppServerError>> + Send + 'a>> {
        Box::pin(async move {
            let mut line = message.to_string();
            line.push('\n');
            let mut guard = self.stdin.lock().await;
            let Some(stdin) = guard.as_mut() else {
                return Err(CodexAppServerError::Unavailable(
                    "stdin already closed".to_owned(),
                ));
            };
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| CodexAppServerError::Unavailable(e.to_string()))
        })
    }

    fn receive<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>> {
        Box::pin(async move { self.rx.lock().await.recv().await })
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            drop(self.stdin.lock().await.take());
            let mut guard = self.child.lock().await;
            if let Some(mut child) = guard.take()
                && tokio::time::timeout(Duration::from_millis(SHUTDOWN_GRACE_MS), child.wait())
                    .await
                    .is_err()
            {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        })
    }
}

/// Real [`CodexAppServerPort`] spawning `codex app-server` over stdio JSON-RPC.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealCodexAppServerPort;

impl CodexAppServerPort for RealCodexAppServerPort {
    fn open<'a>(&'a self, bin: &'a str, codex_home: &'a str) -> OpenAppServerFuture<'a> {
        Box::pin(async move {
            let mut cmd = Command::new(bin);
            cmd.arg("app-server")
                .env("CODEX_HOME", codex_home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().map_err(|err| {
                CodexAppServerError::Unavailable(format!("{bin} could not be started ({err})"))
            })?;
            let stdin = child.stdin.take();
            let stdout = child.stdout.take().ok_or_else(|| {
                CodexAppServerError::Unavailable(format!("{bin} stdout unavailable"))
            })?;
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(val) = serde_json::from_str::<Value>(&line)
                        && tx.send(val).is_err()
                    {
                        break;
                    }
                }
            });
            Ok(Box::new(ChildAppServerConn {
                stdin: AsyncMutex::new(stdin),
                rx: AsyncMutex::new(rx),
                child: AsyncMutex::new(Some(child)),
            }) as Box<dyn CodexAppServerConnection>)
        })
    }
}

fn installed_version_of(user_agent: &str) -> Option<String> {
    let (_, rest) = user_agent.split_once('/')?;
    let ver: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    (!ver.is_empty()).then_some(ver)
}

enum JsonRpcAnswer {
    Ok(Value),
    Err { code: i64, message: String },
}

fn parse_rpc_answer(msg: &Value, expected_id: u64) -> Option<JsonRpcAnswer> {
    let obj = msg.as_object()?;
    if obj.get("id").and_then(Value::as_u64) != Some(expected_id) {
        return None;
    }
    if let Some(err) = obj.get("error").and_then(Value::as_object) {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("no message")
            .to_owned();
        return Some(JsonRpcAnswer::Err { code, message });
    }
    obj.get("result")
        .cloned()
        .map(JsonRpcAnswer::Ok)
        .or_else(|| {
            if obj.contains_key("result") {
                Some(JsonRpcAnswer::Ok(Value::Null))
            } else {
                None
            }
        })
}

fn parse_rate_limit_window(val: &Value) -> Result<RateLimitWindow, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "rate limit window must be an object".to_owned())?;
    let used_percent = obj
        .get("usedPercent")
        .and_then(Value::as_f64)
        .ok_or_else(|| "usedPercent must be a number".to_owned())?;
    Ok(RateLimitWindow {
        used_percent,
        resets_at: obj.get("resetsAt").and_then(Value::as_f64),
        window_duration_mins: obj.get("windowDurationMins").and_then(Value::as_f64),
    })
}

fn opt_rate_limit_window(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<RateLimitWindow>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_rate_limit_window(v).map(Some),
    }
}

fn parse_rate_limit_snapshot(val: &Value) -> Result<RateLimitSnapshot, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "rateLimits snapshot must be an object".to_owned())?;
    let opt_str = |k: &str| match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{k} must be a string")),
    };
    let spend_control_reached = match obj.get("spendControlReached") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("spendControlReached must be a boolean".to_owned()),
    };
    Ok(RateLimitSnapshot {
        limit_id: opt_str("limitId")?,
        limit_name: opt_str("limitName")?,
        plan_type: opt_str("planType")?,
        primary: opt_rate_limit_window(obj, "primary")?,
        secondary: opt_rate_limit_window(obj, "secondary")?,
        rate_limit_reached_type: opt_str("rateLimitReachedType")?,
        spend_control_reached,
    })
}

fn parse_account_read(val: &Value) -> Result<CodexAccountRead, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "account/read result must be an object".to_owned())?;
    let requires_openai_auth = obj
        .get("requiresOpenaiAuth")
        .and_then(Value::as_bool)
        .ok_or_else(|| "requiresOpenaiAuth must be a boolean".to_owned())?;
    let account = match obj.get("account") {
        Some(Value::Null) => None,
        Some(Value::Object(acct)) => {
            let kind = acct
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| "account.type must be a string".to_owned())?;
            Some(match kind {
                "apiKey" => CodexAccount::ApiKey,
                "chatgpt" => {
                    let email = match acct.get("email") {
                        Some(Value::Null) => None,
                        Some(Value::String(e)) => Some(e.clone()),
                        _ => return Err("chatgpt account requires string or null email".to_owned()),
                    };
                    let plan_type = acct
                        .get("planType")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "chatgpt account requires planType".to_owned())?
                        .to_owned();
                    CodexAccount::Chatgpt { email, plan_type }
                }
                "amazonBedrock" => {
                    let managed = match acct.get("usesCodexManagedCredentials") {
                        None => false,
                        Some(Value::Bool(b)) => *b,
                        Some(_) => {
                            return Err("usesCodexManagedCredentials must be boolean".to_owned());
                        }
                    };
                    CodexAccount::AmazonBedrock {
                        uses_codex_managed_credentials: managed,
                    }
                }
                other => return Err(format!("unknown Codex account type {other:?}")),
            })
        }
        _ => return Err("account must be an object or null".to_owned()),
    };
    Ok(CodexAccountRead {
        account,
        requires_openai_auth,
    })
}

fn parse_rate_limits_read(val: &Value) -> Result<CodexRateLimitsRead, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "account/rateLimits/read result must be an object".to_owned())?;
    let rate_limits = parse_rate_limit_snapshot(
        obj.get("rateLimits")
            .ok_or_else(|| "rateLimits is required".to_owned())?,
    )?;
    let rate_limits_by_limit_id = match obj.get("rateLimitsByLimitId") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                out.insert(k.clone(), parse_rate_limit_snapshot(v)?);
            }
            Some(out)
        }
        Some(_) => return Err("rateLimitsByLimitId must be a map".to_owned()),
    };
    let rate_limit_reset_credits = match obj.get("rateLimitResetCredits") {
        None | Some(Value::Null) => None,
        Some(Value::Object(c)) => {
            let available_count = c
                .get("availableCount")
                .and_then(Value::as_f64)
                .ok_or_else(|| "availableCount must be a number".to_owned())?;
            let credits = match c.get("credits") {
                None | Some(Value::Null) => None,
                Some(Value::Array(arr)) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let io = item
                            .as_object()
                            .ok_or_else(|| "credit entry must be object".to_owned())?;
                        out.push(RateLimitResetCredit {
                            id: io
                                .get("id")
                                .and_then(Value::as_str)
                                .ok_or_else(|| "credit.id must be string".to_owned())?
                                .to_owned(),
                            granted_at: io
                                .get("grantedAt")
                                .and_then(Value::as_f64)
                                .ok_or_else(|| "credit.grantedAt must be number".to_owned())?,
                            expires_at: io.get("expiresAt").and_then(Value::as_f64),
                            reset_type: io
                                .get("resetType")
                                .and_then(Value::as_str)
                                .ok_or_else(|| "credit.resetType must be string".to_owned())?
                                .to_owned(),
                            status: io
                                .get("status")
                                .and_then(Value::as_str)
                                .ok_or_else(|| "credit.status must be string".to_owned())?
                                .to_owned(),
                            title: io.get("title").and_then(Value::as_str).map(str::to_owned),
                            description: io
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        });
                    }
                    Some(out)
                }
                Some(_) => return Err("credits must be an array".to_owned()),
            };
            Some(RateLimitResetCredits {
                available_count,
                credits,
            })
        }
        Some(_) => return Err("rateLimitResetCredits must be an object".to_owned()),
    };
    let account_id = match obj.get("accountId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("accountId must be a string".to_owned()),
    };
    let ordinary_usage_allowed = match obj.get("ordinaryUsageAllowed") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("ordinaryUsageAllowed must be a boolean".to_owned()),
    };
    Ok(CodexRateLimitsRead {
        rate_limits,
        rate_limits_by_limit_id,
        rate_limit_reset_credits,
        account_id,
        ordinary_usage_allowed,
    })
}

async fn with_app_server<R, F, Fut>(
    port: &dyn CodexAppServerPort,
    options: &CodexAppServerReadOptions,
    ask: F,
) -> Result<R, CodexAppServerError>
where
    F: FnOnce(Arc<ChildRpc>, Option<String>) -> Fut,
    Fut: Future<Output = Result<R, CodexAppServerError>>,
{
    let timeout_ms = options.timeout_ms.unwrap_or(CODEX_APP_SERVER_TIMEOUT_MS);
    if options.abort.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err(CodexAppServerError::Aborted("already aborted".to_owned()));
    }
    let bin = options.bin.as_deref().unwrap_or("codex");
    let conn = port.open(bin, &options.codex_home).await?;
    let rpc = Arc::new(ChildRpc {
        conn,
        next_id: std::sync::atomic::AtomicU64::new(1),
        abort: options.abort.clone(),
        timeout_ms,
    });

    let result = async {
        let init_val = rpc
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "agent-shim",
                        "title": Value::Null,
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .await?;
        let user_agent = init_val
            .get("userAgent")
            .and_then(Value::as_str)
            .ok_or_else(|| CodexAppServerError::Protocol {
                method: "initialize".to_owned(),
                installed_version: None,
                detail: "initialize missing userAgent string".to_owned(),
            })?;
        let installed = installed_version_of(user_agent);
        rpc.conn
            .send(json!({ "jsonrpc": "2.0", "method": "initialized" }))
            .await?;
        ask(Arc::clone(&rpc), installed).await
    }
    .await;
    rpc.conn.close().await;
    result
}

struct ChildRpc {
    conn: Box<dyn CodexAppServerConnection>,
    next_id: std::sync::atomic::AtomicU64,
    abort: Option<watch::Receiver<bool>>,
    timeout_ms: u64,
}

impl ChildRpc {
    async fn request(&self, method: &str, params: Value) -> Result<Value, CodexAppServerError> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut msg = Map::new();
        msg.insert("jsonrpc".to_owned(), json!("2.0"));
        msg.insert("id".to_owned(), json!(id));
        msg.insert("method".to_owned(), json!(method));
        if !params.is_null() {
            msg.insert("params".to_owned(), params);
        }
        self.conn.send(Value::Object(msg)).await?;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.timeout_ms);
        loop {
            let received = tokio::select! {
                biased;
                () = wait_abort(self.abort.clone()) => {
                    return Err(CodexAppServerError::Aborted("caller aborted".to_owned()));
                }
                () = tokio::time::sleep_until(deadline) => {
                    return Err(CodexAppServerError::Unavailable(format!(
                        "it did not answer within {} ms",
                        self.timeout_ms
                    )));
                }
                msg = self.conn.receive() => msg,
            };
            let Some(message) = received else {
                return Err(CodexAppServerError::Unavailable(format!(
                    "it ended before answering {method}"
                )));
            };
            let Some(answer) = parse_rpc_answer(&message, id) else {
                continue;
            };
            return match answer {
                JsonRpcAnswer::Ok(val) => Ok(val),
                JsonRpcAnswer::Err { code, message } => Err(CodexAppServerError::Request {
                    method: method.to_owned(),
                    rpc_code: code,
                    detail: message,
                }),
            };
        }
    }
}

/// Reads the account identity behind a Codex home via `codex app-server` `account/read`.
///
/// # Errors
///
/// Returns [`CodexAppServerError`] on unavailable binary, timeout, JSON-RPC error, or schema mismatch.
pub async fn read_codex_account(
    port: &dyn CodexAppServerPort,
    options: &CodexAppServerReadOptions,
) -> Result<CodexAccountRead, CodexAppServerError> {
    with_app_server(port, options, |rpc, version| async move {
        let raw = rpc
            .request("account/read", json!({ "refreshToken": false }))
            .await?;
        parse_account_read(&raw).map_err(|detail| CodexAppServerError::Protocol {
            method: "account/read".to_owned(),
            installed_version: version,
            detail,
        })
    })
    .await
}

/// Reads a Codex home's rate limits via `codex app-server` `account/rateLimits/read`.
///
/// # Errors
///
/// Returns [`CodexAppServerError`] on unavailable binary, timeout, JSON-RPC error, or schema mismatch.
pub async fn read_codex_rate_limits(
    port: &dyn CodexAppServerPort,
    options: &CodexAppServerReadOptions,
) -> Result<CodexRateLimitsRead, CodexAppServerError> {
    with_app_server(port, options, |rpc, version| async move {
        let raw = rpc.request("account/rateLimits/read", Value::Null).await?;
        parse_rate_limits_read(&raw).map_err(|detail| CodexAppServerError::Protocol {
            method: "account/rateLimits/read".to_owned(),
            installed_version: version,
            detail,
        })
    })
    .await
}

// ---------------------------------------------------------------------------
// Codex upstream call (`src/codex/upstream.ts`) & Route + Frontdoor Mount
// ---------------------------------------------------------------------------

/// Stable per-session UUID derived from `metadata.user_id`, falling back to `random_id()`.
#[must_use]
pub fn session_id_for(user_id: Option<&str>, random_id: &dyn Fn() -> String) -> String {
    let Some(uid) = user_id.filter(|s| !s.is_empty()) else {
        return random_id();
    };
    let digest = sha256(format!("agent-shim codex session\n{uid}").as_bytes());
    let h = hex(&digest);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Upstream header builder callback for Codex backends.
pub type CodexHeadersFn =
    Arc<dyn Fn(&CodexCredentials, &str) -> BTreeMap<String, String> + Send + Sync>;

/// Addressing + header builder for Codex backends.
#[derive(Clone)]
pub struct CodexUpstreamTarget {
    pub url: String,
    pub headers: CodexHeadersFn,
}

impl fmt::Debug for CodexUpstreamTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexUpstreamTarget")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// Standard ChatGPT Codex backend target (`chatgpt.com/backend-api/codex/responses`).
#[must_use]
pub fn codex_backend_target() -> CodexUpstreamTarget {
    CodexUpstreamTarget {
        url: CODEX_RESPONSES_URL.to_owned(),
        headers: Arc::new(|creds, session_id| {
            let mut h = BTreeMap::new();
            h.insert("Content-Type".to_owned(), "application/json".to_owned());
            h.insert("Accept".to_owned(), "text/event-stream".to_owned());
            h.insert(
                "Authorization".to_owned(),
                format!("Bearer {}", creds.access_token),
            );
            if let Some(ref acct) = creds.account_id {
                h.insert("chatgpt-account-id".to_owned(), acct.clone());
            }
            h.insert(
                "OpenAI-Beta".to_owned(),
                "responses=experimental".to_owned(),
            );
            h.insert("originator".to_owned(), "codex_cli_rs".to_owned());
            h.insert("session_id".to_owned(), session_id.to_owned());
            h
        }),
    }
}

/// OpenAI public Responses API target used by Sign in with ChatGPT grants.
#[must_use]
pub fn responses_api_target() -> CodexUpstreamTarget {
    CodexUpstreamTarget {
        url: SIWC_RESPONSES_URL.to_owned(),
        headers: Arc::new(|creds, _session_id| {
            let mut h = BTreeMap::new();
            h.insert("Content-Type".to_owned(), "application/json".to_owned());
            h.insert("Accept".to_owned(), "text/event-stream".to_owned());
            h.insert(
                "Authorization".to_owned(),
                format!("Bearer {}", creds.access_token),
            );
            h
        }),
    }
}

/// Everything a Codex upstream call needs.
#[derive(Clone)]
pub struct CodexUpstreamPorts {
    pub fetch: Arc<dyn UpstreamFetch>,
    pub auth: Arc<dyn CodexAuthStore>,
    pub headers_timeout_ms: u64,
    pub overall_timeout_ms: u64,
    pub random_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub target: Option<CodexUpstreamTarget>,
}

impl fmt::Debug for CodexUpstreamPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexUpstreamPorts")
            .field("headers_timeout_ms", &self.headers_timeout_ms)
            .field("overall_timeout_ms", &self.overall_timeout_ms)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl CodexUpstreamPorts {
    #[must_use]
    pub fn new(fetch: Arc<dyn UpstreamFetch>, auth: Arc<dyn CodexAuthStore>) -> Self {
        Self {
            fetch,
            auth,
            headers_timeout_ms: CODEX_HEADERS_TIMEOUT_MS,
            overall_timeout_ms: CODEX_UPSTREAM_TIMEOUT_MS,
            random_id: Arc::new(random_uuid_v4),
            target: None,
        }
    }
}

/// Executes `fetch` with a response-headers deadline, retrying once on header stall unless the
/// caller's `abort` fired first.
///
/// # Errors
///
/// Returns [`FetchError::Aborted`] on caller cancel or [`FetchError::Failed`] on upstream failure.
pub async fn fetch_until_headers(
    fetch: &dyn UpstreamFetch,
    headers_timeout_ms: u64,
    url: &str,
    init: UpstreamRequest,
) -> Result<UpstreamResponse, FetchError> {
    for attempt in 1u8..=2 {
        if init.abort.as_ref().is_some_and(|rx| *rx.borrow()) {
            return Err(FetchError::Aborted("request aborted".to_owned()));
        }
        let caller_abort = init.abort.clone();
        let req_clone = UpstreamRequest {
            method: init.method.clone(),
            headers: init.headers.clone(),
            body: init.body.clone(),
            timeout_ms: init.timeout_ms,
            abort: init.abort.clone(),
        };
        let header_dur = Duration::from_millis(headers_timeout_ms.max(1));
        tokio::select! {
            biased;
            () = wait_abort(caller_abort) => {
                return Err(FetchError::Aborted("request aborted".to_owned()));
            }
            res = fetch.fetch(url, req_clone) => {
                return res;
            }
            () = tokio::time::sleep(header_dur) => {
                if attempt == 1 {
                    continue;
                }
                return Err(FetchError::Failed(format!(
                    "response headers did not arrive within {headers_timeout_ms}ms"
                )));
            }
        }
    }
    unreachable!("two attempts max")
}

/// Calls Codex backend (`POST`), refreshing once through `ports.auth.refresh` on `401 Unauthorized`.
///
/// # Errors
///
/// Returns a string description if auth fails, caller aborts, or upstream errors.
pub async fn call_codex(
    ports: &CodexUpstreamPorts,
    request: &Value,
    session_id: &str,
    abort: Option<watch::Receiver<bool>>,
) -> Result<UpstreamResponse, FetchError> {
    let target = ports.target.clone().unwrap_or_else(codex_backend_target);
    let body = request.to_string();

    let send = |creds: CodexCredentials, abort: Option<watch::Receiver<bool>>| {
        let headers = (target.headers)(&creds, session_id);
        let url = target.url.clone();
        let body = body.clone();
        async move {
            fetch_until_headers(
                ports.fetch.as_ref(),
                ports.headers_timeout_ms,
                &url,
                UpstreamRequest {
                    method: Method::POST,
                    headers,
                    body: Some(body),
                    timeout_ms: Some(ports.overall_timeout_ms),
                    abort,
                },
            )
            .await
        }
    };

    let credentials = ports
        .auth
        .current()
        .await
        .map_err(|e| FetchError::Failed(e.0))?;
    let first = send(credentials.clone(), abort.clone()).await?;
    if first.status != 401 {
        return Ok(first);
    }
    let refreshed = ports
        .auth
        .refresh(&credentials.access_token)
        .await
        .map_err(|e| FetchError::Failed(e.0))?;
    send(refreshed, abort).await
}

/// Provider lookup outcome passed to [`CodexRoutePorts`].
#[derive(Clone, Debug)]
pub enum CodexProviderLookup {
    Ok(ResolvedCodexConfig),
    Err { status: u16, message: String },
}

/// Streaming or buffered transport-neutral route answer matching `src/codex/route.ts`.
pub enum CodexRouteBody {
    Text(String),
    Stream(tokio::sync::mpsc::Receiver<String>),
}

/// Transport-neutral answer from [`CodexRoute`].
pub struct CodexRouteResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: CodexRouteBody,
    pub requested_model: Option<String>,
}

/// Optional callback writing an updated Codex quota usage snapshot.
pub type WriteUsageSnapshotFn = Arc<dyn Fn(&Value) + Send + Sync>;

/// Ports injected into `create_codex_route`.
pub struct CodexRoutePorts {
    pub codex_cli: CodexUpstreamPorts,
    pub chatgpt_sign_in: CodexUpstreamPorts,
    pub load_provider: Arc<dyn Fn(&str) -> CodexProviderLookup + Send + Sync>,
    pub write_usage_snapshot: Option<WriteUsageSnapshotFn>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl fmt::Debug for CodexRoutePorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexRoutePorts").finish_non_exhaustive()
    }
}

impl CodexRoutePorts {
    fn upstream_for(&self, login: CodexLogin) -> &CodexUpstreamPorts {
        match login {
            CodexLogin::CodexCli => &self.codex_cli,
            CodexLogin::ChatgptSignIn => &self.chatgpt_sign_in,
        }
    }
}

fn codex_error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        _ => "api_error",
    }
}

fn codex_error_body(status: u16, message: &str) -> String {
    json!({
        "type": "error",
        "error": {
            "type": codex_error_type(status),
            "message": message,
        }
    })
    .to_string()
}

fn codex_error_response(
    status: u16,
    message: &str,
    extra: BTreeMap<String, String>,
) -> CodexRouteResponse {
    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    for (k, v) in extra {
        headers.insert(k, v);
    }
    CodexRouteResponse {
        status,
        headers,
        body: CodexRouteBody::Text(codex_error_body(status, message)),
        requested_model: None,
    }
}

fn error_frame(status: u16, message: &str) -> String {
    format!(
        "event: error\ndata: {}\n\n",
        codex_error_body(status, message)
    )
}

fn relay_failure(message: &str, code: Option<&str>) -> (u16, String) {
    if code == Some("context_length_exceeded") {
        (400, format!("Prompt is too long: {message}"))
    } else {
        (500, message.to_owned())
    }
}

/// Transport-neutral Codex translation route (`GET /healthz`, `POST /providers/<name>/v1/messages`,
/// `POST /providers/<name>/v1/messages/count_tokens`).
pub struct CodexRoute {
    ports: Arc<CodexRoutePorts>,
}

impl fmt::Debug for CodexRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexRoute").finish_non_exhaustive()
    }
}

/// Constructs a transport-neutral [`CodexRoute`].
#[must_use]
pub fn create_codex_route(ports: Arc<CodexRoutePorts>) -> CodexRoute {
    CodexRoute { ports }
}

impl CodexRoute {
    pub async fn handle(
        &self,
        method: &Method,
        path: &str,
        body: &str,
        abort: watch::Receiver<bool>,
    ) -> CodexRouteResponse {
        if *method == Method::GET && path == "/healthz" {
            let mut h = BTreeMap::new();
            h.insert("Content-Type".to_owned(), "text/plain".to_owned());
            return CodexRouteResponse {
                status: 200,
                headers: h,
                body: CodexRouteBody::Text("ok".to_owned()),
                requested_model: None,
            };
        }
        if *method != Method::POST {
            return codex_error_response(
                405,
                &format!("unsupported {method} {path}"),
                BTreeMap::new(),
            );
        }
        let Some((provider_name, rest)) = parse_provider_path(path) else {
            return codex_error_response(
                404,
                &format!("no such endpoint: {path}"),
                BTreeMap::new(),
            );
        };
        if rest != "/v1/messages" && rest != "/v1/messages/count_tokens" {
            return codex_error_response(
                404,
                &format!("no such endpoint: {path}"),
                BTreeMap::new(),
            );
        }
        let config = match (self.ports.load_provider)(&provider_name) {
            CodexProviderLookup::Ok(cfg) => cfg,
            CodexProviderLookup::Err { status, message } => {
                return codex_error_response(status, &message, BTreeMap::new());
            }
        };
        let raw_val: Value = match serde_json::from_str(body) {
            Ok(v) => v,
            Err(err) => {
                return codex_error_response(
                    400,
                    &format!("request body is not JSON: {err}"),
                    BTreeMap::new(),
                );
            }
        };
        if rest == "/v1/messages/count_tokens" {
            if !is_count_tokens_request(&raw_val) {
                return codex_error_response(400, "not a count_tokens request", BTreeMap::new());
            }
            let obj = raw_val.as_object();
            let summary = json!({
                "system": obj.and_then(|o| o.get("system")).cloned().unwrap_or(Value::Null),
                "messages": obj.and_then(|o| o.get("messages")).cloned().unwrap_or(Value::Null),
                "tools": obj.and_then(|o| o.get("tools")).cloned().unwrap_or(Value::Null),
            })
            .to_string();
            let input_tokens = summary.len().div_ceil(CHARS_PER_TOKEN);
            let mut h = BTreeMap::new();
            h.insert("Content-Type".to_owned(), "application/json".to_owned());
            return CodexRouteResponse {
                status: 200,
                headers: h,
                body: CodexRouteBody::Text(json!({ "input_tokens": input_tokens }).to_string()),
                requested_model: None,
            };
        }

        let messages_req = match parse_messages_request(&raw_val) {
            Ok(req) => req,
            Err(err) => {
                return codex_error_response(
                    400,
                    &format!("not an Anthropic Messages request: {err}"),
                    BTreeMap::new(),
                );
            }
        };
        let requested_model = messages_req.model.clone().unwrap_or_default();
        let upstream_ports = self.ports.upstream_for(config.login);
        let translated = translate_request(&messages_req, &config);
        let upstream_model = translated
            .request
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let effort_label = translated
            .request
            .get("reasoning")
            .and_then(|r| r.get("effort"))
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_owned();
        let started = (self.ports.now_ms)();
        let sid = session_id_for(
            messages_req.user_id.as_deref(),
            upstream_ports.random_id.as_ref(),
        );

        let upstream = match call_codex(
            upstream_ports,
            &translated.request,
            &sid,
            Some(abort.clone()),
        )
        .await
        {
            Ok(resp) => resp,
            Err(FetchError::Aborted(_)) => {
                return codex_error_response(499, "client disconnected", BTreeMap::new());
            }
            Err(FetchError::Failed(msg)) => {
                let elapsed = ((self.ports.now_ms)() - started).max(0.0);
                (self.ports.log)(&format!(
                    "{upstream_model} upstream fetch failed after {elapsed}ms: {msg}"
                ));
                return codex_error_response(
                    502,
                    &format!("codex backend unreachable: {msg}"),
                    BTreeMap::new(),
                );
            }
        };

        let write_snapshot = |hdrs: &BTreeMap<String, String>, q_err: Option<&CodexErrorDetail>| {
            if let Some(ref writer) = self.ports.write_usage_snapshot
                && let Some(snap) = build_usage_snapshot(hdrs, q_err, (self.ports.now_ms)())
            {
                writer(&snap);
            }
        };

        let up_status = upstream.status;
        let up_ok = upstream.ok();
        let up_headers = upstream.headers.clone();

        if !up_ok {
            let detail: String = upstream
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(UPSTREAM_DETAIL_CHARS)
                .collect();
            let quota_error = serde_json::from_str::<Value>(&detail)
                .ok()
                .and_then(|v| parse_codex_error_envelope(&v));
            let rejected = up_status == 429;
            let retry_after = rejected
                .then(|| retry_after_seconds(&up_headers, quota_error.as_ref()))
                .flatten();
            let elapsed = ((self.ports.now_ms)() - started).max(0.0);
            let short_detail: String = detail.chars().take(UPSTREAM_LOG_DETAIL_CHARS).collect();
            (self.ports.log)(&format!(
                "{upstream_model} upstream {up_status} {elapsed}ms: {short_detail}"
            ));
            write_snapshot(&up_headers, quota_error.as_ref());
            let mut extra = quota_headers(&up_headers);
            extra.extend(unified_quota_headers(
                &up_headers,
                rejected,
                quota_error.as_ref(),
            ));
            if let Some(ra) = retry_after {
                extra.insert("retry-after".to_owned(), ra.to_string());
            }
            return codex_error_response(up_status, &format!("codex backend: {detail}"), extra);
        }

        write_snapshot(&up_headers, None);

        let mut quota = quota_headers(&up_headers);
        quota.extend(unified_quota_headers(&up_headers, false, None));
        let mut relay = CodexRelay::new(requested_model, translated.tool_names);
        let random_id = Arc::clone(&upstream_ports.random_id);
        let log = Arc::clone(&self.ports.log);
        let now_ms = Arc::clone(&self.ports.now_ms);
        let streaming = messages_req.stream == Some(true);

        if streaming {
            let mut headers = quota;
            headers.insert("Content-Type".to_owned(), "text/event-stream".to_owned());
            headers.insert("Cache-Control".to_owned(), "no-cache".to_owned());
            headers.insert("Connection".to_owned(), "keep-alive".to_owned());
            let (tx, rx) = tokio::sync::mpsc::channel(32);
            let mut up_body = upstream.body;
            let abort_rx = abort;
            tokio::spawn(async move {
                let mut parser = SseJsonParser::new();
                let mut completed = false;
                let mut fallback = || format!("msg_{}", random_id());
                loop {
                    let next_frame = tokio::select! {
                        biased;
                        () = wait_abort(Some(abort_rx.clone())) => return,
                        f = up_body.frame() => f,
                    };
                    match next_frame {
                        Some(Ok(frame)) => {
                            let Some(data) = frame.data_ref() else {
                                continue;
                            };
                            for raw in parser.push(data) {
                                let Some(event) = parse_codex_event(&raw) else {
                                    continue;
                                };
                                let step = relay.push(&event, &mut fallback);
                                for sse in &step.frames {
                                    if tx.send(render_sse_frame(sse)).await.is_err() {
                                        return;
                                    }
                                }
                                if let Some(done) = step.completed {
                                    let elapsed = (now_ms() - started).max(0.0);
                                    let stop_reason = done
                                        .message
                                        .get("stop_reason")
                                        .and_then(Value::as_str)
                                        .unwrap_or("end_turn");
                                    let u = done.usage.unwrap_or_default();
                                    log(&format!(
                                        "{upstream_model} ok {elapsed}ms effort={effort_label} stop={stop_reason} in={} cached={} cache_write={} out={}",
                                        u.input_tokens,
                                        u.cached_tokens,
                                        u.cache_write_tokens,
                                        u.output_tokens,
                                    ));
                                    completed = true;
                                    break;
                                }
                                if let Some(failed) = step.failed {
                                    log(&format!(
                                        "{upstream_model} stream error: {}",
                                        failed.message
                                    ));
                                    let (st, msg) =
                                        relay_failure(&failed.message, failed.code.as_deref());
                                    let _ = tx.send(error_frame(st, &msg)).await;
                                    completed = true;
                                    break;
                                }
                            }
                            if completed {
                                break;
                            }
                        }
                        Some(Err(err)) => {
                            if *abort_rx.borrow() {
                                return;
                            }
                            log(&format!("{upstream_model} stream relay failed: {err}"));
                            let _ = tx
                                .send(error_frame(502, &format!("stream relay failed: {err}")))
                                .await;
                            return;
                        }
                        None => break,
                    }
                }
                if !completed {
                    for raw in parser.finish() {
                        let Some(event) = parse_codex_event(&raw) else {
                            continue;
                        };
                        let step = relay.push(&event, &mut fallback);
                        for sse in &step.frames {
                            if tx.send(render_sse_frame(sse)).await.is_err() {
                                return;
                            }
                        }
                        if step.completed.is_some() || step.failed.is_some() {
                            if let Some(failed) = step.failed {
                                let (st, msg) =
                                    relay_failure(&failed.message, failed.code.as_deref());
                                let _ = tx.send(error_frame(st, &msg)).await;
                            }
                            completed = true;
                            break;
                        }
                    }
                }
                if !completed {
                    let elapsed = (now_ms() - started).max(0.0);
                    log(&format!(
                        "{upstream_model} stream ended without completing after {elapsed}ms"
                    ));
                    let _ = tx
                        .send(error_frame(
                            502,
                            "codex backend stream ended without completing",
                        ))
                        .await;
                }
            });
            return CodexRouteResponse {
                status: 200,
                headers,
                body: CodexRouteBody::Stream(rx),
                requested_model: None,
            };
        }

        // Non-streaming accumulation.
        let mut parser = SseJsonParser::new();
        let mut up_body = upstream.body;
        let mut fallback = || format!("msg_{}", random_id());
        loop {
            let next_frame = tokio::select! {
                biased;
                () = wait_abort(Some(abort.clone())) => {
                    return codex_error_response(499, "client disconnected", BTreeMap::new());
                }
                f = up_body.frame() => f,
            };
            match next_frame {
                Some(Ok(frame)) => {
                    let Some(data) = frame.data_ref() else {
                        continue;
                    };
                    for raw in parser.push(data) {
                        let Some(event) = parse_codex_event(&raw) else {
                            continue;
                        };
                        let step = relay.push(&event, &mut fallback);
                        if let Some(done) = step.completed {
                            let elapsed = (now_ms() - started).max(0.0);
                            let stop_reason = done
                                .message
                                .get("stop_reason")
                                .and_then(Value::as_str)
                                .unwrap_or("end_turn");
                            let u = done.usage.unwrap_or_default();
                            log(&format!(
                                "{upstream_model} ok {elapsed}ms effort={effort_label} stop={stop_reason} in={} cached={} cache_write={} out={}",
                                u.input_tokens,
                                u.cached_tokens,
                                u.cache_write_tokens,
                                u.output_tokens,
                            ));
                            let mut headers = quota;
                            headers
                                .insert("Content-Type".to_owned(), "application/json".to_owned());
                            return CodexRouteResponse {
                                status: 200,
                                headers,
                                body: CodexRouteBody::Text(done.message.to_string()),
                                requested_model: None,
                            };
                        }
                        if let Some(failed) = step.failed {
                            log(&format!(
                                "{upstream_model} stream error: {}",
                                failed.message
                            ));
                            let (st, msg) = relay_failure(&failed.message, failed.code.as_deref());
                            return codex_error_response(st, &msg, BTreeMap::new());
                        }
                    }
                }
                Some(Err(err)) => {
                    if *abort.borrow() {
                        return codex_error_response(499, "client disconnected", BTreeMap::new());
                    }
                    log(&format!("{upstream_model} stream relay failed: {err}"));
                    return codex_error_response(
                        502,
                        &format!("stream relay failed: {err}"),
                        BTreeMap::new(),
                    );
                }
                None => break,
            }
        }
        for raw in parser.finish() {
            let Some(event) = parse_codex_event(&raw) else {
                continue;
            };
            let step = relay.push(&event, &mut fallback);
            if let Some(done) = step.completed {
                let mut headers = quota;
                headers.insert("Content-Type".to_owned(), "application/json".to_owned());
                return CodexRouteResponse {
                    status: 200,
                    headers,
                    body: CodexRouteBody::Text(done.message.to_string()),
                    requested_model: None,
                };
            }
            if let Some(failed) = step.failed {
                let (st, msg) = relay_failure(&failed.message, failed.code.as_deref());
                return codex_error_response(st, &msg, BTreeMap::new());
            }
        }
        let elapsed = (now_ms() - started).max(0.0);
        log(&format!(
            "{upstream_model} stream ended without completing after {elapsed}ms"
        ));
        codex_error_response(
            502,
            "codex backend stream ended without completing",
            BTreeMap::new(),
        )
    }
}

/// Mounts [`CodexRoute`] onto the front-door pipeline (`src/frontdoor/codexMount.ts`).
pub struct CodexRouteMount {
    name: String,
    upstream_base: String,
    route: CodexRoute,
}

impl fmt::Debug for CodexRouteMount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexRouteMount")
            .field("name", &self.name)
            .field("upstream_base", &self.upstream_base)
            .finish_non_exhaustive()
    }
}

/// Constructs a front-door route mounting the Codex Messages->Responses translator.
#[must_use]
pub fn create_codex_route_mount(
    ports: Arc<CodexRoutePorts>,
    upstream_base: impl Into<String>,
    provider: &str,
) -> Arc<dyn FrontDoorRoute> {
    Arc::new(CodexRouteMount {
        name: format!("codex:{provider}"),
        upstream_base: upstream_base.into(),
        route: create_codex_route(ports),
    })
}

pub(crate) fn extract_pathname(url_or_path: &str) -> &str {
    let no_query = url_or_path.split('?').next().unwrap_or(url_or_path);
    if let Some(after_scheme) = no_query.split_once("://").map(|(_, rest)| rest) {
        match after_scheme.find('/') {
            Some(idx) => &after_scheme[idx..],
            None => "/",
        }
    } else if no_query.is_empty() {
        "/"
    } else {
        no_query
    }
}

pub(crate) async fn write_route_response_body(
    status: u16,
    headers: BTreeMap<String, String>,
    body: CodexRouteBody,
    response: &dyn RoutedResponse,
    abort: &watch::Receiver<bool>,
) {
    response.start(status, headers);
    match body {
        CodexRouteBody::Text(text) => {
            if !*abort.borrow() {
                response.write(Bytes::from(text)).await;
            }
            response.end().await;
        }
        CodexRouteBody::Stream(mut rx) => {
            while let Some(chunk) = rx.recv().await {
                if *abort.borrow() {
                    return;
                }
                response.write(Bytes::from(chunk)).await;
            }
            response.end().await;
        }
    }
}

impl FrontDoorRoute for CodexRouteMount {
    fn name(&self) -> &str {
        &self.name
    }

    fn headroom_eligible(&self) -> bool {
        true
    }

    fn headroom_upstream(&self) -> Option<&str> {
        Some(&self.upstream_base)
    }

    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let body_bytes = match read_capped_body(request.body, CODEX_MAX_BODY_BYTES).await {
                Ok(CappedBody::Read(b)) => b,
                Ok(CappedBody::TooLarge) => {
                    let mut h = BTreeMap::new();
                    h.insert("Content-Type".to_owned(), "application/json".to_owned());
                    response.start(413, h);
                    response
                        .write(Bytes::from(codex_error_body(413, "request body too large")))
                        .await;
                    response.end().await;
                    return;
                }
                Err(err) => {
                    let mut h = BTreeMap::new();
                    h.insert("Content-Type".to_owned(), "application/json".to_owned());
                    response.start(400, h);
                    response
                        .write(Bytes::from(codex_error_body(400, &err)))
                        .await;
                    response.end().await;
                    return;
                }
            };
            let body_str = String::from_utf8_lossy(&body_bytes).into_owned();
            let path = extract_pathname(&request.url);
            let routed = self
                .route
                .handle(&request.method, path, &body_str, request.abort.clone())
                .await;
            if *request.abort.borrow() {
                return;
            }
            write_route_response_body(
                routed.status,
                routed.headers,
                routed.body,
                response.as_ref(),
                &request.abort,
            )
            .await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_shim_core::codex_core::translate::resolve_codex_config;
    use agent_shim_net::http_client::channel_body;
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct MemAuthFs {
        files: Mutex<BTreeMap<PathBuf, String>>,
    }

    impl CodexAuthFs for MemAuthFs {
        fn read(&self, file_path: &Path) -> Result<Option<String>, String> {
            Ok(self.files.lock().unwrap().get(file_path).cloned())
        }

        fn write_private(&self, file_path: &Path, contents: &str) -> Result<(), String> {
            self.files
                .lock()
                .unwrap()
                .insert(file_path.to_path_buf(), contents.to_owned());
            Ok(())
        }

        fn rename(&self, from: &Path, to: &Path) -> Result<(), String> {
            let mut g = self.files.lock().unwrap();
            let data = g.remove(from).ok_or_else(|| "missing temp".to_owned())?;
            g.insert(to.to_path_buf(), data);
            Ok(())
        }
    }

    type ScriptedResponder =
        Arc<dyn Fn(&str, &UpstreamRequest) -> Result<UpstreamResponse, FetchError> + Send + Sync>;

    struct ScriptedFetch {
        responder: ScriptedResponder,
    }

    impl UpstreamFetch for ScriptedFetch {
        fn fetch<'a>(
            &'a self,
            url: &'a str,
            init: UpstreamRequest,
        ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, FetchError>> + Send + 'a>>
        {
            let url = url.to_owned();
            let res = (self.responder)(&url, &init);
            Box::pin(async move { res })
        }
    }

    #[tokio::test]
    async fn cli_auth_store_coalesces_concurrent_refreshes_and_detects_cli_race() {
        let fs = Arc::new(MemAuthFs::default());
        let auth_path = PathBuf::from("/tmp/codex/auth.json");
        fs.write_private(
            &auth_path,
            r#"{"tokens":{"access_token":"old-tok","refresh_token":"rt-1","account_id":"acct-1"},"extra":"kept"}"#,
        )
        .unwrap();

        let refresh_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = Arc::clone(&refresh_calls);
        let notify = Arc::new(tokio::sync::Notify::new());
        let notify_c = Arc::clone(&notify);

        struct SlowRefreshFetch {
            calls: Arc<std::sync::atomic::AtomicUsize>,
            gate: Arc<tokio::sync::Notify>,
        }
        impl UpstreamFetch for SlowRefreshFetch {
            fn fetch<'a>(
                &'a self,
                _url: &'a str,
                _init: UpstreamRequest,
            ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, FetchError>> + Send + 'a>>
            {
                Box::pin(async move {
                    self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    self.gate.notified().await;
                    Ok(UpstreamResponse::from_bytes(
                        200,
                        BTreeMap::new(),
                        Bytes::from_static(br#"{"access_token":"new-tok","refresh_token":"rt-2"}"#),
                    ))
                })
            }
        }

        let store = Arc::new(CodexCliAuthStore::new(
            auth_path.clone(),
            CodexCliAuthPorts {
                fs: Arc::clone(&fs) as Arc<dyn CodexAuthFs>,
                fetch: Arc::new(SlowRefreshFetch {
                    calls: calls_ref,
                    gate: notify_c,
                }),
                now_ms: Arc::new(|| 1_700_000_000_000.0),
                temp_suffix: "p1".to_owned(),
            },
        ));

        let s1 = Arc::clone(&store);
        let s2 = Arc::clone(&store);
        let h1 = tokio::spawn(async move { s1.refresh("old-tok").await });
        let h2 = tokio::spawn(async move { s2.refresh("old-tok").await });
        tokio::task::yield_now().await;
        notify.notify_waiters();
        let (r1, r2) = tokio::join!(h1, h2);
        let c1 = r1.unwrap().unwrap();
        let c2 = r2.unwrap().unwrap();
        assert_eq!(c1.access_token, "new-tok");
        assert_eq!(c2, c1);
        assert_eq!(refresh_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Preserves unknown fields on disk
        let updated = fs.read(&auth_path).unwrap().unwrap();
        assert!(updated.contains("\"extra\": \"kept\""));
        // If Codex CLI already refreshed to "cli-tok", store reuses it without hitting network
        fs.write_private(
            &auth_path,
            r#"{"tokens":{"access_token":"cli-tok","refresh_token":"rt-cli"}}"#,
        )
        .unwrap();
        let reused = store.refresh("new-tok").await.unwrap();
        assert_eq!(reused.access_token, "cli-tok");
        assert_eq!(refresh_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn siwc_pkce_authorize_url_and_callback_validation_work() {
        let pkce = new_pkce(&|n| Ok(vec![0xab; n])).unwrap();
        assert!(!pkce.verifier.contains('='));
        assert!(!pkce.challenge.contains('='));
        let url = build_authorize_url(&AuthorizeRequest {
            client_id: None,
            agent_name: "agent-shim".to_owned(),
            redirect_uri: "http://127.0.0.1:1455/auth/callback".to_owned(),
            state: "st-1".to_owned(),
            nonce: "nc-1".to_owned(),
            challenge: pkce.challenge,
            returning: None,
        });
        assert!(url.starts_with(SIWC_AUTHORIZE_URL));
        assert!(url.contains("client_id=dynamic_agent_client"));
        assert!(url.contains("agent_name_hint=agent-shim"));

        let cb = parse_callback(
            "/auth/callback?code=c-123&state=st-1&client_id=cl-9&scope=openid+chatgpt.tokens.use.direct",
            "st-1",
        )
        .unwrap();
        assert_eq!(cb.code, "c-123");
        assert_eq!(cb.client_id.as_deref(), Some("cl-9"));
        assert!(cb.scopes.contains(&SIWC_PLAN_SCOPE.to_owned()));
        assert!(parse_callback("/auth/callback?code=c&state=wrong", "st-1").is_err());
    }

    #[tokio::test]
    async fn siwc_store_refreshes_near_expiry_and_enforces_plan_scope() {
        let fs = Arc::new(MemAuthFs::default());
        let path = PathBuf::from("/tmp/siwc.json");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let fetch = Arc::new(ScriptedFetch {
            responder: Arc::new(move |url, _req| {
                assert_eq!(url, SIWC_TOKEN_URL);
                calls_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(UpstreamResponse::from_bytes(
                    200,
                    BTreeMap::new(),
                    Bytes::from_static(
                        br#"{"access_token":"fresh-siwc","refresh_token":"rt-new","expires_in":3600,"scope":"openid chatgpt.tokens.use.direct"}"#,
                    ),
                ))
            }),
        });
        let siwc = Arc::new(SiwcPorts {
            fetch,
            random_bytes: Arc::new(|n| Ok(vec![7; n])),
            now_ms: Arc::new(|| 100_000.0),
        });
        let store = SiwcStore::new(path, fs, siwc, "s1");
        store
            .write(&SiwcFile {
                registered_client_id: Some("cl-1".to_owned()),
                grant: Some(SiwcGrant {
                    client_id: "cl-1".to_owned(),
                    sub: "sub-1".to_owned(),
                    email: Some("u@example.com".to_owned()),
                    id_token: "id.tok.sig".to_owned(),
                    access_token: "expiring-tok".to_owned(),
                    refresh_token: "rt-old".to_owned(),
                    scopes: vec!["openid".to_owned(), SIWC_PLAN_SCOPE.to_owned()],
                    expires_at: 120_000.0, // within 60s margin
                }),
            })
            .unwrap();
        let creds = store.current().await.unwrap();
        assert_eq!(creds.access_token, "fresh-siwc");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn app_server_readers_validate_handshake_account_and_rate_limits() {
        struct MockConn {
            inbound: Mutex<Vec<Value>>,
            replies: AsyncMutex<mpsc::UnboundedReceiver<Value>>,
            reply_tx: mpsc::UnboundedSender<Value>,
        }
        impl CodexAppServerConnection for MockConn {
            fn send<'a>(
                &'a self,
                message: Value,
            ) -> Pin<Box<dyn Future<Output = Result<(), CodexAppServerError>> + Send + 'a>>
            {
                let id = message.get("id").and_then(Value::as_u64);
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.inbound.lock().unwrap().push(message);
                if let Some(id) = id {
                    let result = match method.as_str() {
                        "initialize" => json!({ "userAgent": "codex/0.160.0 (Linux)" }),
                        "account/read" => json!({
                            "account": { "type": "chatgpt", "email": "dev@example.com", "planType": "plus" },
                            "requiresOpenaiAuth": false
                        }),
                        "account/rateLimits/read" => json!({
                            "rateLimits": {
                                "limitId": "codex",
                                "primary": { "usedPercent": 12.5, "resetsAt": 1700003600, "windowDurationMins": 300 }
                            }
                        }),
                        _ => Value::Null,
                    };
                    let _ = self.reply_tx.send(json!({ "id": id, "result": result }));
                }
                Box::pin(async { Ok(()) })
            }
            fn receive<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<Value>> + Send + 'a>> {
                Box::pin(async move { self.replies.lock().await.recv().await })
            }
            fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
                Box::pin(async {})
            }
        }
        struct MockPort;
        impl CodexAppServerPort for MockPort {
            fn open<'a>(
                &'a self,
                _bin: &'a str,
                _codex_home: &'a str,
            ) -> Pin<
                Box<
                    dyn Future<
                            Output = Result<Box<dyn CodexAppServerConnection>, CodexAppServerError>,
                        > + Send
                        + 'a,
                >,
            > {
                let (tx, rx) = mpsc::unbounded_channel();
                // Push an interleaved notification before real replies to verify filtering.
                let _ = tx.send(json!({ "method": "heartbeat" }));
                Box::pin(async move {
                    Ok(Box::new(MockConn {
                        inbound: Mutex::new(Vec::new()),
                        replies: AsyncMutex::new(rx),
                        reply_tx: tx,
                    }) as Box<dyn CodexAppServerConnection>)
                })
            }
        }

        let opts = CodexAppServerReadOptions {
            codex_home: "/tmp/codex".to_owned(),
            ..CodexAppServerReadOptions::default()
        };
        let acct = read_codex_account(&MockPort, &opts).await.unwrap();
        assert_eq!(
            acct.account,
            Some(CodexAccount::Chatgpt {
                email: Some("dev@example.com".to_owned()),
                plan_type: "plus".to_owned()
            })
        );
        let limits = read_codex_rate_limits(&MockPort, &opts).await.unwrap();
        assert_eq!(limits.rate_limits.primary.unwrap().used_percent, 12.5);
    }

    #[tokio::test]
    async fn codex_route_retries_401_streams_sse_and_writes_quota_snapshot() {
        let auth_fs = Arc::new(MemAuthFs::default());
        let auth_path = PathBuf::from("/tmp/auth.json");
        auth_fs
            .write_private(
                &auth_path,
                r#"{"tokens":{"access_token":"tok-1","refresh_token":"rt-1","account_id":"acct-1"}}"#,
            )
            .unwrap();

        let fetch = Arc::new(ScriptedFetch {
            responder: Arc::new(|url, req| {
                if url == CODEX_TOKEN_URL {
                    return Ok(UpstreamResponse::from_bytes(
                        200,
                        BTreeMap::new(),
                        Bytes::from_static(br#"{"access_token":"tok-2","refresh_token":"rt-2"}"#),
                    ));
                }
                let auth = req.headers.get("Authorization").map(String::as_str);
                if auth == Some("Bearer tok-1") {
                    return Ok(UpstreamResponse::from_bytes(
                        401,
                        BTreeMap::new(),
                        Bytes::from_static(b"expired"),
                    ));
                }
                assert_eq!(auth, Some("Bearer tok-2"));
                let (tx, rx) = mpsc::channel(8);
                tokio::spawn(async move {
                    let sse = concat!(
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
                        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\n",
                        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hello\"}\n\n",
                        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
                    );
                    let _ = tx.send(Ok(Bytes::from_static(sse.as_bytes()))).await;
                });
                let mut hdr = BTreeMap::new();
                hdr.insert(
                    "x-codex-primary-window-minutes".to_owned(),
                    "300".to_owned(),
                );
                hdr.insert("x-codex-primary-used-percent".to_owned(), "25".to_owned());
                hdr.insert(
                    "x-codex-primary-reset-at".to_owned(),
                    "1700003600".to_owned(),
                );
                Ok(UpstreamResponse {
                    status: 200,
                    headers: hdr,
                    body: channel_body(rx),
                })
            }),
        });

        let store = Arc::new(CodexCliAuthStore::new(
            auth_path,
            CodexCliAuthPorts {
                fs: auth_fs.clone(),
                fetch: fetch.clone(),
                now_ms: Arc::new(|| 1_700_000_000_000.0),
                temp_suffix: "c1".to_owned(),
            },
        ));
        let upstream = CodexUpstreamPorts::new(fetch, store);
        let snaps = Arc::new(Mutex::new(Vec::<Value>::new()));
        let snaps_c = Arc::clone(&snaps);
        let route = create_codex_route(Arc::new(CodexRoutePorts {
            codex_cli: upstream.clone(),
            chatgpt_sign_in: upstream,
            load_provider: Arc::new(|name| {
                assert_eq!(name, "codex");
                CodexProviderLookup::Ok(resolve_codex_config(None))
            }),
            write_usage_snapshot: Some(Arc::new(move |snap| {
                snaps_c.lock().unwrap().push(snap.clone());
            })),
            now_ms: Arc::new(|| 1_700_000_000_000.0),
            log: Arc::new(|_| {}),
        }));

        let (_tx, abort) = watch::channel(false);
        let resp = route
            .handle(
                &Method::POST,
                "/providers/codex/v1/messages",
                r#"{"model":"claude-sonnet-4-6","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
                abort,
            )
            .await;
        assert_eq!(resp.status, 200);
        assert_eq!(snaps.lock().unwrap().len(), 1);
        let CodexRouteBody::Stream(mut rx) = resp.body else {
            panic!("expected stream body");
        };
        let mut combined = String::new();
        while let Some(chunk) = rx.recv().await {
            combined.push_str(&chunk);
        }
        assert!(combined.contains("message_start"));
        assert!(combined.contains("hello"));
        assert!(combined.contains("message_stop"));
    }
}
