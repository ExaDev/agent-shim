//! Antigravity `agy` keychain envelope resolver, quota cache, Cloud Code / Vertex / Gemini
//! SSE client, local ACP JSON-RPC client, and Anthropic Messages translation mount matching
//! `src/antigravity/{agyCredential,quota,cloudUpstream,localUpstream,route}.ts` and
//! `src/frontdoor/antigravityMount.ts`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::Method;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use agent_shim_core::antigravity_core::quota::{
    AntigravityQuotaMap, age_quota_map, antigravity_quota_exhaustion,
    parse_agy_credential_envelope, parse_quota_exhaustion, parse_quota_summary_response,
    parse_retry_after_default_seconds, quota_with_exhaustions, unified_antigravity_quota_headers,
};
use agent_shim_core::antigravity_core::recursive_schema::relax_rejected_recursive_property;
use agent_shim_core::antigravity_core::relay::{AntigravityRelay, render_sse_frame};
use agent_shim_core::antigravity_core::signatures::SignatureStore;
use agent_shim_core::antigravity_core::translate::{
    AntigravityMode, AntigravityRouting, CCPA_DEFAULT_PROJECT_ID, CCPA_ENDPOINT, CCPA_USER_AGENT,
    ResolvedAntigravityConfig, build_cloud_headers, build_cloud_request_body, build_cloud_url,
    parse_cloud_sse_line, translate_request,
};
use agent_shim_core::codex_core::anthropic::parse_messages_request;
use agent_shim_core::credentials::{
    CREDENTIAL_UNAVAILABLE_EXIT, CredentialResolution, CredentialSource, CredentialTarget,
};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::spawn_fault;
use agent_shim_core::usage::unified_refusal::RefusedWindow;
use agent_shim_net::http_server::random_uuid_v4;

use crate::codex::{
    CodexRouteBody, CodexRouteResponse, FetchError, UpstreamFetch, UpstreamRequest,
    extract_pathname, now_epoch_ms, wait_abort, write_route_response_body,
};
use crate::request_scan::{CappedBody, read_capped_body};
use crate::route::{
    FrontDoorRoute, ModelChoice, RoutedRequest, RoutedResponse, parse_provider_path,
};

/// Request body cap for Antigravity translation mounts (`64 MiB`).
pub const ANTIGRAVITY_MAX_BODY_BYTES: usize = 67_108_864;
/// How many sessions' last routed model alias selections are remembered (`256`).
pub const ROUTING_MEMORY_SESSIONS: usize = 256;
/// Maximum schema-relaxation retry iterations when upstream rejects recursive schemas (`32`).
pub const MAX_SCHEMA_RETRIES: usize = 32;
/// Default quota refresh TTL (`60_000 ms`).
pub const ANTIGRAVITY_QUOTA_REFRESH_MS: f64 = 60_000.0;

const AGY_KEYCHAIN_SERVICE: &str = "gemini";
const AGY_KEYCHAIN_ACCOUNT: &str = "antigravity";
const AGY_COMMAND_TIMEOUT_MS: u64 = 30_000;
const KEYCHAIN_COMMAND_TIMEOUT_MS: u64 = 10_000;
const MS_PER_SECOND: f64 = 1_000.0;

// ---------------------------------------------------------------------------
// `agy` Keychain Credential Envelope Resolver (`src/antigravity/agyCredential.ts`)
// ---------------------------------------------------------------------------

/// Result of running a subprocess command asynchronously.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Async command runner abstraction used by `AgyCredentialResolver` and async credential ports.
pub trait AsyncCommandPort: Send + Sync {
    fn run_command<'a>(
        &'a self,
        argv: &'a [String],
        timeout: Duration,
        interactive: bool,
    ) -> Pin<Box<dyn Future<Output = CommandOutput> + Send + 'a>>;
}

/// Real OS process runner backed by `tokio::process::Command`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealAsyncCommandPort;

impl AsyncCommandPort for RealAsyncCommandPort {
    fn run_command<'a>(
        &'a self,
        argv: &'a [String],
        timeout: Duration,
        interactive: bool,
    ) -> Pin<Box<dyn Future<Output = CommandOutput> + Send + 'a>> {
        Box::pin(async move {
            let failed = |stderr: String| CommandOutput {
                status: None,
                timed_out: false,
                stdout: String::new(),
                stderr,
            };
            let Some((program, args)) = argv.split_first() else {
                return failed("empty command".to_owned());
            };
            let mut cmd = Command::new(program);
            cmd.args(args).stdout(Stdio::piped()).kill_on_drop(true);
            // An interactive run keeps the terminal for what it asks the person; only its answer is captured.
            if interactive {
                cmd.stdin(Stdio::inherit()).stderr(Stdio::inherit());
            } else {
                cmd.stdin(Stdio::null()).stderr(Stdio::piped());
            }
            let child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) => return failed(spawn_fault::failure("spawn", program, &err)),
            };
            #[cfg(unix)]
            let pid = child.id();
            let finished = child.wait_with_output();
            tokio::pin!(finished);
            match tokio::time::timeout(timeout, &mut finished).await {
                Ok(Ok(out)) => CommandOutput {
                    status: out.status.code(),
                    timed_out: false,
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                },
                Ok(Err(err)) => failed(err.to_string()),
                Err(_) => {
                    // The command is asked to end and waited for, so it has gone before the answer does; where there is no signal to send, dropping it kills it.
                    #[cfg(unix)]
                    if let Some(pid) = pid {
                        let _ = agent_shim_os::process::terminate_pid(pid);
                        let _ = finished.await;
                    }
                    CommandOutput {
                        status: None,
                        timed_out: true,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                }
            }
        })
    }
}

fn is_agy_keychain_source(res: &CredentialResolution) -> bool {
    matches!(
        res,
        CredentialResolution::Resolved(cred)
            if matches!(
                &cred.source,
                CredentialSource::Keychain { keychain, .. }
                    if keychain.service == AGY_KEYCHAIN_SERVICE
                        && keychain.account.as_deref() == Some(AGY_KEYCHAIN_ACCOUNT)
            )
    )
}

/// Single-flight `go-keyring-base64:` keychain envelope resolver and refresher for `agy` credentials.
pub struct AgyCredentialResolver {
    cmd: Arc<dyn AsyncCommandPort>,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    in_flight: Mutex<Option<watch::Receiver<Option<CredentialResolution>>>>,
}

impl fmt::Debug for AgyCredentialResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgyCredentialResolver")
            .finish_non_exhaustive()
    }
}

impl AgyCredentialResolver {
    #[must_use]
    pub fn new(cmd: Arc<dyn AsyncCommandPort>, now_ms: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        Self {
            cmd,
            now_ms,
            in_flight: Mutex::new(None),
        }
    }

    async fn read_envelope_raw(&self) -> Option<String> {
        let argv = vec![
            "security".to_owned(),
            "find-generic-password".to_owned(),
            "-s".to_owned(),
            AGY_KEYCHAIN_SERVICE.to_owned(),
            "-a".to_owned(),
            AGY_KEYCHAIN_ACCOUNT.to_owned(),
            "-w".to_owned(),
        ];
        let out = self
            .cmd
            .run_command(
                &argv,
                Duration::from_millis(KEYCHAIN_COMMAND_TIMEOUT_MS),
                false,
            )
            .await;
        (out.status == Some(0) && !out.timed_out).then(|| out.stdout.trim().to_owned())
    }

    async fn resolve_once(&self, input: CredentialResolution) -> CredentialResolution {
        let CredentialResolution::Resolved(mut cred) = input else {
            return input;
        };
        let Some(raw) = self.read_envelope_raw().await else {
            return CredentialResolution::Unavailable {
                message: "Unable to read the agy credential envelope.".to_owned(),
                exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
            };
        };
        if !raw.starts_with("go-keyring-base64:") {
            return CredentialResolution::Resolved(cred);
        }
        let Some(mut item) = parse_agy_credential_envelope(&raw) else {
            return CredentialResolution::Unavailable {
                message: "Unable to read the agy credential envelope.".to_owned(),
                exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
            };
        };
        if item.expiry_ms <= (self.now_ms)() {
            let argv = vec!["agy".to_owned(), "models".to_owned()];
            let refreshed = self
                .cmd
                .run_command(&argv, Duration::from_millis(AGY_COMMAND_TIMEOUT_MS), false)
                .await;
            if refreshed.status != Some(0) || refreshed.timed_out {
                return CredentialResolution::Unavailable {
                    message: "agy could not refresh its credential; check agy authentication."
                        .to_owned(),
                    exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
                };
            }
            let refreshed_raw = self.read_envelope_raw().await;
            let refreshed_item = refreshed_raw
                .as_deref()
                .and_then(parse_agy_credential_envelope);
            let Some(fresh) = refreshed_item else {
                return CredentialResolution::Unavailable {
                    message: "agy did not provide a fresh credential.".to_owned(),
                    exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
                };
            };
            if fresh.expiry_ms <= (self.now_ms)() {
                return CredentialResolution::Unavailable {
                    message: "agy did not provide a fresh credential.".to_owned(),
                    exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
                };
            }
            item = fresh;
        }
        cred.token = item.token;
        CredentialResolution::Resolved(cred)
    }

    /// Resolves `input`, joining any concurrent in-flight refresh for the `gemini/antigravity`
    /// keychain item.
    pub async fn resolve(&self, input: CredentialResolution) -> CredentialResolution {
        if !is_agy_keychain_source(&input) {
            return input;
        }
        enum AgyRole {
            Leader(watch::Sender<Option<CredentialResolution>>),
            Follower(watch::Receiver<Option<CredentialResolution>>),
            Unlocked,
        }
        let role = {
            let mut guard = self.in_flight.lock().ok();
            match guard.as_deref_mut() {
                Some(Some(rx)) => AgyRole::Follower(rx.clone()),
                Some(opt @ None) => {
                    let (tx, rx) = watch::channel(None);
                    *opt = Some(rx);
                    AgyRole::Leader(tx)
                }
                None => AgyRole::Unlocked,
            }
        };
        match role {
            AgyRole::Leader(tx) => {
                let res = self.resolve_once(input).await;
                if let Ok(mut clear) = self.in_flight.lock() {
                    *clear = None;
                }
                let _ = tx.send(Some(res.clone()));
                res
            }
            AgyRole::Follower(mut rx) => loop {
                if let Some(res) = rx.borrow_and_update().clone() {
                    return res;
                }
                if rx.changed().await.is_err() {
                    return CredentialResolution::Unavailable {
                        message: "agy credential refresh cancelled".to_owned(),
                        exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
                    };
                }
            },
            AgyRole::Unlocked => self.resolve_once(input).await,
        }
    }
}

// ---------------------------------------------------------------------------
// Quota summary fetch & cached source (`src/antigravity/quota.ts`)
// ---------------------------------------------------------------------------

/// Fetches the account's live quota windows from `v1internal:retrieveUserQuotaSummary`.
/// Returns `None` cleanly on transport, HTTP, or JSON errors.
pub async fn fetch_antigravity_quota_summary(
    fetch: &dyn UpstreamFetch,
    token: &str,
    endpoint: Option<&str>,
    project_id: Option<&str>,
    now_ms: f64,
) -> Option<AntigravityQuotaMap> {
    let base = endpoint.unwrap_or(CCPA_ENDPOINT);
    let url = format!("{base}/v1internal:retrieveUserQuotaSummary");
    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    headers.insert("User-Agent".to_owned(), CCPA_USER_AGENT.to_owned());
    let body = json!({
        "project": project_id.unwrap_or(CCPA_DEFAULT_PROJECT_ID),
    })
    .to_string();
    let resp = fetch
        .fetch(
            &url,
            UpstreamRequest {
                method: Method::POST,
                headers,
                body: Some(body),
                timeout_ms: Some(15_000),
                abort: None,
            },
        )
        .await
        .ok()?;
    if !resp.ok() {
        return None;
    }
    let val = resp.json().await.ok()?;
    parse_quota_summary_response(&val, now_ms)
}

pub type FetchSummaryFn = Arc<
    dyn Fn(f64) -> Pin<Box<dyn Future<Output = Option<AntigravityQuotaMap>> + Send>> + Send + Sync,
>;

struct QuotaCacheState {
    cached_at_ms: f64,
    read_at_ms: f64,
    cached: Option<AntigravityQuotaMap>,
    refreshing: bool,
}

/// Non-blocking quota cache: returns the aged cached map immediately and kicks at most one
/// background refresh once `refresh_ms` has elapsed (`createCachedAntigravityQuotaSource`).
pub struct CachedAntigravityQuotaSource {
    fetch_summary: FetchSummaryFn,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    refresh_ms: f64,
    state: Arc<Mutex<QuotaCacheState>>,
}

impl fmt::Debug for CachedAntigravityQuotaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedAntigravityQuotaSource")
            .field("refresh_ms", &self.refresh_ms)
            .finish_non_exhaustive()
    }
}

impl CachedAntigravityQuotaSource {
    #[must_use]
    pub fn new(
        fetch_summary: FetchSummaryFn,
        now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
        refresh_ms: Option<f64>,
    ) -> Self {
        Self {
            fetch_summary,
            now_ms,
            refresh_ms: refresh_ms.unwrap_or(ANTIGRAVITY_QUOTA_REFRESH_MS),
            state: Arc::new(Mutex::new(QuotaCacheState {
                cached_at_ms: f64::NEG_INFINITY,
                read_at_ms: f64::NEG_INFINITY,
                cached: None,
                refreshing: false,
            })),
        }
    }

    #[must_use]
    pub fn get(&self) -> Option<AntigravityQuotaMap> {
        let now = (self.now_ms)();
        let (snapshot, elapsed_ms, should_refresh) = {
            let Ok(mut g) = self.state.lock() else {
                return None;
            };
            let need = (now - g.cached_at_ms >= self.refresh_ms) && !g.refreshing;
            if need {
                g.refreshing = true;
            }
            (g.cached.clone(), (now - g.read_at_ms).max(0.0), need)
        };
        if should_refresh {
            let fetch_fn = Arc::clone(&self.fetch_summary);
            let now_fn = Arc::clone(&self.now_ms);
            let state = Arc::clone(&self.state);
            if tokio::runtime::Handle::try_current().is_ok() {
                tokio::spawn(async move {
                    let read_at = now_fn();
                    let read = fetch_fn(read_at).await;
                    let done_at = now_fn();
                    if let Ok(mut g) = state.lock() {
                        if let Some(map) = read {
                            g.cached = Some(map);
                            g.read_at_ms = read_at;
                        }
                        g.cached_at_ms = done_at;
                        g.refreshing = false;
                    }
                });
            } else if let Ok(mut g) = self.state.lock() {
                g.refreshing = false;
            }
        }
        snapshot.map(|m| age_quota_map(&m, elapsed_ms))
    }
}

// ---------------------------------------------------------------------------
// Cloud Code / Gemini / Vertex AI Upstream (`src/antigravity/cloudUpstream.ts`)
// ---------------------------------------------------------------------------

/// HTTP refusal from Google Cloud Code / Gemini / Vertex AI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AntigravityUpstreamError {
    pub status: u16,
    pub body: String,
    pub retry_after: Option<String>,
}

impl fmt::Display for AntigravityUpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Google Antigravity API error ({}): {}",
            self.status, self.body
        )
    }
}

impl std::error::Error for AntigravityUpstreamError {}

/// Failure opening or reading an upstream chunk stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AntigravityCallError {
    Upstream(AntigravityUpstreamError),
    Aborted,
    Transport(String),
}

impl fmt::Display for AntigravityCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Upstream(e) => e.fmt(f),
            Self::Aborted => f.write_str("request aborted"),
            Self::Transport(msg) => f.write_str(msg),
        }
    }
}

#[derive(Default)]
struct SseLineDecoder {
    pending_utf8: Vec<u8>,
    buffer: String,
}

impl SseLineDecoder {
    fn push(&mut self, bytes: &[u8]) -> Vec<Value> {
        self.pending_utf8.extend_from_slice(bytes);
        loop {
            match std::str::from_utf8(&self.pending_utf8) {
                Ok(valid) => {
                    self.buffer.push_str(valid);
                    self.pending_utf8.clear();
                    break;
                }
                Err(err) => {
                    let up_to = err.valid_up_to();
                    if up_to > 0
                        && let Ok(prefix) = std::str::from_utf8(&self.pending_utf8[..up_to])
                    {
                        self.buffer.push_str(prefix);
                    }
                    if let Some(bad_len) = err.error_len() {
                        self.buffer.push('\u{FFFD}');
                        self.pending_utf8.drain(..up_to + bad_len);
                    } else {
                        self.pending_utf8.drain(..up_to);
                        break;
                    }
                }
            }
        }
        let mut out = Vec::new();
        while let Some(nl) = self.buffer.find('\n') {
            let line = &self.buffer[..nl];
            if let Some(chunk) = parse_cloud_sse_line(line) {
                out.push(chunk);
            }
            self.buffer.drain(..=nl);
        }
        out
    }

    fn finish(mut self) -> Vec<Value> {
        if !self.pending_utf8.is_empty() {
            let lossy = String::from_utf8_lossy(&self.pending_utf8).into_owned();
            self.buffer.push_str(&lossy);
            self.pending_utf8.clear();
        }
        let mut out = self.push(&[]);
        if !self.buffer.is_empty()
            && let Some(chunk) = parse_cloud_sse_line(&self.buffer)
        {
            out.push(chunk);
        }
        out
    }
}

/// Calls Cloud Code / Gemini / Vertex AI (`streamGenerateContent?alt=sse`) and streams decoded
/// Gemini chunks over an async receiver. Returns `Err(AntigravityCallError::Upstream(_))` on
/// non-2xx HTTP status before yielding any chunk.
///
/// # Errors
///
/// Returns [`AntigravityCallError`] if opening the stream fails or upstream responds non-2xx.
#[allow(
    clippy::too_many_arguments,
    reason = "matches callCloudAntigravity ports signature"
)]
pub async fn call_cloud_antigravity(
    fetch: &dyn UpstreamFetch,
    config: &ResolvedAntigravityConfig,
    model: &str,
    request: &Value,
    token: &str,
    api_key_target: bool,
    now_ms: f64,
    abort: Option<watch::Receiver<bool>>,
) -> Result<mpsc::Receiver<Result<Value, AntigravityCallError>>, AntigravityCallError> {
    let url = build_cloud_url(config, model);
    let headers = build_cloud_headers(token, api_key_target, config.cloud.endpoint.as_deref());
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ts_int = now_ms.max(0.0) as u64;
    let request_id = format!("agent/{}/{ts_int}/1", random_uuid_v4());
    let body = build_cloud_request_body(config, model, request, &request_id);

    let resp = fetch
        .fetch(
            &url,
            UpstreamRequest {
                method: Method::POST,
                headers,
                body: Some(body),
                timeout_ms: Some(300_000),
                abort: abort.clone(),
            },
        )
        .await
        .map_err(|e| match e {
            FetchError::Aborted(_) => AntigravityCallError::Aborted,
            FetchError::Failed(msg) => AntigravityCallError::Transport(msg),
        })?;

    if !resp.ok() {
        let status = resp.status;
        let retry_after = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
            .map(|(_, v)| v.clone());
        let err_body = resp.text().await.unwrap_or_default();
        return Err(AntigravityCallError::Upstream(AntigravityUpstreamError {
            status,
            body: err_body,
            retry_after,
        }));
    }

    let (tx, rx) = mpsc::channel(32);
    let mut up_body = resp.body;
    tokio::spawn(async move {
        let mut decoder = SseLineDecoder::default();
        loop {
            let frame = tokio::select! {
                biased;
                () = wait_abort(abort.clone()) => {
                    let _ = tx.send(Err(AntigravityCallError::Aborted)).await;
                    return;
                }
                f = up_body.frame() => f,
            };
            match frame {
                Some(Ok(frame)) => {
                    let Some(data) = frame.data_ref() else {
                        continue;
                    };
                    for chunk in decoder.push(data) {
                        if tx.send(Ok(chunk)).await.is_err() {
                            return;
                        }
                    }
                }
                Some(Err(err)) => {
                    let _ = tx
                        .send(Err(AntigravityCallError::Transport(err.to_string())))
                        .await;
                    return;
                }
                None => break,
            }
        }
        for chunk in decoder.finish() {
            if tx.send(Ok(chunk)).await.is_err() {
                return;
            }
        }
    });
    Ok(rx)
}

// ---------------------------------------------------------------------------
// Local ACP Upstream (`src/antigravity/localUpstream.ts`)
// ---------------------------------------------------------------------------

/// Bidirectional line-delimited JSON-RPC connection to a local ACP server or subprocess.
pub trait AcpConnection: Send + Sync {
    fn send<'a>(
        &'a self,
        msg: Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
    fn next_line<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;
    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

pub type AcpConnector = Arc<
    dyn Fn(
            &ResolvedAntigravityConfig,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn AcpConnection>, String>> + Send>>
        + Send
        + Sync,
>;

#[cfg(unix)]
struct UnixAcpConn {
    writer: AsyncMutex<tokio::net::unix::OwnedWriteHalf>,
    lines: AsyncMutex<tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>>,
}

#[cfg(unix)]
impl AcpConnection for UnixAcpConn {
    fn send<'a>(
        &'a self,
        msg: Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let mut line = msg.to_string();
            line.push('\n');
            self.writer
                .lock()
                .await
                .write_all(line.as_bytes())
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn next_line<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move { self.lines.lock().await.next_line().await.ok().flatten() })
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let _ = self.writer.lock().await.shutdown().await;
        })
    }
}

struct ProcessAcpConn {
    stdin: AsyncMutex<Option<tokio::process::ChildStdin>>,
    lines: AsyncMutex<tokio::io::Lines<BufReader<tokio::process::ChildStdout>>>,
    child: AsyncMutex<Option<tokio::process::Child>>,
}

impl AcpConnection for ProcessAcpConn {
    fn send<'a>(
        &'a self,
        msg: Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let mut line = msg.to_string();
            line.push('\n');
            let mut g = self.stdin.lock().await;
            let Some(stdin) = g.as_mut() else {
                return Err("ACP process stdin closed".to_owned());
            };
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn next_line<'a>(&'a self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move { self.lines.lock().await.next_line().await.ok().flatten() })
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            drop(self.stdin.lock().await.take());
            if let Some(mut child) = self.child.lock().await.take() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        })
    }
}

async fn open_default_acp(
    config: &ResolvedAntigravityConfig,
) -> Result<Box<dyn AcpConnection>, String> {
    if let Some(ref sock_path) = config.local.socket_path {
        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(sock_path)
                .await
                .map_err(|e| format!("failed to connect to ACP socket {sock_path}: {e}"))?;
            let (reader, writer) = stream.into_split();
            return Ok(Box::new(UnixAcpConn {
                writer: AsyncMutex::new(writer),
                lines: AsyncMutex::new(BufReader::new(reader).lines()),
            }));
        }
        #[cfg(not(unix))]
        {
            let _ = sock_path;
            return Err("Unix sockets for local ACP are not supported on this platform".to_owned());
        }
    }
    let default_cmd = vec!["antigravity-acp".to_owned()];
    let cmd_slice = config.local.command.as_deref().unwrap_or(&default_cmd);
    let Some((bin, args)) = cmd_slice.split_first() else {
        return Err("ACP command cannot be empty".to_owned());
    };
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn ACP process {bin}: {e}"))?;
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("Failed to open stdio pipes with ACP process {bin}"))?;
    Ok(Box::new(ProcessAcpConn {
        stdin: AsyncMutex::new(stdin),
        lines: AsyncMutex::new(BufReader::new(stdout).lines()),
        child: AsyncMutex::new(Some(child)),
    }))
}

fn normalize_finish_reason(reason: Option<&str>) -> Option<&'static str> {
    let raw = reason?;
    match raw {
        "STOP" => Some("STOP"),
        "MAX_TOKENS" => Some("MAX_TOKENS"),
        "SAFETY" => Some("SAFETY"),
        "RECITATION" => Some("RECITATION"),
        "OTHER" => Some("OTHER"),
        _ => {
            let lower = raw.to_ascii_lowercase();
            if lower == "stop" || lower == "end_turn" {
                Some("STOP")
            } else if lower == "max_tokens" || lower == "length" {
                Some("MAX_TOKENS")
            } else {
                Some("OTHER")
            }
        }
    }
}

fn parse_acp_line_to_chunk(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let obj = val.as_object()?;
    if let Some(chunk) = obj
        .get("params")
        .and_then(|p| p.get("chunk"))
        .filter(|c| c.is_object())
    {
        return Some(chunk.clone());
    }
    if let Some(chunk) = obj
        .get("result")
        .and_then(|r| r.get("chunk"))
        .filter(|c| c.is_object())
    {
        return Some(chunk.clone());
    }
    if obj.get("method").and_then(Value::as_str) == Some("session/update")
        && let Some(params) = obj.get("params").and_then(Value::as_object)
        && let Some(delta) = params.get("delta").and_then(Value::as_object)
    {
        let mut parts = Vec::new();
        if let Some(text) = delta.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            parts.push(json!({ "text": text }));
        }
        if let Some(tool_call) = delta.get("toolCall").and_then(Value::as_object)
            && let Some(name) = tool_call.get("name").and_then(Value::as_str)
        {
            let args = tool_call
                .get("arguments")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            parts.push(json!({
                "functionCall": {
                    "name": name,
                    "args": args,
                }
            }));
        }
        let mut cand = Map::new();
        cand.insert("content".to_owned(), json!({ "parts": parts }));
        if let Some(fr) =
            normalize_finish_reason(params.get("finishReason").and_then(Value::as_str))
        {
            cand.insert("finishReason".to_owned(), Value::String(fr.to_owned()));
        }
        return Some(json!({ "candidates": [Value::Object(cand)] }));
    }
    None
}

/// Calls a local Antigravity ACP server over UDS, subprocess stdio, or an injected test connector.
///
/// # Errors
///
/// Returns [`AntigravityCallError::Transport`] on connection/handshake errors.
pub async fn call_local_antigravity(
    config: &ResolvedAntigravityConfig,
    model: &str,
    request: &Value,
    connector: Option<&AcpConnector>,
    abort: Option<watch::Receiver<bool>>,
) -> Result<mpsc::Receiver<Result<Value, AntigravityCallError>>, AntigravityCallError> {
    let conn = match connector {
        Some(c) => c(config).await,
        None => open_default_acp(config).await,
    }
    .map_err(AntigravityCallError::Transport)?;

    conn.send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "1.0",
            "clientInfo": { "name": "agent-shim", "version": "1.0" },
        }
    }))
    .await
    .map_err(AntigravityCallError::Transport)?;

    conn.send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/prompt",
        "params": {
            "model": model,
            "request": request,
        }
    }))
    .await
    .map_err(AntigravityCallError::Transport)?;

    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move {
        loop {
            let line = tokio::select! {
                biased;
                () = wait_abort(abort.clone()) => break,
                l = conn.next_line() => l,
            };
            let Some(line) = line else {
                break;
            };
            if let Some(chunk) = parse_acp_line_to_chunk(&line)
                && tx.send(Ok(chunk)).await.is_err()
            {
                break;
            }
        }
        conn.close().await;
    });
    Ok(rx)
}

// ---------------------------------------------------------------------------
// Antigravity Route & Frontdoor Mount (`src/antigravity/route.ts`, `antigravityMount.ts`)
// ---------------------------------------------------------------------------

/// Outcome of loading + resolving credentials for an Antigravity provider.
#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "Ok carries config passed directly into route construction; boxing adds needless allocation on every request"
)]
pub enum AntigravityProviderLookup {
    Ok {
        config: ResolvedAntigravityConfig,
        token: String,
        target: CredentialTarget,
    },
    Err {
        status: u16,
        message: String,
    },
}

pub type LoadAntigravityProviderFn = Arc<
    dyn Fn(&str) -> Pin<Box<dyn Future<Output = AntigravityProviderLookup> + Send>> + Send + Sync,
>;

/// Shared per-provider routing memory (256-entry LRU `last_routed` + spent model expiry map).
#[derive(Debug, Default)]
pub struct AntigravityRouteMemory {
    lru_order: VecDeque<String>,
    last_routed: BTreeMap<String, String>,
    exhausted_models: BTreeMap<String, f64>,
    signatures: SignatureStore,
}

impl AntigravityRouteMemory {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn get_previous(&self, session_key: &str) -> Option<&str> {
        self.last_routed.get(session_key).map(String::as_str)
    }

    fn record_routed(&mut self, session_key: String, model: String) {
        if self.last_routed.contains_key(&session_key) {
            self.lru_order.retain(|k| k != &session_key);
        }
        self.lru_order.push_back(session_key.clone());
        self.last_routed.insert(session_key, model);
        while self.last_routed.len() > ROUTING_MEMORY_SESSIONS {
            if let Some(oldest) = self.lru_order.pop_front() {
                self.last_routed.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

/// Dependencies for `create_antigravity_route`.
pub struct AntigravityRoutePorts {
    pub load_provider: LoadAntigravityProviderFn,
    pub fetch: Arc<dyn UpstreamFetch>,
    pub local_connector: Option<AcpConnector>,
    pub quota_source: Option<Arc<dyn Fn() -> Option<AntigravityQuotaMap> + Send + Sync>>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub fallback_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub memory: Arc<Mutex<AntigravityRouteMemory>>,
}

impl fmt::Debug for AntigravityRoutePorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AntigravityRoutePorts")
            .field("has_local_connector", &self.local_connector.is_some())
            .field("has_quota_source", &self.quota_source.is_some())
            .finish_non_exhaustive()
    }
}

impl AntigravityRoutePorts {
    #[must_use]
    pub fn new(load_provider: LoadAntigravityProviderFn, fetch: Arc<dyn UpstreamFetch>) -> Self {
        Self {
            load_provider,
            fetch,
            local_connector: None,
            quota_source: None,
            now_ms: Arc::new(now_epoch_ms),
            fallback_id: Arc::new(random_uuid_v4),
            memory: Arc::new(Mutex::new(AntigravityRouteMemory::new())),
        }
    }
}

fn agy_json_error(status: u16, err_type: &str, message: &str) -> CodexRouteResponse {
    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    CodexRouteResponse {
        status,
        headers,
        body: CodexRouteBody::Text(
            json!({
                "type": "error",
                "error": { "type": err_type, "message": message },
            })
            .to_string(),
        ),
        requested_model: None,
    }
}

fn exhausted_message(window: RefusedWindow, reset_sec: i64) -> String {
    let label = match window {
        RefusedWindow::FiveHour => "5-hour",
        RefusedWindow::SevenDay => "weekly",
    };
    #[allow(clippy::cast_precision_loss)]
    let iso = iso_of((reset_sec as f64) * MS_PER_SECOND)
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned());
    format!("Antigravity {label} limit reached; it resets at {iso}.")
}

/// Transport-neutral Antigravity translation route.
pub struct AntigravityRoute {
    ports: Arc<AntigravityRoutePorts>,
}

impl fmt::Debug for AntigravityRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AntigravityRoute").finish_non_exhaustive()
    }
}

/// Constructs an [`AntigravityRoute`].
#[must_use]
pub fn create_antigravity_route(ports: Arc<AntigravityRoutePorts>) -> AntigravityRoute {
    AntigravityRoute { ports }
}

impl AntigravityRoute {
    fn live_quota(&self, now_ms: f64) -> Option<AntigravityQuotaMap> {
        let base = self.ports.quota_source.as_ref().and_then(|s| s());
        let Ok(mut mem) = self.ports.memory.lock() else {
            return base;
        };
        mem.exhausted_models
            .retain(|_, reset_at| *reset_at > now_ms);
        quota_with_exhaustions(base.as_ref(), &mem.exhausted_models, now_ms)
    }

    pub async fn handle(
        &self,
        method: &Method,
        path: &str,
        body: &str,
        abort: watch::Receiver<bool>,
    ) -> CodexRouteResponse {
        if *method != Method::POST {
            return agy_json_error(400, "invalid_request_error", "only POST is supported");
        }
        let Some((provider_name, _)) = parse_provider_path(path) else {
            return agy_json_error(404, "not_found_error", "no provider specified in path");
        };
        let lookup = (self.ports.load_provider)(&provider_name).await;
        let (config, token, target) = match lookup {
            AntigravityProviderLookup::Ok {
                config,
                token,
                target,
            } => (config, token, target),
            AntigravityProviderLookup::Err { status, message } => {
                return agy_json_error(status, "invalid_request_error", &message);
            }
        };
        let raw_val: Value = match serde_json::from_str(body) {
            Ok(v) => v,
            Err(_) => return agy_json_error(400, "invalid_request_error", "malformed JSON body"),
        };
        let parsed = match parse_messages_request(&raw_val) {
            Ok(p) => p,
            Err(err) => return agy_json_error(400, "invalid_request_error", &err),
        };
        let requested_model = parsed
            .model
            .clone()
            .unwrap_or_else(|| config.default_model.clone());
        let now_ms = (self.ports.now_ms)();
        let session_key = parsed
            .user_id
            .as_ref()
            .map(|uid| format!("{uid}\0{}", parsed.model.as_deref().unwrap_or("")));

        let route_request = || {
            let quota = self.live_quota(now_ms);
            let Ok(mut mem) = self.ports.memory.lock() else {
                let routing = AntigravityRouting {
                    quota: quota.as_ref(),
                    now_ms,
                    previous: None,
                };
                return translate_request(&parsed, &config, Some(&routing), None);
            };
            let prev = session_key
                .as_deref()
                .and_then(|k| mem.get_previous(k))
                .map(str::to_owned);
            let routing = AntigravityRouting {
                quota: quota.as_ref(),
                now_ms,
                previous: prev.as_deref(),
            };
            let routed = translate_request(&parsed, &config, Some(&routing), Some(&mem.signatures));
            if let Some(ref k) = session_key {
                mem.record_routed(k.clone(), routed.model.clone());
            }
            routed
        };

        let mut translated = route_request();
        let mut tried = BTreeSet::new();
        let mut schema_retries = 0usize;
        let mut rx: mpsc::Receiver<Result<Value, AntigravityCallError>>;
        let first_chunk: Option<Value>;

        loop {
            tried.insert(translated.model.clone());
            let open_res = match config.mode {
                AntigravityMode::Local => {
                    call_local_antigravity(
                        &config,
                        &translated.model,
                        &translated.request,
                        self.ports.local_connector.as_ref(),
                        Some(abort.clone()),
                    )
                    .await
                }
                AntigravityMode::Cloud => {
                    call_cloud_antigravity(
                        self.ports.fetch.as_ref(),
                        &config,
                        &translated.model,
                        &translated.request,
                        &token,
                        target == CredentialTarget::ApiKey,
                        now_ms,
                        Some(abort.clone()),
                    )
                    .await
                }
            };
            let (opened_rx, first_res) = match open_res {
                Ok(mut r) => match r.recv().await {
                    Some(Ok(chunk)) => (r, Ok(Some(chunk))),
                    Some(Err(err)) => (r, Err(err)),
                    None => (r, Ok(None)),
                },
                Err(err) => {
                    let (_, dummy_rx) = mpsc::channel(1);
                    (dummy_rx, Err(err))
                }
            };
            match first_res {
                Ok(chunk) => {
                    rx = opened_rx;
                    first_chunk = chunk;
                    break;
                }
                Err(AntigravityCallError::Upstream(err)) => {
                    if err.status == 400
                        && schema_retries < MAX_SCHEMA_RETRIES
                        && let Some(repaired) =
                            relax_rejected_recursive_property(&translated.request, &err.body)
                    {
                        schema_retries += 1;
                        translated.request = repaired;
                        continue;
                    }
                    let is_429 = err.status == 429;
                    if is_429 && let Some(learned) = parse_quota_exhaustion(&err.body, now_ms) {
                        if let Ok(mut mem) = self.ports.memory.lock() {
                            mem.exhausted_models
                                .insert(learned.model, learned.reset_at_ms);
                        }
                        let next = route_request();
                        if !tried.contains(&next.model) {
                            translated = next;
                            continue;
                        }
                    }
                    let quota = self.live_quota(now_ms);
                    let q_headers = unified_antigravity_quota_headers(
                        &agent_shim_core::antigravity_core::quota::AntigravityQuotaParams {
                            quota: quota.as_ref(),
                            rejected: is_429,
                            now_ms,
                            model: Some(&translated.model),
                        },
                    );
                    let mut headers = BTreeMap::new();
                    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
                    for (k, v) in &q_headers {
                        headers.insert(k.clone(), v.clone());
                    }
                    if is_429 && !headers.contains_key("retry-after") {
                        let ra =
                            parse_retry_after_default_seconds(err.retry_after.as_deref(), now_ms);
                        headers.insert("retry-after".to_owned(), ra.to_string());
                    }
                    let exhaustion = if is_429 {
                        antigravity_quota_exhaustion(
                            quota.as_ref(),
                            Some(&translated.model),
                            now_ms,
                        )
                    } else {
                        None
                    };
                    let msg = exhaustion.as_ref().map_or_else(
                        || err.to_string(),
                        |ex| exhausted_message(ex.window, ex.reset_sec),
                    );
                    let err_type = if is_429 {
                        "rate_limit_error"
                    } else {
                        "api_error"
                    };
                    return CodexRouteResponse {
                        status: err.status,
                        headers,
                        body: CodexRouteBody::Text(
                            json!({
                                "type": "error",
                                "error": { "type": err_type, "message": msg }
                            })
                            .to_string(),
                        ),
                        requested_model: None,
                    };
                }
                Err(AntigravityCallError::Aborted) => {
                    return agy_json_error(499, "api_error", "client disconnected");
                }
                Err(AntigravityCallError::Transport(msg)) => {
                    return agy_json_error(502, "api_error", &msg);
                }
            }
            #[allow(unreachable_code)]
            {
                opened_rx.close();
            }
        }

        let live_q = self.live_quota(now_ms);
        let q_headers = unified_antigravity_quota_headers(
            &agent_shim_core::antigravity_core::quota::AntigravityQuotaParams {
                quota: live_q.as_ref(),
                rejected: false,
                now_ms,
                model: Some(&translated.model),
            },
        );
        let served_requested = (requested_model != translated.model).then_some(requested_model);
        let mut relay = AntigravityRelay::new(
            translated.model.clone(),
            translated.tool_names.clone(),
            format!("msg_{}", (self.ports.fallback_id)()),
        );
        fn push_chunk_with_sigs(
            memory: &std::sync::Mutex<AntigravityRouteMemory>,
            fallback_id: &Arc<dyn Fn() -> String + Send + Sync>,
            relay: &mut AntigravityRelay,
            chunk: &Value,
        ) -> agent_shim_core::antigravity_core::relay::AntigravityRelayStep {
            let mut next_call_id = || format!("toolu_{}", fallback_id());
            if let Ok(mut mem) = memory.lock() {
                relay.push_chunk(chunk, Some(&mut mem.signatures), &mut next_call_id)
            } else {
                relay.push_chunk(chunk, None, &mut next_call_id)
            }
        }
        let fallback_id = Arc::clone(&self.ports.fallback_id);
        let memory = Arc::clone(&self.ports.memory);

        if parsed.stream == Some(true) {
            let mut headers = BTreeMap::new();
            headers.insert("Content-Type".to_owned(), "text/event-stream".to_owned());
            headers.insert("Cache-Control".to_owned(), "no-cache".to_owned());
            headers.insert("Connection".to_owned(), "keep-alive".to_owned());
            for (k, v) in q_headers {
                headers.insert(k, v);
            }
            let (tx, out_rx) = mpsc::channel(32);
            let fallback_id_s = Arc::clone(&fallback_id);
            let memory_s = Arc::clone(&memory);
            tokio::spawn(async move {
                if let Some(chunk) = first_chunk {
                    let step = push_chunk_with_sigs(&memory_s, &fallback_id_s, &mut relay, &chunk);
                    for frame in &step.frames {
                        if tx.send(render_sse_frame(frame)).await.is_err() {
                            return;
                        }
                    }
                    if !step.done {
                        loop {
                            let next = tokio::select! {
                                biased;
                                () = wait_abort(Some(abort.clone())) => break,
                                c = rx.recv() => c,
                            };
                            match next {
                                Some(Ok(c)) => {
                                    let s = push_chunk_with_sigs(
                                        &memory_s,
                                        &fallback_id_s,
                                        &mut relay,
                                        &c,
                                    );
                                    for f in &s.frames {
                                        if tx.send(render_sse_frame(f)).await.is_err() {
                                            return;
                                        }
                                    }
                                    if s.done {
                                        break;
                                    }
                                }
                                Some(Err(e)) => {
                                    let _ = tx
                                        .send(format!(
                                            "event: error\ndata: {}\n\n",
                                            json!({
                                                "type": "error",
                                                "error": { "type": "api_error", "message": e.to_string() }
                                            })
                                        ))
                                        .await;
                                    return;
                                }
                                None => break,
                            }
                        }
                    }
                }
                let fin = relay.finish();
                for frame in &fin.frames {
                    let _ = tx.send(render_sse_frame(frame)).await;
                }
            });
            return CodexRouteResponse {
                status: 200,
                headers,
                body: CodexRouteBody::Stream(out_rx),
                requested_model: served_requested,
            };
        }

        // Non-streaming aggregation.
        if let Some(chunk) = first_chunk {
            let step = push_chunk_with_sigs(&memory, &fallback_id, &mut relay, &chunk);
            if !step.done {
                loop {
                    let next = tokio::select! {
                        biased;
                        () = wait_abort(Some(abort.clone())) => break,
                        c = rx.recv() => c,
                    };
                    match next {
                        Some(Ok(c)) => {
                            let s = push_chunk_with_sigs(&memory, &fallback_id, &mut relay, &c);
                            if s.done {
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            return agy_json_error(502, "api_error", &e.to_string());
                        }
                        None => break,
                    }
                }
            }
        }
        let _ = relay.finish();
        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        for (k, v) in q_headers {
            headers.insert(k, v);
        }
        CodexRouteResponse {
            status: 200,
            headers,
            body: CodexRouteBody::Text(relay.message().to_string()),
            requested_model: served_requested,
        }
    }
}

/// Mounts [`AntigravityRoute`] onto the front-door pipeline (`src/frontdoor/antigravityMount.ts`).
pub struct AntigravityRouteMount {
    name: String,
    provider: String,
    upstream_base: String,
    route: AntigravityRoute,
}

impl fmt::Debug for AntigravityRouteMount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AntigravityRouteMount")
            .field("name", &self.name)
            .field("provider", &self.provider)
            .field("upstream_base", &self.upstream_base)
            .finish_non_exhaustive()
    }
}

/// Constructs a front-door route mounting the Antigravity translator.
#[must_use]
pub fn create_antigravity_route_mount(
    ports: Arc<AntigravityRoutePorts>,
    upstream_base: impl Into<String>,
    provider: impl Into<String>,
) -> Arc<dyn FrontDoorRoute> {
    let provider_str = provider.into();
    Arc::new(AntigravityRouteMount {
        name: format!("antigravity:{provider_str}"),
        provider: provider_str,
        upstream_base: upstream_base.into(),
        route: create_antigravity_route(ports),
    })
}

impl FrontDoorRoute for AntigravityRouteMount {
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
            let body_bytes = match read_capped_body(request.body, ANTIGRAVITY_MAX_BODY_BYTES).await
            {
                Ok(CappedBody::Read(b)) => b,
                Ok(CappedBody::TooLarge) => {
                    let mut h = BTreeMap::new();
                    h.insert("Content-Type".to_owned(), "application/json".to_owned());
                    response.start(413, h);
                    response
                        .write(Bytes::from(
                            json!({
                                "type": "error",
                                "error": {
                                    "type": "invalid_request_error",
                                    "message": "request body too large",
                                }
                            })
                            .to_string(),
                        ))
                        .await;
                    response.end().await;
                    return;
                }
                Err(err) => {
                    let mut h = BTreeMap::new();
                    h.insert("Content-Type".to_owned(), "application/json".to_owned());
                    response.start(400, h);
                    response
                        .write(Bytes::from(
                            json!({
                                "type": "error",
                                "error": {
                                    "type": "invalid_request_error",
                                    "message": err,
                                }
                            })
                            .to_string(),
                        ))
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
            if let Some(ref requested) = routed.requested_model {
                response.note_model_choice(ModelChoice {
                    requested: requested.clone(),
                    providers: vec![self.provider.clone()],
                });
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
    use crate::codex::UpstreamResponse;
    use agent_shim_core::antigravity_core::quota::AntigravityQuotaBucket;
    use agent_shim_core::antigravity_core::translate::resolve_antigravity_config;
    use agent_shim_core::credentials::{CredentialKeychainSpec, ResolvedCredential};

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_past_its_deadline_is_ended_and_says_nothing() {
        let argv = [
            "/bin/sh",
            "-c",
            "echo partial; echo said >&2; exec sleep 60",
        ]
        .map(str::to_owned);
        let out = RealAsyncCommandPort
            .run_command(&argv, Duration::from_millis(500), false)
            .await;
        assert_eq!(
            out,
            CommandOutput {
                status: None,
                timed_out: true,
                stdout: String::new(),
                stderr: String::new(),
            }
        );
    }

    fn encode_b64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = chunk.get(1).copied().map_or(0, u32::from);
            let b2 = chunk.get(2).copied().map_or(0, u32::from);
            let t = (b0 << 16) | (b1 << 8) | b2;
            out.push(char::from(TABLE[((t >> 18) & 0x3f) as usize]));
            out.push(char::from(TABLE[((t >> 12) & 0x3f) as usize]));
            out.push(if chunk.len() > 1 {
                char::from(TABLE[((t >> 6) & 0x3f) as usize])
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                char::from(TABLE[(t & 0x3f) as usize])
            } else {
                '='
            });
        }
        out
    }

    #[tokio::test]
    async fn agy_credential_resolver_refreshes_expired_envelope_once_for_concurrent_callers() {
        struct MockCmd {
            calls: Mutex<Vec<Vec<String>>>,
            envelope: Mutex<String>,
        }
        impl AsyncCommandPort for MockCmd {
            fn run_command<'a>(
                &'a self,
                argv: &'a [String],
                _timeout: Duration,
                _interactive: bool,
            ) -> Pin<Box<dyn Future<Output = CommandOutput> + Send + 'a>> {
                self.calls.lock().unwrap().push(argv.to_vec());
                let cmd = argv.first().map(String::as_str).unwrap_or("");
                if cmd == "agy" {
                    let fresh = format!(
                        "go-keyring-base64:{}",
                        encode_b64(
                            br#"{"token":{"access_token":"fresh-agy-tok","expiry":"2099-01-01T00:00:00Z"}}"#
                        )
                    );
                    *self.envelope.lock().unwrap() = fresh;
                    return Box::pin(async {
                        CommandOutput {
                            status: Some(0),
                            timed_out: false,
                            stdout: String::new(),
                            stderr: String::new(),
                        }
                    });
                }
                let out = self.envelope.lock().unwrap().clone();
                Box::pin(async move {
                    CommandOutput {
                        status: Some(0),
                        timed_out: false,
                        stdout: out,
                        stderr: String::new(),
                    }
                })
            }
        }
        let expired = format!(
            "go-keyring-base64:{}",
            encode_b64(
                br#"{"token":{"access_token":"stale-agy-tok","expiry":"2020-01-01T00:00:00Z"}}"#
            )
        );
        let mock = Arc::new(MockCmd {
            calls: Mutex::new(Vec::new()),
            envelope: Mutex::new(expired),
        });
        let resolver = Arc::new(AgyCredentialResolver::new(
            mock.clone(),
            Arc::new(|| 1_700_000_000_000.0),
        ));
        let input = CredentialResolution::Resolved(ResolvedCredential {
            target: CredentialTarget::Bearer,
            token: "raw".to_owned(),
            source: CredentialSource::Keychain {
                keychain: CredentialKeychainSpec {
                    service: "gemini".to_owned(),
                    account: Some("antigravity".to_owned()),
                },
                interactive: Some(false),
                timeout_ms: None,
            },
            warnings: Vec::new(),
            cached_at: None,
        });
        let r1 = resolver.resolve(input.clone());
        let r2 = resolver.resolve(input);
        let (a, b) = tokio::join!(r1, r2);
        match (a, b) {
            (CredentialResolution::Resolved(ca), CredentialResolution::Resolved(cb)) => {
                assert_eq!(ca.token, "fresh-agy-tok");
                assert_eq!(cb.token, "fresh-agy-tok");
            }
            other => panic!("expected resolved, got {other:?}"),
        }
        let agy_count = mock
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|args| args.first().map(String::as_str) == Some("agy"))
            .count();
        assert_eq!(agy_count, 1);
    }

    #[tokio::test]
    async fn cached_quota_source_ages_reset_countdown_between_refreshes() {
        let now_val = Arc::new(Mutex::new(100_000.0));
        let now_c = Arc::clone(&now_val);
        let cache = CachedAntigravityQuotaSource::new(
            Arc::new(|_| {
                Box::pin(async {
                    let mut m = AntigravityQuotaMap::new();
                    m.insert(
                        "3p-5h".to_owned(),
                        AntigravityQuotaBucket {
                            remaining_fraction: Some(0.5),
                            reset_in_seconds: Some(120.0),
                        },
                    );
                    Some(m)
                })
            }),
            Arc::new(move || *now_c.lock().unwrap()),
            Some(60_000.0),
        );
        assert!(cache.get().is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
        *now_val.lock().unwrap() = 115_000.0;
        let aged = cache.get().unwrap();
        assert_eq!(aged.get("3p-5h").unwrap().reset_in_seconds, Some(105.0));
    }

    #[tokio::test]
    async fn antigravity_route_relaxes_recursive_schema_and_streams_and_notes_choice() {
        let attempts = Arc::new(Mutex::new(Vec::<Value>::new()));
        let attempts_c = Arc::clone(&attempts);
        struct RetryFetch {
            seen: Arc<Mutex<Vec<Value>>>,
        }
        impl UpstreamFetch for RetryFetch {
            fn fetch<'a>(
                &'a self,
                _url: &'a str,
                init: UpstreamRequest,
            ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, FetchError>> + Send + 'a>>
            {
                let parsed: Value = serde_json::from_str(init.body.as_deref().unwrap()).unwrap();
                let mut g = self.seen.lock().unwrap();
                let attempt_idx = g.len();
                g.push(parsed);
                if attempt_idx == 0 {
                    let err_body = Bytes::from_static(
                        br#"{"error":{"code":400,"message":"ref loops are only supported if they include optional or nullable property values, or a potentially-zero-length array items, but a ref loop of required fields was found at $defs.__schema0.properties.operand.oneOf.0","status":"INVALID_ARGUMENT"}}"#,
                    );
                    return Box::pin(async move {
                        Ok(UpstreamResponse::from_bytes(400, BTreeMap::new(), err_body))
                    });
                }
                let sse = Bytes::from_static(
                    b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"repaired\"}]},\"finishReason\":\"STOP\"}]}}\n\n",
                );
                Box::pin(async move { Ok(UpstreamResponse::from_bytes(200, BTreeMap::new(), sse)) })
            }
        }

        let ports = Arc::new(AntigravityRoutePorts::new(
            Arc::new(|_| {
                Box::pin(async {
                    AntigravityProviderLookup::Ok {
                        config: resolve_antigravity_config(None),
                        token: "agy-tok".to_owned(),
                        target: CredentialTarget::Bearer,
                    }
                })
            }),
            Arc::new(RetryFetch { seen: attempts_c }),
        ));
        let route = create_antigravity_route(ports);
        let (_tx, abort) = watch::channel(false);
        let body = json!({
            "model": "sonnet",
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{
                "name": "query",
                "input_schema": {
                    "$defs": {
                        "__schema0": {
                            "type": "object",
                            "properties": {
                                "operand": {
                                    "description": "The expression",
                                    "oneOf": [
                                        { "$ref": "#/$defs/__schema0" },
                                        { "type": "string" }
                                    ]
                                },
                                "kind": { "type": "string" }
                            },
                            "required": ["kind", "operand"]
                        }
                    },
                    "type": "object",
                    "properties": {
                        "filter": { "$ref": "#/$defs/__schema0" }
                    },
                    "required": ["filter"]
                }
            }]
        })
        .to_string();
        let resp = route
            .handle(&Method::POST, "/providers/agy/v1/messages", &body, abort)
            .await;
        assert_eq!(resp.status, 200);
        assert_eq!(resp.requested_model.as_deref(), Some("sonnet"));
        let recorded_attempts = attempts.lock().unwrap();
        assert_eq!(recorded_attempts.len(), 2);
        assert_eq!(
            recorded_attempts[1]["request"]["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]
                ["$defs"]["__schema0"]["required"],
            json!(["kind"])
        );
        let CodexRouteBody::Text(text) = resp.body else {
            panic!("expected non-stream JSON response");
        };
        assert!(text.contains("repaired"));
    }

    #[tokio::test]
    async fn local_acp_mock_translates_session_update_deltas() {
        struct MockAcp {
            lines: AsyncMutex<VecDeque<String>>,
        }
        impl AcpConnection for MockAcp {
            fn send<'a>(
                &'a self,
                _msg: Value,
            ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn next_line<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
                Box::pin(async move { self.lines.lock().await.pop_front() })
            }
            fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
                Box::pin(async {})
            }
        }
        let connector: AcpConnector = Arc::new(|_cfg| {
            Box::pin(async {
                let mut lines = VecDeque::new();
                lines.push_back(
                    r#"{"method":"session/update","params":{"delta":{"text":"local hello"},"finishReason":"stop"}}"#
                        .to_owned(),
                );
                Ok(Box::new(MockAcp {
                    lines: AsyncMutex::new(lines),
                }) as Box<dyn AcpConnection>)
            })
        });
        let cfg = resolve_antigravity_config(Some(&json!({ "mode": "local" })));
        let mut rx = call_local_antigravity(
            &cfg,
            "gemini-3.8-flash-high",
            &json!({"contents": []}),
            Some(&connector),
            None,
        )
        .await
        .unwrap();
        let first = rx.recv().await.unwrap().unwrap();
        assert_eq!(
            first["candidates"][0]["content"]["parts"][0]["text"],
            "local hello"
        );
        assert_eq!(first["candidates"][0]["finishReason"], "STOP");
    }
}
