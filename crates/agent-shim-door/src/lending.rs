//! Credential lending hooks at the frontdoor edge: Artifact MCP/REST splitting and list merging, Connector list merging and proxy bearer swap, first-party tool surface bearer swap, and Web Search lending.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use serde_json::{Map, Value, json};

use agent_shim_core::credentials::lending::{
    ARTIFACTS_MCP_PATH, ArtifactRoute, CREDENTIALS_FILE, ConnectorEntry, ConnectorLenderList,
    ConnectorOwner, ConnectorOwnersMemo, IdentityGrantView, LENDER_LOGIN_GRACE_MS,
    LIST_ARTIFACTS_TOOL, LenderLoginPort, LentRequest, McpCall, artifact_route_of,
    connector_lenders_of, connector_proxy_server_id, lender_login_usable, mcp_call_of,
    merge_connector_lists, merged_artifact_list, read_lender_login, select_lending_bearer,
    slug_of_frame_body, tool_surface_of_path,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{IdentityGrant, grants_from_value, list_identities};
use agent_shim_host::is_time_zone;
#[cfg(target_os = "macos")]
use agent_shim_host::keychain::{RealSecurityRunner, system_user};
use agent_shim_host::keychain::{
    SecurityRunner, claude_code_keychain_service, read_generic_password,
};
use agent_shim_net::connect::{
    CONNECT_CONNECTOR_PROXY_HOST, CONNECT_INTERCEPT_HOST, ForwardRewriteOutcome, RewriteForwardedFn,
};
use agent_shim_net::http_client::{BoxBody, empty_body, full_body};

use crate::codex::{UpstreamFetch, UpstreamRequest};
use crate::pipeline::MergeConnectorListFn;
use crate::provider_route::DoorConfigFs;
use crate::request_scan::{CappedBody, LendWebSearchFn, read_capped_body};
use crate::shared_work::{SharedWork, Work, all_at_once};
use crate::state::DoorFs;

/// Maximum request body size read when routing or rewriting an artifact request (`8 MiB`).
pub const ARTIFACT_BODY_CAP_BYTES: usize = 8 * 1024 * 1024;
/// Maximum cached slug -> owner mappings remembered per borrower (`1024`).
pub const OWNER_CACHE_PER_BORROWER: usize = 1024;
/// Maximum wait for one lender's artifact call before omitting it (`8_000 ms`).
pub const LENDER_CALL_TIMEOUT_MS: u64 = 8_000;
/// Largest unfiltered artifact listing limit sent during owner discovery (`500`).
pub const DISCOVERY_LIST_LIMIT: u64 = 500;
/// Maximum wait for one lender's connector list fetch (`5_000 ms`).
pub const LENDER_CONNECTORS_TIMEOUT_MS: u64 = 5_000;
/// TTL of cached lender connector ID sets (`60_000 ms`).
pub const LENDER_CONNECTOR_IDS_TTL_MS: f64 = 60_000.0;

const DISCOVERY_MCP_PROTOCOL: &str = "2025-06-18";
const DISCOVERY_ANTHROPIC_VERSION: &str = "2023-06-01";
const DISCOVERY_ANTHROPIC_BETA: &str = "oauth-2025-04-20";
const DISCOVERY_ACCEPT: &str = "application/json, text/event-stream";

const REPLAYED_HEADERS: [&str; 5] = [
    "accept",
    "anthropic-beta",
    "anthropic-version",
    "content-type",
    "user-agent",
];
const REPLAYED_HEADER_PREFIXES: [&str; 2] = ["x-frame-", "mcp-"];
/// Never replay `mcp-session-id` because it identifies a session on the borrower's own login.
const UNREPLAYED_HEADER: &str = "mcp-session-id";

const MCP_SERVERS_QUERY_PATH: &str = "/v1/mcp_servers?limit=1000&include_additional_installs=true";
const MCP_SERVERS_BETA: &str = "mcp-servers-2025-12-04";
const ANTHROPIC_VERSION: &str = "2023-06-01";

// ---------------------------------------------------------------------------
// Shared Identity & Lender Login Readers
// ---------------------------------------------------------------------------

/// Owned identity grant/tool-login snapshot used across all lending helpers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LendingIdentity {
    pub id: String,
    pub name: String,
    pub grants: Vec<IdentityGrant>,
    pub tool_logins: BTreeMap<String, String>,
}

/// Callback reading stored tool-login selections from `identitiesDir`.
pub fn parse_tool_logins(identity_val: &Value) -> BTreeMap<String, String> {
    identity_val
        .get("toolLogins")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// Callback returning every configured identity's grant/login metadata, or saying why it cannot be read.
pub type IdentitiesFn = Arc<dyn Fn() -> Result<Vec<LendingIdentity>, String> + Send + Sync>;

/// Every stored identity whose file can be read, with what it lends and borrows.
///
/// # Errors
///
/// Says why the identities could not be listed. That is no evidence that nobody lends.
pub fn stored_lending_identities(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
) -> Result<Vec<LendingIdentity>, String> {
    let listed =
        list_identities(&DoorConfigFs(fs), paths, &is_time_zone).map_err(|e| e.to_string())?;
    Ok(listed
        .into_iter()
        .filter(|entry| entry.problem.is_none())
        .filter_map(|entry| {
            let stored = entry.identity?;
            Some(LendingIdentity {
                id: entry.id,
                name: entry.name,
                grants: grants_from_value(&stored),
                tool_logins: parse_tool_logins(&stored),
            })
        })
        .collect())
}

/// The identities other than `borrower` that grant it `feature`.
#[must_use]
pub fn lenders_of(
    identities: Vec<LendingIdentity>,
    borrower: &str,
    feature: &str,
) -> Vec<LendingIdentity> {
    let grants = |grant: &IdentityGrant| {
        grant.to == borrower && grant.features.iter().any(|held| held == feature)
    };
    identities
        .into_iter()
        .filter(|identity| identity.id != borrower && identity.grants.iter().any(grants))
        .collect()
}

/// How long a read of a lender's Keychain item may take: Claude Code wrote the item, so a read that waits on a person has nobody to answer it.
const KEYCHAIN_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// What names the system user Claude Code files its Keychain items under, or nothing when it cannot tell.
pub type SystemUserFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The Keychain a lender's login is asked of, and whose items are read from it.
type LenderKeychain = (Arc<dyn SecurityRunner + Send + Sync>, SystemUserFn);

/// [`LenderLoginPort`] asking the macOS Keychain on Darwin and reading `.credentials.json` through a [`DoorFs`].
#[derive(Clone)]
pub struct DoorLenderLoginPort {
    fs: Arc<dyn DoorFs>,
    keychain: Option<LenderKeychain>,
}

impl fmt::Debug for DoorLenderLoginPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DoorLenderLoginPort")
            .finish_non_exhaustive()
    }
}

impl DoorLenderLoginPort {
    /// Reads this machine's logins: its Keychain on macOS, and the credentials files everywhere.
    #[must_use]
    pub fn new(fs: Arc<dyn DoorFs>) -> Self {
        #[cfg(target_os = "macos")]
        let keychain: Option<LenderKeychain> =
            Some((Arc::new(RealSecurityRunner), Arc::new(system_user)));
        #[cfg(not(target_os = "macos"))]
        let keychain = None;
        Self { fs, keychain }
    }

    /// Reads logins from the Keychain `runner` answers for, under `account`, and from the credentials files.
    #[must_use]
    pub fn with_keychain(
        fs: Arc<dyn DoorFs>,
        runner: Arc<dyn SecurityRunner + Send + Sync>,
        account: SystemUserFn,
    ) -> Self {
        Self {
            fs,
            keychain: Some((runner, account)),
        }
    }
}

impl LenderLoginPort for DoorLenderLoginPort {
    fn read_credentials_file(&self, identity_dir: &str) -> Option<String> {
        let path = Path::new(identity_dir).join(CREDENTIALS_FILE);
        self.fs.read_file_utf8(&path).ok().flatten()
    }

    fn read_keychain_login(&self, identity_dir: &str) -> Option<String> {
        let (runner, account) = self.keychain.as_ref()?;
        let service = claude_code_keychain_service(identity_dir);
        let bytes = read_generic_password(
            runner.as_ref(),
            &service,
            &account()?,
            KEYCHAIN_READ_TIMEOUT,
        )
        .ok()
        .flatten()?;
        String::from_utf8(bytes).ok()
    }
}

// ---------------------------------------------------------------------------
// Outbound HTTP Abstractions
// ---------------------------------------------------------------------------

/// Outbound HTTP request to `https://api.anthropic.com` for artifact discovery / list merging.
#[derive(Clone, Debug)]
pub struct ArtifactHttpRequest {
    pub method: Method,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
}

/// Answer returned by [`ArtifactHttp`].
#[derive(Clone, Debug)]
pub struct ArtifactHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub text: String,
}

/// Outbound HTTP port calling the artifact service (`CONNECT_INTERCEPT_HOST`).
pub trait ArtifactHttp: Send + Sync {
    fn call<'a>(
        &'a self,
        request: ArtifactHttpRequest,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Option<ArtifactHttpResponse>> + Send + 'a>>;
}

/// Production [`ArtifactHttp`] backed by [`UpstreamFetch`].
#[derive(Clone)]
pub struct FetchArtifactHttp {
    fetch: Arc<dyn UpstreamFetch>,
    origin: String,
}

impl fmt::Debug for FetchArtifactHttp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchArtifactHttp")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl FetchArtifactHttp {
    #[must_use]
    pub fn new(fetch: Arc<dyn UpstreamFetch>, origin: impl Into<String>) -> Self {
        Self {
            fetch,
            origin: origin.into(),
        }
    }
}

impl ArtifactHttp for FetchArtifactHttp {
    fn call<'a>(
        &'a self,
        request: ArtifactHttpRequest,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Option<ArtifactHttpResponse>> + Send + 'a>> {
        Box::pin(async move {
            let url = format!("{}{}", self.origin, request.path);
            #[allow(clippy::cast_possible_truncation)]
            let timeout_ms = timeout.as_millis() as u64;
            let resp = self
                .fetch
                .fetch(
                    &url,
                    UpstreamRequest {
                        method: request.method,
                        headers: request.headers,
                        body: request.body,
                        timeout_ms: Some(timeout_ms),
                        abort: None,
                    },
                )
                .await
                .ok()?;
            let status = resp.status;
            let headers = resp.headers.clone();
            let text = resp.text().await.ok()?;
            Some(ArtifactHttpResponse {
                status,
                headers,
                text,
            })
        })
    }
}

/// HTTP GET port for lender `GET /v1/mcp_servers` calls (`ConnectorListHttpGet`).
pub type ConnectorHttpGetFn = Arc<
    dyn Fn(
            String,
            BTreeMap<String, String>,
            Duration,
        ) -> Pin<Box<dyn Future<Output = Option<(u16, String)>> + Send>>
        + Send
        + Sync,
>;

/// Builds a [`ConnectorHttpGetFn`] backed by [`UpstreamFetch`].
#[must_use]
pub fn connector_http_get_from_fetch(fetch: Arc<dyn UpstreamFetch>) -> ConnectorHttpGetFn {
    Arc::new(move |url, headers, timeout| {
        let fetch = Arc::clone(&fetch);
        Box::pin(async move {
            #[allow(clippy::cast_possible_truncation)]
            let timeout_ms = timeout.as_millis() as u64;
            let resp = fetch
                .fetch(
                    &url,
                    UpstreamRequest {
                        method: Method::GET,
                        headers,
                        body: None,
                        timeout_ms: Some(timeout_ms),
                        abort: None,
                    },
                )
                .await
                .ok()?;
            let status = resp.status;
            let text = resp.text().await.ok()?;
            Some((status, text))
        })
    })
}

/// Lending identity entry resolved for a borrower.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactLender {
    pub id: String,
    pub name: String,
}

/// Resolves an incoming session capability/token to an identity id, or says why the launch registry cannot be read.
pub type IdentityOfTokenFn = Arc<dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync>;
/// Lists artifact lenders active for a borrower identity.
pub type ArtifactLendersFn = Arc<dyn Fn(&str) -> Result<Vec<ArtifactLender>, String> + Send + Sync>;
/// Maps an identity id to its display name.
pub type IdentityNameFn = Arc<dyn Fn(&str) -> String + Send + Sync>;
/// Observes an artifact/connector/tool-surface lending rewrite event.
pub type LentEventFn = Arc<dyn Fn(&LentRequest) + Send + Sync>;
/// Plain log sink used by lending middleware.
pub type LendingLogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// Lists `(id, name)` connector lenders active for a borrower.
pub type ConnectorLendersFn =
    Arc<dyn Fn(&str) -> Result<Vec<(String, String)>, String> + Send + Sync>;
/// Callback invoked with learned connector owner map.
pub type ConnectorOwnersCallback<'a> =
    &'a (dyn Fn(&BTreeMap<String, ConnectorOwner>) + Send + Sync);

/// Asynchronous bearer lookup for a lending identity id.
pub type BearerOfFn =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

/// The stored login of an identity that lends, while it is good for a lent request.
pub fn stored_bearer_of(
    login_port: Arc<dyn LenderLoginPort + Send + Sync>,
    identities_dir: String,
    now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
) -> BearerOfFn {
    Arc::new(move |id| {
        let (port, dir, now) = (Arc::clone(&login_port), identities_dir.clone(), now_ms());
        Box::pin(async move {
            let login =
                tokio::task::spawn_blocking(move || read_lender_login(port.as_ref(), &dir, &id))
                    .await
                    .ok()
                    .flatten()?;
            lender_login_usable(&login, now, LENDER_LOGIN_GRACE_MS).then_some(login.token)
        })
    })
}

/// The login `borrower_id` uses for `surface`, read on the blocking pool as [`stored_bearer_of`] reads one: the Keychain can take seconds to answer.
async fn lent_bearer(
    login_port: Arc<dyn LenderLoginPort + Send + Sync>,
    identities_dir: String,
    identities: Vec<LendingIdentity>,
    borrower_id: String,
    surface: &'static str,
    now_ms: u64,
) -> Option<(String, LentRequest)> {
    tokio::task::spawn_blocking(move || {
        let views: Vec<IdentityGrantView<'_>> = identities
            .iter()
            .map(|i| IdentityGrantView {
                id: &i.id,
                name: &i.name,
                grants: &i.grants,
                tool_logins: &i.tool_logins,
            })
            .collect();
        let port = login_port.as_ref();
        select_lending_bearer(&views, port, &identities_dir, &borrower_id, surface, now_ms)
    })
    .await
    .ok()
    .flatten()
}

/// Dependencies injected into [`artifact_authorization_rewriter`].
pub struct ArtifactLendingDeps {
    pub identity_of_token: IdentityOfTokenFn,
    pub lenders: ArtifactLendersFn,
    pub bearer_of: BearerOfFn,
    pub http: Arc<dyn ArtifactHttp>,
    pub name_of: IdentityNameFn,
    pub on_lent: Option<LentEventFn>,
    pub log: Option<LendingLogFn>,
}

impl fmt::Debug for ArtifactLendingDeps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArtifactLendingDeps")
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct ArtifactOwnerCache {
    by_borrower: BTreeMap<String, (VecDeque<String>, BTreeMap<String, String>)>,
}

impl ArtifactOwnerCache {
    fn get(&self, borrower_id: &str, slug: &str) -> Option<&str> {
        self.by_borrower
            .get(borrower_id)
            .and_then(|(_, map)| map.get(slug).map(String::as_str))
    }

    fn set(&mut self, borrower_id: &str, slug: String, owner_id: String) {
        let (order, map) = self
            .by_borrower
            .entry(borrower_id.to_owned())
            .or_insert_with(|| (VecDeque::new(), BTreeMap::new()));
        if map.contains_key(&slug) {
            order.retain(|s| s != &slug);
        }
        order.push_back(slug.clone());
        map.insert(slug, owner_id);
        while map.len() > OWNER_CACHE_PER_BORROWER {
            if let Some(oldest) = order.pop_front() {
                map.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

fn replayed_headers(headers: &HeaderMap, authorization: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    out.insert("authorization".to_owned(), authorization.to_owned());
    for (name, val) in headers {
        let lower = name.as_str();
        if lower == UNREPLAYED_HEADER {
            continue;
        }
        let include = REPLAYED_HEADERS.contains(&lower)
            || REPLAYED_HEADER_PREFIXES
                .iter()
                .any(|p| lower.starts_with(p));
        if include && let Ok(s) = val.to_str() {
            out.insert(lower.to_owned(), s.to_owned());
        }
    }
    out
}

fn discovery_headers(headers: &HeaderMap, authorization: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    out.insert(
        "anthropic-version".to_owned(),
        DISCOVERY_ANTHROPIC_VERSION.to_owned(),
    );
    out.insert(
        "anthropic-beta".to_owned(),
        DISCOVERY_ANTHROPIC_BETA.to_owned(),
    );
    out.insert(
        "mcp-protocol-version".to_owned(),
        DISCOVERY_MCP_PROTOCOL.to_owned(),
    );
    out.extend(replayed_headers(headers, authorization));
    out.insert("accept".to_owned(), DISCOVERY_ACCEPT.to_owned());
    out.insert("content-type".to_owned(), "application/json".to_owned());
    out.insert("mcp-method".to_owned(), "tools/call".to_owned());
    out.insert("mcp-name".to_owned(), LIST_ARTIFACTS_TOOL.to_owned());
    out
}

fn frames_of_list_body(body: &Value) -> Option<Vec<Value>> {
    let content = body.get("result")?.get("content")?.as_array()?;
    for block in content {
        let Some(text) = block.get("text").and_then(Value::as_str) else {
            continue;
        };
        let Ok(holder) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if let Some(frames) = holder.get("artifacts").and_then(Value::as_array) {
            return Some(frames.clone());
        }
    }
    None
}

/// The frames of a list answered with success, or `None` when it cannot be read as one.
fn frames_of_answer(answer: &ArtifactHttpResponse) -> Option<Vec<Value>> {
    if answer.status != 200 {
        return None;
    }
    frames_of_list_body(&serde_json::from_str(&answer.text).ok()?)
}

fn slug_of_frame(frame: &Value) -> Option<&str> {
    frame.get("slug").and_then(Value::as_str)
}

fn owned_by_lister(frame: &Value) -> bool {
    frame.get("rel").and_then(Value::as_str) == Some("mine")
}

fn json_answer_response(status: u16, payload: &Value) -> Response<BoxBody> {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header(CONTENT_TYPE, "application/json")
        .body(full_body(payload.to_string()))
        .unwrap_or_else(|_| Response::new(empty_body()))
}

fn rebuild_req_with_body(req: Request<BoxBody>, body: Bytes) -> Request<BoxBody> {
    let (mut parts, _) = req.into_parts();
    parts.headers.remove(http::header::CONTENT_LENGTH);
    if let Ok(hv) = HeaderValue::from_str(&body.len().to_string()) {
        parts.headers.insert(http::header::CONTENT_LENGTH, hv);
    }
    Request::from_parts(parts, full_body(body))
}

async fn discover_owners(
    deps: &ArtifactLendingDeps,
    owners: &Mutex<ArtifactOwnerCache>,
    borrower_id: &str,
    lenders: &[ArtifactLender],
    req_headers: &HeaderMap,
    own_authorization: &str,
) {
    let discovery_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": LIST_ARTIFACTS_TOOL,
            "arguments": { "limit": DISCOVERY_LIST_LIMIT }
        }
    })
    .to_string();

    let call_list = |auth: String| {
        let hdrs = discovery_headers(req_headers, &auth);
        let body = discovery_body.clone();
        deps.http.call(
            ArtifactHttpRequest {
                method: Method::POST,
                path: ARTIFACTS_MCP_PATH.to_owned(),
                headers: hdrs,
                body: Some(body),
            },
            Duration::from_millis(LENDER_CALL_TIMEOUT_MS),
        )
    };

    let own_resp = call_list(own_authorization.to_owned()).await;
    let own_frames = own_resp.as_ref().and_then(frames_of_answer);

    let Some(own) = own_frames else {
        if let Some(ref log) = deps.log {
            let bname = (deps.name_of)(borrower_id);
            log(&format!(
                "artifacts: {bname}'s own artifact list could not be read, so an artifact it asked for is taken to be its own"
            ));
        }
        return;
    };

    let mut claimed: BTreeMap<String, String> = BTreeMap::new();
    for frame in &own {
        if let Some(slug) = slug_of_frame(frame) {
            claimed.insert(slug.to_owned(), borrower_id.to_owned());
        }
    }

    let call_list = &call_list;
    let asked = lenders.iter().map(|lender| -> Work<'_, _> {
        Box::pin(async move {
            let log = |line: String| {
                if let Some(ref log) = deps.log {
                    log(&line);
                }
            };
            let Some(token) = (deps.bearer_of)(lender.id.clone()).await else {
                log(format!(
                    "artifacts: {}'s login cannot be read right now, so its artifacts are not looked for in {}'s requests",
                    lender.name,
                    (deps.name_of)(borrower_id)
                ));
                return (lender, Vec::new());
            };
            let listed = call_list(format!("Bearer {token}")).await;
            let frames = listed.as_ref().and_then(frames_of_answer);
            if frames.is_none() {
                log(format!(
                    "artifacts: {}'s artifact list could not be read, so its artifacts are not looked for in {}'s requests",
                    lender.name,
                    (deps.name_of)(borrower_id)
                ));
            }
            (lender, frames.unwrap_or_default())
        })
    });
    let lender_listings = all_at_once(asked.collect()).await;

    for only_owned in [true, false] {
        for (lender, frames) in &lender_listings {
            for frame in frames {
                if let Some(slug) = slug_of_frame(frame)
                    && !claimed.contains_key(slug)
                    && (!only_owned || owned_by_lister(frame))
                {
                    claimed.insert(slug.to_owned(), lender.id.clone());
                }
            }
        }
    }
    if let Ok(mut g) = owners.lock() {
        for (slug, owner) in claimed {
            g.set(borrower_id, slug, owner);
        }
    }
}

/// Edge hook splitting and merging Anthropic Artifact REST/MCP requests across borrower & lenders.
#[must_use]
pub fn artifact_authorization_rewriter(deps: Arc<ArtifactLendingDeps>) -> RewriteForwardedFn {
    let owners = Arc::new(Mutex::new(ArtifactOwnerCache::default()));
    let discovering = Arc::new(SharedWork::default());

    Arc::new(move |host, req, tunnel_token| {
        let deps = Arc::clone(&deps);
        let owners = Arc::clone(&owners);
        let discovering = Arc::clone(&discovering);
        Box::pin(async move {
            let target = req.uri().to_string();
            let route = if host == CONNECT_INTERCEPT_HOST && tunnel_token.is_some() {
                artifact_route_of(Some(req.method().as_str()), Some(&target))
            } else {
                None
            };
            let Some(route) = route else {
                return ForwardRewriteOutcome::Pass(req);
            };
            let Some(tok) = tunnel_token.as_deref() else {
                return ForwardRewriteOutcome::Pass(req);
            };
            let borrower_id = match (deps.identity_of_token)(tok) {
                Ok(Some(id)) => id,
                Ok(None) => return ForwardRewriteOutcome::Pass(req),
                Err(reason) => return ForwardRewriteOutcome::Failed(reason),
            };
            let Some(own_auth) = req
                .headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
            else {
                return ForwardRewriteOutcome::Pass(req);
            };
            let lenders = match (deps.lenders)(&borrower_id) {
                Ok(lenders) => lenders,
                Err(reason) => return ForwardRewriteOutcome::Failed(reason),
            };
            if lenders.is_empty() {
                return ForwardRewriteOutcome::Pass(req);
            }

            let owner_of = |slug: String, req_headers: HeaderMap| {
                let deps = Arc::clone(&deps);
                let owners = Arc::clone(&owners);
                let discovering = Arc::clone(&discovering);
                let borrower_id = borrower_id.clone();
                let lenders = lenders.clone();
                let own_auth = own_auth.clone();
                async move {
                    let is_usable = |owner: Option<&str>| {
                        owner.is_some_and(|o| o == borrower_id || lenders.iter().any(|l| l.id == o))
                    };
                    if let Ok(g) = owners.lock()
                        && let Some(cached) = g.get(&borrower_id, &slug)
                        && is_usable(Some(cached))
                    {
                        return cached.to_owned();
                    }

                    {
                        let deps = Arc::clone(&deps);
                        let owners = Arc::clone(&owners);
                        let borrower_id = borrower_id.clone();
                        let lenders = lenders.clone();
                        discovering
                            .run(borrower_id.clone(), || async move {
                                discover_owners(
                                    &deps,
                                    &owners,
                                    &borrower_id,
                                    &lenders,
                                    &req_headers,
                                    &own_auth,
                                )
                                .await;
                            })
                            .await;
                    }

                    let resolved = owners
                        .lock()
                        .ok()
                        .and_then(|g| {
                            let found = g.get(&borrower_id, &slug);
                            is_usable(found).then(|| found.unwrap_or(&borrower_id).to_owned())
                        })
                        .unwrap_or_else(|| borrower_id.clone());
                    if let Ok(mut g) = owners.lock() {
                        g.set(&borrower_id, slug, resolved.clone());
                    }
                    resolved
                }
            };

            let under_owner = |owner_id: String, req: Request<BoxBody>, body: Option<Bytes>| {
                let deps = Arc::clone(&deps);
                let borrower_id = borrower_id.clone();
                let lenders = lenders.clone();
                let own_auth = own_auth.clone();
                let target = target.clone();
                async move {
                    if owner_id == borrower_id {
                        return match body {
                            None => ForwardRewriteOutcome::Pass(req),
                            Some(b) => ForwardRewriteOutcome::Rewrite {
                                authorization: own_auth,
                                target,
                                req: rebuild_req_with_body(req, b),
                            },
                        };
                    }
                    let lender = lenders.iter().find(|l| l.id == owner_id);
                    let bearer = (deps.bearer_of)(owner_id.clone()).await;
                    let (Some(lender), Some(tok)) = (lender, bearer) else {
                        let lender_label = lender.map_or(owner_id.as_str(), |l| l.name.as_str());
                        if let Some(ref log) = deps.log {
                            let bname = (deps.name_of)(&borrower_id);
                            log(&format!(
                                "artifacts: {lender_label} owns an artifact {bname} asked for, and its login cannot be read right now"
                            ));
                        }
                        return ForwardRewriteOutcome::Answer(json_answer_response(
                            502,
                            &json!({
                                "error": format!("agent-shim: the login that owns this artifact ({lender_label}) cannot be read right now")
                            }),
                        ));
                    };
                    if let Some(ref on_lent) = deps.on_lent {
                        on_lent(&LentRequest {
                            surface: "artifacts".to_owned(),
                            borrower: (deps.name_of)(&borrower_id),
                            lender: lender.name.clone(),
                        });
                    }
                    let req = match body {
                        None => req,
                        Some(b) => rebuild_req_with_body(req, b),
                    };
                    ForwardRewriteOutcome::Rewrite {
                        authorization: format!("Bearer {tok}"),
                        target,
                        req,
                    }
                }
            };

            match route {
                ArtifactRoute::Path { slug } => {
                    let req_headers = req.headers().clone();
                    let owner = owner_of(slug, req_headers).await;
                    under_owner(owner, req, None).await
                }
                ArtifactRoute::Body | ArtifactRoute::Mcp => {
                    let (parts, body) = req.into_parts();
                    let bytes = match read_capped_body(body, ARTIFACT_BODY_CAP_BYTES).await {
                        Ok(CappedBody::Read(b)) => b,
                        Ok(CappedBody::TooLarge) => {
                            return ForwardRewriteOutcome::Answer(json_answer_response(
                                413,
                                &json!({
                                    "error": format!(
                                        "agent-shim: a request to the artifact service passed {ARTIFACT_BODY_CAP_BYTES} bytes while a lender's artifacts are in use"
                                    )
                                }),
                            ));
                        }
                        Err(err) => {
                            return ForwardRewriteOutcome::Answer(json_answer_response(
                                400,
                                &json!({ "error": err }),
                            ));
                        }
                    };
                    let req = Request::from_parts(parts, empty_body());
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if matches!(route, ArtifactRoute::Body) {
                        let owner = match slug_of_frame_body(&text) {
                            Some(slug) => owner_of(slug, req.headers().clone()).await,
                            None => borrower_id.clone(),
                        };
                        return under_owner(owner, req, Some(bytes)).await;
                    }
                    match mcp_call_of(&text) {
                        McpCall::List => {
                            let req_hdrs = req.headers().clone();
                            let own_resp = deps
                                .http
                                .call(
                                    ArtifactHttpRequest {
                                        method: Method::POST,
                                        path: target.clone(),
                                        headers: replayed_headers(&req_hdrs, &own_auth),
                                        body: Some(text.clone()),
                                    },
                                    Duration::from_millis(LENDER_CALL_TIMEOUT_MS),
                                )
                                .await;
                            let Some(own) = own_resp else {
                                return ForwardRewriteOutcome::Rewrite {
                                    authorization: own_auth,
                                    target,
                                    req: rebuild_req_with_body(req, bytes),
                                };
                            };
                            let verbatim_ct = own
                                .headers
                                .get("content-type")
                                .cloned()
                                .unwrap_or_else(|| "application/json".to_owned());
                            let own_val = (own.status == 200)
                                .then(|| serde_json::from_str::<Value>(&own.text).ok())
                                .flatten();
                            let own_frames = own_val.as_ref().and_then(frames_of_list_body);
                            let (Some(own_body), Some(own_list)) = (own_val, own_frames) else {
                                let resp = Response::builder()
                                    .status(
                                        StatusCode::from_u16(own.status)
                                            .unwrap_or(StatusCode::BAD_GATEWAY),
                                    )
                                    .header(CONTENT_TYPE, verbatim_ct)
                                    .body(full_body(own.text))
                                    .unwrap_or_else(|_| Response::new(empty_body()));
                                return ForwardRewriteOutcome::Answer(resp);
                            };

                            let mut own_slugs = BTreeSet::new();
                            if let Ok(mut g) = owners.lock() {
                                for frame in &own_list {
                                    if let Some(slug) = slug_of_frame(frame) {
                                        own_slugs.insert(slug.to_owned());
                                        g.set(&borrower_id, slug.to_owned(), borrower_id.clone());
                                    }
                                }
                            }

                            let mut lender_frames = Vec::new();
                            let asked = lenders.iter().map(|lender| -> Work<'_, _> {
                                let (deps, text, target, req_hdrs) =
                                    (&deps, &text, &target, &req_hdrs);
                                Box::pin(async move {
                                    let bearer = (deps.bearer_of)(lender.id.clone()).await?;
                                    let request = ArtifactHttpRequest {
                                        method: Method::POST,
                                        path: target.clone(),
                                        headers: replayed_headers(
                                            req_hdrs,
                                            &format!("Bearer {bearer}"),
                                        ),
                                        body: Some(text.clone()),
                                    };
                                    let limit = Duration::from_millis(LENDER_CALL_TIMEOUT_MS);
                                    Some(deps.http.call(request, limit).await)
                                })
                            });
                            let answers = all_at_once(asked.collect()).await;
                            for (lender, answer) in lenders.iter().zip(answers) {
                                let Some(ans) = answer else {
                                    if let Some(ref log) = deps.log {
                                        let bname = (deps.name_of)(&borrower_id);
                                        log(&format!(
                                            "artifacts: {}'s login cannot be read right now, so its artifacts are left out of {bname}'s list",
                                            lender.name
                                        ));
                                    }
                                    continue;
                                };
                                let listed = ans.as_ref().and_then(frames_of_answer);
                                let Some(frames) = listed else {
                                    if let Some(ref log) = deps.log {
                                        let bname = (deps.name_of)(&borrower_id);
                                        let why = match ans {
                                            None => "got no answer".to_owned(),
                                            Some(r) => format!(
                                                "answered {} in a shape the door cannot read",
                                                r.status
                                            ),
                                        };
                                        log(&format!(
                                            "artifacts: {}'s artifact list {why}, so its artifacts are left out of {bname}'s list",
                                            lender.name
                                        ));
                                    }
                                    continue;
                                };
                                if let Ok(mut g) = owners.lock() {
                                    for frame in &frames {
                                        if let Some(slug) = slug_of_frame(frame)
                                            && owned_by_lister(frame)
                                            && !own_slugs.contains(slug)
                                        {
                                            g.set(&borrower_id, slug.to_owned(), lender.id.clone());
                                        }
                                    }
                                }
                                if !frames.is_empty()
                                    && let Some(ref on_lent) = deps.on_lent
                                {
                                    on_lent(&LentRequest {
                                        surface: "artifacts".to_owned(),
                                        borrower: (deps.name_of)(&borrower_id),
                                        lender: lender.name.clone(),
                                    });
                                }
                                lender_frames.extend(frames);
                            }

                            let Some(merged) = merged_artifact_list(&own_body, &lender_frames)
                            else {
                                let resp = Response::builder()
                                    .status(
                                        StatusCode::from_u16(own.status)
                                            .unwrap_or(StatusCode::BAD_GATEWAY),
                                    )
                                    .header(CONTENT_TYPE, verbatim_ct)
                                    .body(full_body(own.text))
                                    .unwrap_or_else(|_| Response::new(empty_body()));
                                return ForwardRewriteOutcome::Answer(resp);
                            };
                            ForwardRewriteOutcome::Answer(json_answer_response(own.status, &merged))
                        }
                        McpCall::Slug(slug) => {
                            let owner = owner_of(slug, req.headers().clone()).await;
                            under_owner(owner, req, Some(bytes)).await
                        }
                        McpCall::Other => under_owner(borrower_id.clone(), req, Some(bytes)).await,
                    }
                }
            }
        })
    })
}

// ---------------------------------------------------------------------------
// Connector List Merge & Proxy Auth
// ---------------------------------------------------------------------------

/// Fetches `data` from one lender's `GET /v1/mcp_servers`, returning `None` cleanly on error.
pub async fn fetch_lender_connectors(
    http_get: &ConnectorHttpGetFn,
    api_base: &str,
    bearer: &str,
) -> Option<Vec<ConnectorEntry>> {
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_owned(), format!("Bearer {bearer}"));
    headers.insert("anthropic-beta".to_owned(), MCP_SERVERS_BETA.to_owned());
    headers.insert("mcp-protocol-version".to_owned(), "2025-11-25".to_owned());
    headers.insert("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned());
    let (status, text) = http_get(
        format!("{api_base}{MCP_SERVERS_QUERY_PATH}"),
        headers,
        Duration::from_millis(LENDER_CONNECTORS_TIMEOUT_MS),
    )
    .await?;
    if status != 200 {
        return None;
    }
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let data = parsed.get("data")?.as_array()?;
    data.iter().map(ConnectorEntry::from_json).collect()
}

/// Lending identity + active bearer passed into [`merged_connector_list_body`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LenderConnectorSource {
    pub identity_id: String,
    pub name: String,
    pub bearer: String,
}

/// Folds every lender's connector entries into `borrower_body_text` (`data`), returning the
/// original text untouched if unparseable or when no lenders apply.
pub async fn merged_connector_list_body(
    borrower_body_text: &str,
    lenders: &[LenderConnectorSource],
    http_get: &ConnectorHttpGetFn,
    api_base: &str,
    borrower_name: Option<&str>,
    log: Option<&LendingLogFn>,
    on_owners: Option<ConnectorOwnersCallback<'_>>,
) -> String {
    let Ok(mut root) = serde_json::from_str::<Map<String, Value>>(borrower_body_text) else {
        if let (Some(b), Some(l)) = (borrower_name, log) {
            l(&format!(
                "connectors: {b}'s own connector list is not JSON, so no lender's connectors were added to it"
            ));
        }
        return borrower_body_text.to_owned();
    };
    let borrower_data: Option<Vec<ConnectorEntry>> = root
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().map(ConnectorEntry::from_json).collect());
    let Some(borrower_entries) = borrower_data else {
        if let (Some(b), Some(l)) = (borrower_name, log) {
            l(&format!(
                "connectors: {b}'s own connector list has no data array of connectors, so no lender's connectors were added to it"
            ));
        }
        return borrower_body_text.to_owned();
    };
    if lenders.is_empty() {
        return borrower_body_text.to_owned();
    }

    let asked = lenders.iter().map(|lender| -> Work<'_, _> {
        Box::pin(fetch_lender_connectors(http_get, api_base, &lender.bearer))
    });
    let lists = all_at_once(asked.collect()).await;
    let mut fetched = Vec::with_capacity(lenders.len());
    for (lender, list) in lenders.iter().zip(lists) {
        let entries = list.unwrap_or_default();
        if entries.is_empty() {
            if let (Some(b), Some(l)) = (borrower_name, log) {
                l(&format!(
                    "connectors: {}'s connector list could not be read or is empty, so nothing of it was added to {b}'s list",
                    lender.name
                ));
            }
        } else if let (Some(b), Some(l)) = (borrower_name, log) {
            l(&format!(
                "lent connectors for {b} on {}'s login",
                lender.name
            ));
        }
        fetched.push(ConnectorLenderList {
            identity: lender.identity_id.clone(),
            name: lender.name.clone(),
            data: entries,
        });
    }

    let merged = merge_connector_lists(&borrower_entries, &fetched);
    if let Some(cb) = on_owners {
        cb(&merged.owners);
    }
    root.insert(
        "data".to_owned(),
        Value::Array(merged.data.into_iter().map(|e| e.to_json()).collect()),
    );
    Value::Object(root).to_string()
}

/// Thread-safe memo remembering which login owns each connector server ID seen per borrower.
pub type SharedConnectorOwners = Arc<Mutex<ConnectorOwnersMemo>>;

/// Dependencies for [`wired_merge_connector_list`].
pub struct ConnectorListMergeDeps {
    pub http_get: ConnectorHttpGetFn,
    pub api_base: String,
    pub connector_lenders: ConnectorLendersFn,
    pub lender_bearer: BearerOfFn,
    pub name_of: IdentityNameFn,
    pub owners: SharedConnectorOwners,
    pub log: Option<LendingLogFn>,
}

impl fmt::Debug for ConnectorListMergeDeps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectorListMergeDeps")
            .field("api_base", &self.api_base)
            .finish_non_exhaustive()
    }
}

/// Wires `PipelineDeps::merge_connector_list` over live lender grants and memoized ownership.
#[must_use]
pub fn wired_merge_connector_list(deps: Arc<ConnectorListMergeDeps>) -> MergeConnectorListFn {
    Arc::new(move |identity_id, body_text| {
        let deps = Arc::clone(&deps);
        Box::pin(async move {
            let Some(borrower_id) = identity_id else {
                return Ok(body_text);
            };
            let borrower_name = (deps.name_of)(&borrower_id);
            let mut usable_lenders = Vec::new();
            for (lender_id, lender_name) in (deps.connector_lenders)(&borrower_id)? {
                match (deps.lender_bearer)(lender_id.clone()).await {
                    Some(bearer) => usable_lenders.push(LenderConnectorSource {
                        identity_id: lender_id,
                        name: lender_name,
                        bearer,
                    }),
                    None => {
                        if let Some(ref log) = deps.log {
                            log(&format!(
                                "connectors: {lender_name}'s login cannot be read right now, so its connectors are left out of {borrower_name}'s list"
                            ));
                        }
                    }
                }
            }
            if usable_lenders.is_empty() {
                return Ok(body_text);
            }
            let owners = Arc::clone(&deps.owners);
            let bid = borrower_id.clone();
            let merged = merged_connector_list_body(
                &body_text,
                &usable_lenders,
                &deps.http_get,
                &deps.api_base,
                Some(&borrower_name),
                deps.log.as_ref(),
                Some(&|owner_map| {
                    if let Ok(mut g) = owners.lock() {
                        g.remember(&bid, owner_map.clone());
                    }
                }),
            )
            .await;
            Ok(merged)
        })
    })
}

pub type LenderConnectorIdsFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<BTreeSet<String>>> + Send>> + Send + Sync,
>;

/// Builds a 60s TTL lookup of a lender's connector IDs for cold-start proxy requests.
#[must_use]
pub fn create_lender_connector_id_lookup(
    http_get: ConnectorHttpGetFn,
    api_base: String,
    lender_bearer: BearerOfFn,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
) -> LenderConnectorIdsFn {
    type LenderIdsCache = Arc<Mutex<BTreeMap<String, (BTreeSet<String>, f64)>>>;
    let cache: LenderIdsCache = Arc::new(Mutex::new(BTreeMap::new()));
    Arc::new(move |lender_id| {
        let http_get = Arc::clone(&http_get);
        let api_base = api_base.clone();
        let lender_bearer = Arc::clone(&lender_bearer);
        let now_ms = Arc::clone(&now_ms);
        let cache = Arc::clone(&cache);
        Box::pin(async move {
            let now = now_ms();
            if let Ok(g) = cache.lock()
                && let Some((ids, until)) = g.get(&lender_id)
                && *until > now
            {
                return Some(ids.clone());
            }
            let bearer = lender_bearer(lender_id.clone()).await?;
            let entries = fetch_lender_connectors(&http_get, &api_base, &bearer).await?;
            let ids: BTreeSet<String> = entries.into_iter().map(|e| e.id).collect();
            if let Ok(mut g) = cache.lock() {
                g.insert(lender_id, (ids.clone(), now + LENDER_CONNECTOR_IDS_TTL_MS));
            }
            Some(ids)
        })
    })
}

/// Dependencies for [`connector_proxy_authorization_rewriter`].
pub struct ConnectorProxyAuthDeps {
    pub identity_of_token: IdentityOfTokenFn,
    pub identities: IdentitiesFn,
    pub identities_dir: String,
    pub login_port: Arc<dyn LenderLoginPort + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub owners: SharedConnectorOwners,
    pub lender_connector_ids: LenderConnectorIdsFn,
}

impl fmt::Debug for ConnectorProxyAuthDeps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectorProxyAuthDeps")
            .field("identities_dir", &self.identities_dir)
            .finish_non_exhaustive()
    }
}

/// Edge hook swapping bearer headers on `CONNECT_CONNECTOR_PROXY_HOST` (`/v1/mcp/{server_id}...`).
#[must_use]
pub fn connector_proxy_authorization_rewriter(
    deps: Arc<ConnectorProxyAuthDeps>,
) -> RewriteForwardedFn {
    Arc::new(move |host, req, tunnel_token| {
        let deps = Arc::clone(&deps);
        Box::pin(async move {
            let target = req.uri().to_string();
            if host != CONNECT_CONNECTOR_PROXY_HOST || tunnel_token.is_none() {
                return ForwardRewriteOutcome::Pass(req);
            }
            let Some(server_id) = connector_proxy_server_id(&target) else {
                return ForwardRewriteOutcome::Pass(req);
            };
            let borrower_id = match tunnel_token.as_deref().map(|t| (deps.identity_of_token)(t)) {
                Some(Ok(Some(id))) => id,
                Some(Err(reason)) => return ForwardRewriteOutcome::Failed(reason),
                Some(Ok(None)) | None => return ForwardRewriteOutcome::Pass(req),
            };
            let all_identities = match (deps.identities)() {
                Ok(identities) => identities,
                Err(reason) => return ForwardRewriteOutcome::Failed(reason),
            };
            let views: Vec<IdentityGrantView<'_>> = all_identities
                .iter()
                .map(|i| IdentityGrantView {
                    id: &i.id,
                    name: &i.name,
                    grants: &i.grants,
                    tool_logins: &i.tool_logins,
                })
                .collect();
            let lenders = connector_lenders_of(&views, &borrower_id);
            if lenders.is_empty() {
                return ForwardRewriteOutcome::Pass(req);
            }

            let known = deps
                .owners
                .lock()
                .ok()
                .and_then(|g| g.lookup(&borrower_id, &server_id).cloned());
            let lender_id = match known {
                Some(ConnectorOwner::Own) => None,
                Some(ConnectorOwner::Lent { lender_id }) => lenders
                    .iter()
                    .any(|l| l.identity_id == lender_id)
                    .then_some(lender_id),
                None => {
                    let mut found: Option<String> = None;
                    let mut every_read = true;
                    for lender in &lenders {
                        match (deps.lender_connector_ids)(lender.identity_id.clone()).await {
                            None => every_read = false,
                            Some(ids) => {
                                if ids.contains(&server_id) {
                                    if let Ok(mut g) = deps.owners.lock() {
                                        g.learn(
                                            &borrower_id,
                                            &server_id,
                                            ConnectorOwner::Lent {
                                                lender_id: lender.identity_id.clone(),
                                            },
                                        );
                                    }
                                    found = Some(lender.identity_id.clone());
                                    break;
                                }
                            }
                        }
                    }
                    if found.is_none()
                        && every_read
                        && let Ok(mut g) = deps.owners.lock()
                    {
                        g.learn(&borrower_id, &server_id, ConnectorOwner::Own);
                    }
                    found
                }
            };

            let Some(lid) = lender_id else {
                return ForwardRewriteOutcome::Pass(req);
            };
            let bearer_of = stored_bearer_of(
                Arc::clone(&deps.login_port),
                deps.identities_dir.clone(),
                Arc::clone(&deps.now_ms),
            );
            let Some(bearer) = bearer_of(lid).await else {
                return ForwardRewriteOutcome::Pass(req);
            };
            ForwardRewriteOutcome::Rewrite {
                authorization: format!("Bearer {bearer}"),
                target,
                req,
            }
        })
    })
}

// ---------------------------------------------------------------------------
// First-Party Tool Surfaces & Web Search Lending
// ---------------------------------------------------------------------------

/// Dependencies for [`tool_surface_authorization_rewriter`].
pub struct ToolSurfaceAuthDeps {
    pub identity_of_token: IdentityOfTokenFn,
    pub identities: IdentitiesFn,
    pub identities_dir: String,
    pub login_port: Arc<dyn LenderLoginPort + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub on_lent: Option<LentEventFn>,
}

impl fmt::Debug for ToolSurfaceAuthDeps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolSurfaceAuthDeps")
            .field("identities_dir", &self.identities_dir)
            .finish_non_exhaustive()
    }
}

/// Rewrites `Authorization` for first-party tool surfaces (`/v1/design`, `/v1/claude/test`,
/// `/v1/pages`, `/v1/code/triggers`, `/v1/code/webhook-triggers`) when the session's identity chose
/// an active `server-tools` lender (`toolSurfaceAuthorizationRewriter`).
#[must_use]
pub fn tool_surface_authorization_rewriter(deps: Arc<ToolSurfaceAuthDeps>) -> RewriteForwardedFn {
    Arc::new(move |host, req, tunnel_token| {
        let deps = Arc::clone(&deps);
        Box::pin(async move {
            let target = req.uri().to_string();
            let Some(surface) = (host == CONNECT_INTERCEPT_HOST && tunnel_token.is_some())
                .then(|| tool_surface_of_path(&target))
                .flatten()
            else {
                return ForwardRewriteOutcome::Pass(req);
            };
            let borrower_id = match tunnel_token.as_deref().map(|t| (deps.identity_of_token)(t)) {
                Some(Ok(Some(id))) => id,
                Some(Err(reason)) => return ForwardRewriteOutcome::Failed(reason),
                Some(Ok(None)) | None => return ForwardRewriteOutcome::Pass(req),
            };
            let all_identities = match (deps.identities)() {
                Ok(identities) => identities,
                Err(reason) => return ForwardRewriteOutcome::Failed(reason),
            };
            let Some((bearer, lent)) = lent_bearer(
                Arc::clone(&deps.login_port),
                deps.identities_dir.clone(),
                all_identities,
                borrower_id,
                surface,
                (deps.now_ms)(),
            )
            .await
            else {
                return ForwardRewriteOutcome::Pass(req);
            };
            if let Some(ref cb) = deps.on_lent {
                cb(&lent);
            }
            ForwardRewriteOutcome::Rewrite {
                authorization: format!("Bearer {bearer}"),
                target,
                req,
            }
        })
    })
}

/// Composes multiple edge authorization rewriters in order, returning on the first `Rewrite` or
/// `Answer` and forwarding `Pass` down the chain.
#[must_use]
pub fn compose_rewrite_forwarded(rewriters: Vec<RewriteForwardedFn>) -> RewriteForwardedFn {
    Arc::new(move |host, mut req, tunnel_token| {
        let rewriters = rewriters.clone();
        Box::pin(async move {
            for rewriter in &rewriters {
                match rewriter(host.clone(), req, tunnel_token.clone()).await {
                    ForwardRewriteOutcome::Pass(next_req) => req = next_req,
                    other => return other,
                }
            }
            ForwardRewriteOutcome::Pass(req)
        })
    })
}

/// Wires `PipelineDeps::lend_web_search` to select the chosen `web-search` lender bearer token.
#[must_use]
pub fn wired_lend_web_search(
    identities: IdentitiesFn,
    identities_dir: String,
    login_port: Arc<dyn LenderLoginPort + Send + Sync>,
    now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    on_lent: Option<LentEventFn>,
) -> LendWebSearchFn {
    Arc::new(move |borrower_id| {
        let borrower_id = borrower_id.to_owned();
        let all_identities = identities();
        let dir = identities_dir.clone();
        let login_port = Arc::clone(&login_port);
        let now_ms = Arc::clone(&now_ms);
        let on_lent = on_lent.clone();
        Box::pin(async move {
            let all_identities = all_identities?;
            let Some((token, lent)) = lent_bearer(
                login_port,
                dir,
                all_identities,
                borrower_id,
                "web-search",
                now_ms(),
            )
            .await
            else {
                return Ok(None);
            };
            if let Some(ref cb) = on_lent {
                cb(&lent);
            }
            Ok(Some(token))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[derive(Default)]
    struct FakeLenderPort {
        files: BTreeMap<String, String>,
    }

    impl LenderLoginPort for FakeLenderPort {
        fn read_credentials_file(&self, identity_dir: &str) -> Option<String> {
            self.files.get(identity_dir).cloned()
        }
        fn read_keychain_login(&self, _identity_dir: &str) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn artifact_rewriter_merges_lists_routes_slugs_strips_session_id_and_caps_8mib() {
        let seen_headers = Arc::new(Mutex::new(Vec::<BTreeMap<String, String>>::new()));
        let seen_c = Arc::clone(&seen_headers);
        struct MockArtifactHttp {
            headers: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
        }
        impl ArtifactHttp for MockArtifactHttp {
            fn call<'a>(
                &'a self,
                request: ArtifactHttpRequest,
                _timeout: Duration,
            ) -> Pin<Box<dyn Future<Output = Option<ArtifactHttpResponse>> + Send + 'a>>
            {
                self.headers.lock().unwrap().push(request.headers.clone());
                let is_lender = request.headers.get("authorization").map(String::as_str)
                    == Some("Bearer lender-tok");
                let text = if is_lender {
                    json!({
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": json!({
                                    "artifacts": [{ "slug": "lender-slug", "rel": "mine" }]
                                }).to_string()
                            }]
                        }
                    })
                    .to_string()
                } else {
                    json!({
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": json!({
                                    "artifacts": [{ "slug": "own-slug", "rel": "mine" }]
                                }).to_string()
                            }]
                        }
                    })
                    .to_string()
                };
                Box::pin(async move {
                    Some(ArtifactHttpResponse {
                        status: 200,
                        headers: BTreeMap::from([(
                            "content-type".to_owned(),
                            "application/json".to_owned(),
                        )]),
                        text,
                    })
                })
            }
        }

        let lent_events = Arc::new(Mutex::new(Vec::<LentRequest>::new()));
        let lent_c = Arc::clone(&lent_events);
        let rewriter = artifact_authorization_rewriter(Arc::new(ArtifactLendingDeps {
            identity_of_token: Arc::new(|tok| Ok((tok == "t1").then(|| "borrower".to_owned()))),
            lenders: Arc::new(|_| {
                Ok(vec![ArtifactLender {
                    id: "lender".to_owned(),
                    name: "Work".to_owned(),
                }])
            }),
            bearer_of: Arc::new(|id| {
                Box::pin(async move { (id == "lender").then(|| "lender-tok".to_owned()) })
            }),
            http: Arc::new(MockArtifactHttp { headers: seen_c }),
            name_of: Arc::new(|id| id.to_owned()),
            on_lent: Some(Arc::new(move |ev| {
                lent_c.lock().unwrap().push(ev.clone());
            })),
            log: None,
        }));

        // 1. list_artifacts merges borrower + lender frames and never forwards mcp-session-id
        let list_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "list_artifacts", "arguments": {} }
        })
        .to_string();
        let req = Request::builder()
            .method(Method::POST)
            .uri(ARTIFACTS_MCP_PATH)
            .header(AUTHORIZATION, "Bearer own-tok")
            .header("mcp-session-id", "secret-borrower-sess")
            .header("mcp-method", "tools/call")
            .body(full_body(list_body))
            .unwrap();
        let ForwardRewriteOutcome::Answer(ans) = rewriter(
            CONNECT_INTERCEPT_HOST.to_owned(),
            req,
            Some("t1".to_owned()),
        )
        .await
        else {
            panic!("expected merged Answer for list_artifacts");
        };
        assert_eq!(ans.status().as_u16(), 200);
        let ans_bytes = ans.into_body().collect().await.unwrap().to_bytes();
        let ans_json: Value = serde_json::from_slice(&ans_bytes).unwrap();
        let inner: Value =
            serde_json::from_str(ans_json["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(inner["artifacts"].as_array().unwrap().len(), 2);
        for hdrs in seen_headers.lock().unwrap().iter() {
            assert!(!hdrs.contains_key("mcp-session-id"));
        }

        // 2. Subsequent GET /api/frame/lender-slug rewrites authorization to lender-tok
        let get_req = Request::builder()
            .method(Method::GET)
            .uri("/api/frame/lender-slug")
            .header(AUTHORIZATION, "Bearer own-tok")
            .body(empty_body())
            .unwrap();
        let ForwardRewriteOutcome::Rewrite {
            authorization,
            target,
            ..
        } = rewriter(
            CONNECT_INTERCEPT_HOST.to_owned(),
            get_req,
            Some("t1".to_owned()),
        )
        .await
        else {
            panic!("expected Rewrite for lender-slug");
        };
        assert_eq!(authorization, "Bearer lender-tok");
        assert_eq!(target, "/api/frame/lender-slug");

        // 3. Body past 8 MiB is rejected 413
        let oversized = vec![b'x'; ARTIFACT_BODY_CAP_BYTES + 1];
        let big_req = Request::builder()
            .method(Method::POST)
            .uri("/api/frame/deploy/direct")
            .header(AUTHORIZATION, "Bearer own-tok")
            .body(full_body(oversized))
            .unwrap();
        let ForwardRewriteOutcome::Answer(too_big) = rewriter(
            CONNECT_INTERCEPT_HOST.to_owned(),
            big_req,
            Some("t1".to_owned()),
        )
        .await
        else {
            panic!("expected 413 Answer");
        };
        assert_eq!(too_big.status().as_u16(), 413);
    }

    #[tokio::test]
    async fn connector_merge_proxy_rewrite_and_web_search_lending_work() {
        let mut login_port = FakeLenderPort::default();
        login_port.files.insert(
            "/ids/lender-1".to_owned(),
            r#"{"claudeAiOauth":{"accessToken":"lender-bearer","expiresAt":999999999999}}"#
                .to_owned(),
        );
        let login_port = Arc::new(login_port);
        let owners = Arc::new(Mutex::new(ConnectorOwnersMemo::new()));
        let http_get: ConnectorHttpGetFn = Arc::new(|url, hdrs, _| {
            assert!(url.contains("/v1/mcp_servers"));
            assert_eq!(
                hdrs.get("authorization").map(String::as_str),
                Some("Bearer lender-bearer")
            );
            Box::pin(async {
                Some((
                    200,
                    json!({
                        "data": [
                            { "id": "srv-lent", "display_name": "Drive" }
                        ]
                    })
                    .to_string(),
                ))
            })
        });

        let merge_fn = wired_merge_connector_list(Arc::new(ConnectorListMergeDeps {
            http_get: Arc::clone(&http_get),
            api_base: "https://api.anthropic.com".to_owned(),
            connector_lenders: Arc::new(|_| Ok(vec![("lender-1".to_owned(), "Work".to_owned())])),
            lender_bearer: Arc::new(|_| Box::pin(async { Some("lender-bearer".to_owned()) })),
            name_of: Arc::new(|id| id.to_owned()),
            owners: Arc::clone(&owners),
            log: None,
        }));

        let merged_raw = merge_fn(
            Some("borrower-1".to_owned()),
            json!({ "data": [{ "id": "srv-own", "display_name": "GitHub" }] }).to_string(),
        )
        .await
        .unwrap();
        let merged_val: Value = serde_json::from_str(&merged_raw).unwrap();
        assert_eq!(merged_val["data"][1]["display_name"], "Drive (Work)");

        let identities: IdentitiesFn = Arc::new(|| {
            Ok(vec![
                LendingIdentity {
                    id: "borrower-1".to_owned(),
                    name: "Personal".to_owned(),
                    grants: vec![],
                    tool_logins: BTreeMap::from([("web-search".to_owned(), "lender-1".to_owned())]),
                },
                LendingIdentity {
                    id: "lender-1".to_owned(),
                    name: "Work".to_owned(),
                    grants: vec![IdentityGrant {
                        to: "borrower-1".to_owned(),
                        features: vec!["connectors".to_owned(), "server-tools".to_owned()],
                        sessions: None,
                    }],
                    tool_logins: BTreeMap::new(),
                },
            ])
        });

        let id_lookup = create_lender_connector_id_lookup(
            http_get,
            "https://api.anthropic.com".to_owned(),
            Arc::new(|_| Box::pin(async { Some("lender-bearer".to_owned()) })),
            Arc::new(|| 1_000.0),
        );
        let proxy_rewriter =
            connector_proxy_authorization_rewriter(Arc::new(ConnectorProxyAuthDeps {
                identity_of_token: Arc::new(
                    |t| Ok((t == "cap-1").then(|| "borrower-1".to_owned())),
                ),
                identities: Arc::clone(&identities),
                identities_dir: "/ids".to_owned(),
                login_port: login_port.clone(),
                now_ms: Arc::new(|| 1_000),
                owners,
                lender_connector_ids: id_lookup,
            }));
        let proxy_req = Request::builder()
            .method(Method::POST)
            .uri("/v1/mcp/srv-lent/tools/call")
            .body(empty_body())
            .unwrap();
        let ForwardRewriteOutcome::Rewrite { authorization, .. } = proxy_rewriter(
            CONNECT_CONNECTOR_PROXY_HOST.to_owned(),
            proxy_req,
            Some("cap-1".to_owned()),
        )
        .await
        else {
            panic!("expected Rewrite on lent connector proxy");
        };
        assert_eq!(authorization, "Bearer lender-bearer");

        let web_lend = wired_lend_web_search(
            identities,
            "/ids".to_owned(),
            login_port,
            Arc::new(|| 1_000),
            None,
        );
        assert_eq!(
            web_lend("borrower-1").await,
            Ok(Some("lender-bearer".to_owned()))
        );
    }

    #[tokio::test]
    async fn a_call_is_refused_when_who_lends_to_its_launch_cannot_be_read() {
        struct NoLogin;
        impl LenderLoginPort for NoLogin {
            fn read_credentials_file(&self, _: &str) -> Option<String> {
                None
            }
            fn read_keychain_login(&self, _: &str) -> Option<String> {
                None
            }
        }
        let login_port: Arc<dyn LenderLoginPort + Send + Sync> = Arc::new(NoLogin);
        let identities: IdentitiesFn = Arc::new(|| Err("no listing".to_owned()));
        let identity_of_token: IdentityOfTokenFn = Arc::new(|_| Ok(Some("borrower".to_owned())));
        let no_bearer: BearerOfFn = Arc::new(|_| Box::pin(async { None }));
        let http_get: ConnectorHttpGetFn = Arc::new(|_, _, _| Box::pin(async { None }));
        let rewriter = compose_rewrite_forwarded(vec![
            connector_proxy_authorization_rewriter(Arc::new(ConnectorProxyAuthDeps {
                identity_of_token: Arc::clone(&identity_of_token),
                identities: Arc::clone(&identities),
                identities_dir: "/ids".to_owned(),
                login_port: Arc::clone(&login_port),
                now_ms: Arc::new(|| 1_000),
                owners: Arc::default(),
                lender_connector_ids: create_lender_connector_id_lookup(
                    http_get,
                    "https://api.anthropic.com".to_owned(),
                    no_bearer,
                    Arc::new(|| 1_000.0),
                ),
            })),
            tool_surface_authorization_rewriter(Arc::new(ToolSurfaceAuthDeps {
                identity_of_token,
                identities: Arc::clone(&identities),
                identities_dir: "/ids".to_owned(),
                login_port: Arc::clone(&login_port),
                now_ms: Arc::new(|| 1_000),
                on_lent: None,
            })),
        ]);
        for (host, path) in [
            (CONNECT_CONNECTOR_PROXY_HOST, "/v1/mcp/srv-1/tools/call"),
            (CONNECT_INTERCEPT_HOST, "/v1/design"),
        ] {
            let request = Request::builder().uri(path).body(empty_body()).unwrap();
            let outcome = rewriter(host.to_owned(), request, Some("cap".to_owned())).await;
            assert!(
                matches!(&outcome, ForwardRewriteOutcome::Failed(reason) if reason == "no listing"),
                "{path}"
            );
        }
        let lend = wired_lend_web_search(
            identities,
            "/ids".to_owned(),
            login_port,
            Arc::new(|| 1_000),
            None,
        );
        assert_eq!(lend("borrower").await, Err("no listing".to_owned()));
    }

    #[tokio::test]
    async fn a_lenders_login_is_lent_until_half_a_minute_before_it_expires() {
        struct ExpiresAt(u64);
        impl LenderLoginPort for ExpiresAt {
            fn read_credentials_file(&self, _: &str) -> Option<String> {
                let login = json!({ "accessToken": "lent", "expiresAt": self.0 });
                Some(json!({ "claudeAiOauth": login }).to_string())
            }
            fn read_keychain_login(&self, _: &str) -> Option<String> {
                None
            }
        }
        const NOW_MS: u64 = 1_000_000;
        for (left_ms, lent) in [(45_000, Some("lent")), (20_000, None)] {
            let port = Arc::new(ExpiresAt(NOW_MS + left_ms));
            let bearer_of = stored_bearer_of(port, "/ids".to_owned(), Arc::new(|| NOW_MS));
            assert_eq!(bearer_of("lender".to_owned()).await.as_deref(), lent);
        }
    }
}
