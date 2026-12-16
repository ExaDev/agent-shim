//! Async provider credential resolution (`src/credential.ts`), live `auto` model discovery
//! (`src/frontdoor/servedModel.ts`), cached catalogue reads (`src/frontdoor/cachedCatalogue.ts`),
//! revision-cached provider reads (`src/frontdoor/providerReads.ts`), main-loop route tracking &
//! rewriting (`src/frontdoor/mainLoopRoute.ts`), local-state fault refusal boundary
//! (`src/frontdoor/localStateFault.ts`), and full multi-kind route resolution
//! (`src/frontdoor/providerRoute.ts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::CONTENT_LENGTH;
use http::{HeaderMap, Method};
use serde_json::{Value, json};
use tokio::sync::watch;

use agent_shim_core::antigravity_core::translate::{AUTO_ALIAS, resolve_antigravity_config};
use agent_shim_core::check_report::provider_connect_timeout_ms;
use agent_shim_core::codex_core::translate::resolve_codex_config;
use agent_shim_core::config_store::{ConfigFs, ConfigStoreError, FsEntryKind, config_fault_of};
use agent_shim_core::credentials::cache::{
    CredentialCacheConfig, CredentialCacheEnv, CredentialCacheStore,
};
use agent_shim_core::credentials::{
    CredentialBlock, CredentialCommandOptions, CredentialCommandResult, CredentialKeychainSpec,
    CredentialPort, CredentialResolution, CredentialSource, CredentialTarget,
    ResolveCredentialParams, SecretFileRead, describe_credential, resolve_credential,
};
use agent_shim_core::doctor::checks::expand_members;
use agent_shim_core::elapsed_window::{hold_from, within};
use agent_shim_core::families::{
    FAMILY_PREFIX, build_families, expand_family_members, family_capabilities, family_mode,
    family_named, family_of_ref,
};
use agent_shim_core::launcher_core::catalogue::{
    CATALOGUE_REFRESH_TIMEOUT_MS, CandidateFetchAttempt, CatalogueCache, CatalogueDigest,
    CatalogueModel, catalogue_headers, catalogue_matches_settings, catalogue_urls,
    evaluate_catalogue_responses, filter_catalogue, parse_catalogue_cache,
    parse_catalogue_settings,
};
use agent_shim_core::launcher_core::model_picker::provider_model_rows;
use agent_shim_core::models::{
    IdentityAssertions, claude_name_tier, is_bare_claude_name, without_context_marker,
};
use agent_shim_core::names::{is_stored_name, provider_file_path};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::conditions::{
    ConditionContext, NamedFact, WhenEvaluation, evaluate_when, references_fact,
};
use agent_shim_core::selection::{
    CandidateFacts, Capabilities, Evaluated, Mode, Observation, RequestNeeds, WindowFacts,
    candidate_of, select_member,
};
use agent_shim_core::selectors::{
    ANTHROPIC_ROUTE_NAME, Expansion, Lookup, SelectorPorts, Target, expand_selector_name,
};
use agent_shim_core::stores::identities::is_identity_directory_name;
use agent_shim_core::stores::models::parse_models_config;
use agent_shim_core::stores::providers::{list_provider_names, read_provider};
use agent_shim_core::stores::reserved_provider_name_reason;
use agent_shim_core::stores::route_overrides::{
    OverrideScopeIds, RouteOverridesRead, override_matches,
};
use agent_shim_core::usage::windows::{PoolWindowFacts, QuotaFacts, UsageSnapshot, quota_facts_of};
use agent_shim_net::connect::{CONNECT_INTERCEPT_HOST, ConnectLimits, HTTPS_PORT};
use agent_shim_net::http_client::{PooledHttpClient, segments_body};

use crate::antigravity::{
    AgyCredentialResolver, AntigravityProviderLookup, AntigravityRouteMemory,
    AntigravityRoutePorts, AsyncCommandPort, CachedAntigravityQuotaSource, RealAsyncCommandPort,
    create_antigravity_route_mount, fetch_antigravity_quota_summary,
};
use crate::codex::{
    CodexProviderLookup, CodexRoutePorts, UpstreamFetch, UpstreamRequest, create_codex_route_mount,
    extract_pathname,
};
use crate::custody::{HeldCredentials, restore_credentials};
use crate::passthrough::{PassthroughTarget, create_passthrough_route};
use crate::pipeline::{ResolveRouteFn, RouteResolution, ServedModelReport};
use crate::request_scan::{RequestScan, abandon_body, scan_request_head};
use crate::route::{
    FrontDoorRoute, IDENTITY_HEADER, MESSAGES_BODY_LIMIT_BYTES, ModelChoice, PROVIDER_PATH_PREFIX,
    RoutedRequest, RoutedResponse, encoded_request_message, error_body, is_messages_request,
    parse_provider_path, request_class_of, without_content_length,
};
use crate::splice::{
    DroppedLogCache, HttpRequestEditDeps, ServedModelResolution, ServedModels, TextEdit,
    edited_segments, editing_http_request,
};
use crate::state::{
    DoorFs, FrontDoorLaunch, LaunchRouteKind, MainLoopRouteStore, RouteContext, direct_origin,
    is_transient_read_error, launch_key_of,
};
use crate::top_level_json::{AMBIGUOUS_MODEL_MESSAGE, top_level_model};

#[cfg(test)]
const REQUEST_CLASS_HEADER: &str = "x-claude-code-request-class";

/// Interval before logging another offline-upstream refusal for the same subject (`60_000 ms`).
pub const COULD_NOT_CONNECT_LOG_INTERVAL_MS: f64 = 60_000.0;
/// Maximum lifetime of a cached live `auto` model entry (`60_000 ms`).
pub const SERVED_MODEL_MAX_AGE_MS: f64 = 60_000.0;
/// Default headroom & provider connect timeout (`5_000 ms`).
pub const DEFAULT_PROVIDER_CONNECT_TIMEOUT_MS: u64 = 5_000;

/// Looks up active `models` configuration for an optional session id.
pub type ModelsForFn = Arc<dyn Fn(Option<&str>) -> Option<Value> + Send + Sync>;
/// Reads current stored `UsageSnapshot` for an optional identity id.
pub type UsageSnapshotOfFn = Arc<dyn Fn(Option<&str>) -> Option<UsageSnapshot> + Send + Sync>;
/// Looks up recorded observation facts for a canonical model reference.
pub type ObservationOfFn = Arc<dyn Fn(&str) -> Option<Observation> + Send + Sync>;
/// Dispatch observer invoked on Anthropic passthrough requests.
pub type AnthropicObserveFn = Arc<dyn Fn(&RoutedRequest) -> Result<(), String> + Send + Sync>;
/// Resolves an identity id to its current human name.
pub type IdentityNameOfFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Reads runtime route-override tables or transient read faults.
pub type RouteOverridesFn = Arc<dyn Fn() -> RouteOverridesRead + Send + Sync>;

const CHARS_PER_TOKEN: usize = 4;
const AUTO_MODEL_LITERAL: &str = "auto";
const ANTHROPIC_PREFIX: &str = "anthropic/";
const TIER_MODEL_ENV_VARIABLES: [&str; 3] = [
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];
const OTHER_MODEL_ENV_VARIABLES: [&str; 3] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
];
const DEFAULT_MODEL_VARIABLES: [&str; 4] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];
const TIER_ENV_PAIRS: [(&str, &str); 4] = [
    ("fable", "ANTHROPIC_DEFAULT_FABLE_MODEL"),
    ("opus", "ANTHROPIC_DEFAULT_OPUS_MODEL"),
    ("sonnet", "ANTHROPIC_DEFAULT_SONNET_MODEL"),
    ("haiku", "ANTHROPIC_DEFAULT_HAIKU_MODEL"),
];

// ---------------------------------------------------------------------------
// ConfigFs bridge over DoorFs
// ---------------------------------------------------------------------------

/// Adapts [`DoorFs`] onto [`ConfigFs`] so `agent_shim_core::stores::*` and `usage::store::*`
/// work directly over any front-door filesystem port without duplicating JSON/schema logic.
#[derive(Clone)]
pub struct DoorConfigFs(pub Arc<dyn DoorFs>);

impl fmt::Debug for DoorConfigFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DoorConfigFs").finish_non_exhaustive()
    }
}

impl ConfigFs for DoorConfigFs {
    fn read_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        self.0.read_file_utf8(path)
    }

    fn write_utf8(&self, path: &Path, text: &str) -> io::Result<()> {
        self.0.write_file_private(path, text)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.mkdirp(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let Some(raw) = self.0.read_file_utf8(from)? else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} does not exist", from.display()),
            ));
        };
        self.0.write_file_private(to, &raw)?;
        let _ = self.0.remove_recursive(from);
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.0.remove_recursive(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.remove_recursive(path)
    }

    fn list_dir(&self, path: &Path) -> io::Result<Option<Vec<String>>> {
        if !self.0.is_dir(path) {
            return Ok(None);
        }
        self.0.readdir(path).map(Some)
    }

    fn lstat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        if self.0.is_dir(path) {
            return Ok(Some(FsEntryKind::Dir));
        }
        match self.0.lstat_fingerprint(path)? {
            Some(_) => Ok(Some(FsEntryKind::File)),
            None => Ok(None),
        }
    }

    fn stat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        self.lstat_kind(path)
    }

    fn write_private(&self, path: &Path, text: &str, _durable: bool) -> io::Result<()> {
        self.0.write_file_private(path, text)
    }

    fn write_exclusive(&self, path: &Path, text: &str) -> io::Result<bool> {
        self.0.write_file_exclusive(path, text)
    }

    fn create_dir_private(&self, path: &Path) -> io::Result<()> {
        self.0.mkdir_private(path)
    }
}

// ---------------------------------------------------------------------------
// Credential Block Parser & Async Credential Resolution
// ---------------------------------------------------------------------------

/// Parses a validated provider `credential` JSON object into a [`CredentialBlock`].
#[must_use]
pub fn parse_credential_block(val: &Value) -> Option<CredentialBlock> {
    let obj = val.as_object()?;
    let target = match obj.get("target") {
        None => None,
        Some(v) => Some(match v.as_str()? {
            "bearer" => CredentialTarget::Bearer,
            "apiKey" => CredentialTarget::ApiKey,
            "oauthToken" => CredentialTarget::OauthToken,
            _ => return None,
        }),
    };
    let sources_arr = obj.get("sources")?.as_array()?;
    let mut sources = Vec::with_capacity(sources_arr.len());
    for item in sources_arr {
        let s_obj = item.as_object()?;
        if let Some(env) = s_obj.get("env").and_then(Value::as_str) {
            sources.push(CredentialSource::Env {
                env: env.to_owned(),
            });
        } else if let Some(file) = s_obj.get("file").and_then(Value::as_str) {
            sources.push(CredentialSource::File {
                file: file.to_owned(),
            });
        } else if let Some(lit) = s_obj.get("literal").and_then(Value::as_str) {
            sources.push(CredentialSource::Literal {
                literal: lit.to_owned(),
            });
        } else if let Some(op) = s_obj.get("op").and_then(Value::as_str) {
            sources.push(CredentialSource::Op {
                op: op.to_owned(),
                interactive: s_obj.get("interactive").and_then(Value::as_bool),
                timeout_ms: s_obj.get("timeoutMs").and_then(Value::as_u64),
            });
        } else if let Some(cmd_arr) = s_obj.get("command").and_then(Value::as_array) {
            let cmd = cmd_arr
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>()?;
            sources.push(CredentialSource::Command {
                command: cmd,
                interactive: s_obj.get("interactive").and_then(Value::as_bool),
                timeout_ms: s_obj.get("timeoutMs").and_then(Value::as_u64),
            });
        } else {
            let kc = s_obj.get("keychain").and_then(Value::as_object)?;
            let service = kc.get("service")?.as_str()?.to_owned();
            let account = kc.get("account").and_then(Value::as_str).map(str::to_owned);
            sources.push(CredentialSource::Keychain {
                keychain: CredentialKeychainSpec { service, account },
                interactive: s_obj.get("interactive").and_then(Value::as_bool),
                timeout_ms: s_obj.get("timeoutMs").and_then(Value::as_u64),
            });
        }
    }
    let cache = obj.get("cache").and_then(Value::as_object).map(|c| {
        let ttl = c.get("ttl").and_then(Value::as_str).map(str::to_owned);
        let store = c
            .get("store")
            .and_then(Value::as_str)
            .and_then(|s| match s {
                "file" => Some(CredentialCacheStore::File),
                "keychain" => Some(CredentialCacheStore::Keychain),
                _ => None,
            });
        CredentialCacheConfig { ttl, store }
    });
    Some(CredentialBlock {
        target,
        sources,
        cache,
    })
}

/// Async credential host boundary shared by provider HTTP & Antigravity routes (`AsyncCredentialPort`).
pub trait AsyncCredentialPort: Send + Sync {
    fn read_secret_file<'a>(
        &'a self,
        file_path: &'a str,
    ) -> Pin<Box<dyn Future<Output = SecretFileRead> + Send + 'a>>;
    fn run_command<'a>(
        &'a self,
        argv: &'a [String],
        options: CredentialCommandOptions,
    ) -> Pin<Box<dyn Future<Output = CredentialCommandResult> + Send + 'a>>;
    fn person_present(&self) -> bool;
}

/// Production [`AsyncCredentialPort`] backed by [`RealAsyncCommandPort`] and `std::fs`.
#[derive(Clone, Debug, Default)]
pub struct RealAsyncCredentialPort {
    cmd: RealAsyncCommandPort,
    interactive: bool,
}

impl RealAsyncCredentialPort {
    #[must_use]
    pub const fn new(interactive: bool) -> Self {
        Self {
            cmd: RealAsyncCommandPort,
            interactive,
        }
    }
}

impl AsyncCredentialPort for RealAsyncCredentialPort {
    fn read_secret_file<'a>(
        &'a self,
        file_path: &'a str,
    ) -> Pin<Box<dyn Future<Output = SecretFileRead> + Send + 'a>> {
        let owned = file_path.to_owned();
        Box::pin(async move {
            let expanded = if let Some(rest) = owned.strip_prefix("~/") {
                std::env::var_os("HOME")
                    .map_or_else(|| PathBuf::from(&owned), |h| PathBuf::from(h).join(rest))
            } else {
                PathBuf::from(&owned)
            };
            match std::fs::read_to_string(&expanded) {
                Ok(content) => {
                    #[cfg(unix)]
                    let mode = {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::metadata(&expanded)
                            .ok()
                            .map(|m| m.permissions().mode())
                    };
                    #[cfg(not(unix))]
                    let mode = None;
                    SecretFileRead::Found { content, mode }
                }
                Err(_) => SecretFileRead::Missing,
            }
        })
    }

    fn run_command<'a>(
        &'a self,
        argv: &'a [String],
        options: CredentialCommandOptions,
    ) -> Pin<Box<dyn Future<Output = CredentialCommandResult> + Send + 'a>> {
        Box::pin(async move {
            let out = self
                .cmd
                .run_command(
                    argv,
                    Duration::from_millis(options.timeout_ms.max(1)),
                    options.interactive,
                )
                .await;
            CredentialCommandResult {
                status: out.status,
                stdout: out.stdout,
                stderr: out.stderr,
                timed_out: out.timed_out,
            }
        })
    }

    fn person_present(&self) -> bool {
        self.interactive
    }
}

struct SyncBridgeCredentialPort {
    async_port: Arc<dyn AsyncCredentialPort>,
    rt: tokio::runtime::Handle,
}

impl CredentialPort for SyncBridgeCredentialPort {
    fn read_secret_file(&self, file_path: &str) -> SecretFileRead {
        self.rt
            .block_on(self.async_port.read_secret_file(file_path))
    }

    fn run_command(
        &self,
        argv: &[String],
        options: CredentialCommandOptions,
    ) -> CredentialCommandResult {
        self.rt.block_on(self.async_port.run_command(argv, options))
    }

    fn person_present(&self) -> bool {
        self.async_port.person_present()
    }

    fn cache(&self) -> Option<CredentialCacheEnv<'_>> {
        None
    }
}

/// Resolves `credential` off the async worker threads by delegating [`resolve_credential`]
/// onto `tokio::task::spawn_blocking`.
pub async fn resolve_credential_async(
    credential: CredentialBlock,
    env: BTreeMap<String, String>,
    port: Arc<dyn AsyncCredentialPort>,
    subject: String,
) -> CredentialResolution {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return CredentialResolution::Unavailable {
            message: format!("cannot resolve {subject}: no tokio runtime"),
            exit_code: 64,
        };
    };
    tokio::task::spawn_blocking(move || {
        let bridge = SyncBridgeCredentialPort {
            async_port: port,
            rt,
        };
        resolve_credential(&ResolveCredentialParams {
            credential: &credential,
            env: &env,
            port: &bridge,
            subject: &subject,
            cache_key: None,
            refresh: false,
        })
    })
    .await
    .unwrap_or_else(|e| CredentialResolution::Unavailable {
        message: format!("credential resolver panicked: {e}"),
        exit_code: 64,
    })
}

fn credential_coalesce_key(block: &Value, subject: &str, env: &BTreeMap<String, String>) -> String {
    let mut env_pairs = Vec::new();
    if let Some(arr) = block.get("sources").and_then(Value::as_array) {
        for s in arr {
            if let Some(var) = s.get("env").and_then(Value::as_str) {
                env_pairs.push((var.to_owned(), env.get(var).cloned()));
            }
            if s.get("op").is_some() {
                env_pairs.push((
                    "OP_SERVICE_ACCOUNT_TOKEN".to_owned(),
                    env.get("OP_SERVICE_ACCOUNT_TOKEN").cloned(),
                ));
            }
        }
    }
    json!({ "subject": subject, "block": block, "env": env_pairs }).to_string()
}

/// Coalesces concurrent [`resolve_credential_async`] calls sharing the same credential block
/// (`shareInFlightResolutions`).
pub struct SharedCredentialResolver {
    in_flight: Mutex<BTreeMap<String, watch::Receiver<Option<CredentialResolution>>>>,
}

impl Default for SharedCredentialResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for SharedCredentialResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedCredentialResolver")
            .finish_non_exhaustive()
    }
}

impl SharedCredentialResolver {
    #[must_use]
    pub fn new() -> Self {
        Self {
            in_flight: Mutex::new(BTreeMap::new()),
        }
    }

    pub async fn resolve(
        &self,
        raw_block: &Value,
        credential: CredentialBlock,
        env: BTreeMap<String, String>,
        port: Arc<dyn AsyncCredentialPort>,
        subject: String,
    ) -> CredentialResolution {
        let key = credential_coalesce_key(raw_block, &subject, &env);
        enum ResolveRole {
            Leader(watch::Sender<Option<CredentialResolution>>),
            Follower(watch::Receiver<Option<CredentialResolution>>),
            Unlocked,
        }
        let role = {
            let mut guard = self.in_flight.lock().ok();
            match guard.as_deref_mut() {
                Some(map) => {
                    if let Some(rx) = map.get(&key) {
                        ResolveRole::Follower(rx.clone())
                    } else {
                        let (tx, rx) = watch::channel(None);
                        map.insert(key.clone(), rx);
                        ResolveRole::Leader(tx)
                    }
                }
                None => ResolveRole::Unlocked,
            }
        };
        match role {
            ResolveRole::Leader(tx) => {
                let res = resolve_credential_async(credential, env, port, subject).await;
                if let Ok(mut rm) = self.in_flight.lock() {
                    rm.remove(&key);
                }
                let _ = tx.send(Some(res.clone()));
                res
            }
            ResolveRole::Follower(mut rx) => loop {
                if let Some(res) = rx.borrow_and_update().clone() {
                    return res;
                }
                if rx.changed().await.is_err() {
                    return CredentialResolution::Unavailable {
                        message: "credential resolution cancelled".to_owned(),
                        exit_code: 64,
                    };
                }
            },
            ResolveRole::Unlocked => resolve_credential_async(credential, env, port, subject).await,
        }
    }
}

/// Bridges [`AsyncCredentialPort`] onto [`AsyncCommandPort`] for [`AgyCredentialResolver`].
struct AsyncCredToCommand(Arc<dyn AsyncCredentialPort>);

impl AsyncCommandPort for AsyncCredToCommand {
    fn run_command<'a>(
        &'a self,
        argv: &'a [String],
        timeout: Duration,
        interactive: bool,
    ) -> Pin<Box<dyn Future<Output = crate::antigravity::CommandOutput> + Send + 'a>> {
        Box::pin(async move {
            #[allow(clippy::cast_possible_truncation)]
            let timeout_ms = timeout.as_millis() as u64;
            let res = self
                .0
                .run_command(
                    argv,
                    CredentialCommandOptions {
                        timeout_ms,
                        interactive,
                    },
                )
                .await;
            crate::antigravity::CommandOutput {
                status: res.status,
                timed_out: res.timed_out,
                stdout: res.stdout,
                stderr: res.stderr,
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Live Served Models Lookup (`src/frontdoor/servedModel.ts`)
// ---------------------------------------------------------------------------

/// Async catalogue fetch port (`CatalogueFetch`).
pub type CatalogueFetchFn = Arc<
    dyn Fn(
            String,
            BTreeMap<String, String>,
            Duration,
        ) -> Pin<Box<dyn Future<Output = Result<CandidateFetchAttempt, String>> + Send>>
        + Send
        + Sync,
>;

/// Builds a [`CatalogueFetchFn`] backed by [`UpstreamFetch`].
#[must_use]
pub fn catalogue_fetch_from_upstream(fetch: Arc<dyn UpstreamFetch>) -> CatalogueFetchFn {
    Arc::new(move |url, headers, timeout| {
        let fetch = Arc::clone(&fetch);
        Box::pin(async move {
            #[allow(clippy::cast_possible_truncation)]
            let timeout_ms = timeout.as_millis() as u64;
            match fetch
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
            {
                Ok(resp) => {
                    let status = resp.status;
                    let located = Some(resp.headers.contains_key("location"));
                    let text = resp.text().await.unwrap_or_default();
                    let bytes = text.as_bytes();
                    let body_limit =
                        agent_shim_core::launcher_core::catalogue::CATALOGUE_BODY_LIMIT_BYTES;
                    if bytes.len() > body_limit {
                        return Ok(CandidateFetchAttempt::Error(format!(
                            "catalogue response exceeded {body_limit} byte limit"
                        )));
                    }
                    let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    Ok(CandidateFetchAttempt::Response {
                        status,
                        body,
                        located,
                    })
                }
                Err(err) => Ok(CandidateFetchAttempt::Error(err.to_string())),
            }
        })
    })
}

/// Source description handed to [`LiveServedModelsRegistry`].
#[derive(Clone)]
pub struct ServedModelSource {
    pub name: String,
    pub base_url: String,
    pub catalogue: Option<Value>,
    pub resolve_credential:
        Arc<dyn Fn() -> Pin<Box<dyn Future<Output = CredentialResolution> + Send>> + Send + Sync>,
}

struct CachedServedEntry {
    at: f64,
    model: String,
}

struct CachedFailureEntry {
    at: f64,
    outcome: ServedModelResolution,
}

struct InFlightServed {
    refresh: bool,
    rx: watch::Receiver<Option<ServedModelResolution>>,
}

/// Shared registry resolving `auto` against each provider's live `/v1/models` endpoint cleanly
/// with `SERVED_MODEL_MAX_AGE_MS` caching, failure backoff, and in-flight coalescing.
pub struct LiveServedModelsRegistry {
    fetch: CatalogueFetchFn,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    cache: Mutex<BTreeMap<String, CachedServedEntry>>,
    failures: Mutex<BTreeMap<String, CachedFailureEntry>>,
    in_flight: Mutex<BTreeMap<String, InFlightServed>>,
    refreshed_at: Mutex<BTreeMap<String, f64>>,
}

impl fmt::Debug for LiveServedModelsRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveServedModelsRegistry")
            .finish_non_exhaustive()
    }
}

impl LiveServedModelsRegistry {
    #[must_use]
    pub fn new(fetch: CatalogueFetchFn, now_ms: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        Self {
            fetch,
            now_ms,
            cache: Mutex::new(BTreeMap::new()),
            failures: Mutex::new(BTreeMap::new()),
            in_flight: Mutex::new(BTreeMap::new()),
            refreshed_at: Mutex::new(BTreeMap::new()),
        }
    }

    fn cache_key_of(source: &ServedModelSource) -> String {
        let cat = source.catalogue.as_ref().and_then(Value::as_object);
        json!([
            source.name,
            source.base_url,
            cat.and_then(|c| c.get("url")),
            cat.and_then(|c| c.get("include")),
            cat.and_then(|c| c.get("exclude")),
        ])
        .to_string()
    }

    async fn read_live(
        &self,
        source: &ServedModelSource,
        key: &str,
        refresh: bool,
    ) -> ServedModelResolution {
        let failed = |status: u16, msg: String, remembered: bool| {
            let outcome = ServedModelResolution::Failed {
                status,
                message: msg,
            };
            if remembered && let Ok(mut g) = self.failures.lock() {
                g.insert(
                    key.to_owned(),
                    CachedFailureEntry {
                        at: (self.now_ms)(),
                        outcome: outcome.clone(),
                    },
                );
            }
            outcome
        };

        let cred_res = (source.resolve_credential)().await;
        let cred = match cred_res {
            CredentialResolution::Resolved(c) => c,
            CredentialResolution::Unavailable { message, .. } => {
                return failed(
                    502,
                    format!(
                        "the model \"auto\" follows the model provider \"{}\"'s server serves, but its live model list could not be read because the provider's credential did not resolve: {message}",
                        source.name
                    ),
                    false,
                );
            }
        };

        let configured_url = source
            .catalogue
            .as_ref()
            .and_then(|c| c.get("url"))
            .and_then(Value::as_str);
        let urls = catalogue_urls(&source.base_url, configured_url);
        let headers: BTreeMap<String, String> = catalogue_headers(cred.target, &cred.token)
            .into_iter()
            .collect();
        let timeout = Duration::from_millis(CATALOGUE_REFRESH_TIMEOUT_MS);

        let mut attempts = Vec::with_capacity(urls.len());
        for url in &urls {
            match (self.fetch)(url.clone(), headers.clone(), timeout).await {
                Ok(attempt) => attempts.push((url.as_str(), attempt)),
                Err(detail) => attempts.push((url.as_str(), CandidateFetchAttempt::Error(detail))),
            }
        }
        let cache = match evaluate_catalogue_responses(&attempts, (self.now_ms)()) {
            Ok(c) => c,
            Err(err) => {
                let remembered = !err.unauthorised;
                return failed(
                    502,
                    format!(
                        "the model \"auto\" follows the model provider \"{}\"'s server serves, but its live model list could not be read ({err})",
                        source.name
                    ),
                    remembered,
                );
            }
        };

        let filtered = match source.catalogue.as_ref().and_then(Value::as_object) {
            None => cache.models,
            Some(cat) => {
                let include: Option<Vec<String>> =
                    cat.get("include").and_then(Value::as_array).map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    });
                let exclude: Option<Vec<String>> =
                    cat.get("exclude").and_then(Value::as_array).map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    });
                filter_catalogue(&cache.models, include.as_deref(), exclude.as_deref())
            }
        };

        let Some(first) = filtered.first() else {
            return failed(
                502,
                format!(
                    "the model \"auto\" follows the model provider \"{}\"'s server serves, but no model it lists passes the provider's catalogue include and exclude",
                    source.name
                ),
                true,
            );
        };
        let read_at = (self.now_ms)();
        if let Ok(mut g) = self.failures.lock() {
            g.remove(key);
        }
        if let Ok(mut g) = self.cache.lock() {
            g.insert(
                key.to_owned(),
                CachedServedEntry {
                    at: read_at,
                    model: first.id.clone(),
                },
            );
        }
        if refresh && let Ok(mut g) = self.refreshed_at.lock() {
            g.insert(key.to_owned(), read_at);
        }
        ServedModelResolution::Ok {
            model: first.id.clone(),
        }
    }

    pub async fn resolve(
        &self,
        source: &ServedModelSource,
        refresh: bool,
    ) -> ServedModelResolution {
        let key = Self::cache_key_of(source);
        loop {
            let now = (self.now_ms)();
            if !refresh
                && let Ok(g) = self.cache.lock()
                && let Some(cached) = g.get(&key)
                && within(cached.at, now, SERVED_MODEL_MAX_AGE_MS)
            {
                return ServedModelResolution::Ok {
                    model: cached.model.clone(),
                };
            }

            let pending = {
                let g = self.in_flight.lock().ok();
                g.and_then(|m| m.get(&key).map(|p| (p.refresh, p.rx.clone())))
            };
            if let Some((pend_refresh, mut rx)) = pending {
                if !refresh || pend_refresh {
                    loop {
                        if let Some(res) = rx.borrow_and_update().clone() {
                            return res;
                        }
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                    continue;
                }
                while rx.borrow_and_update().is_none() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
                continue;
            }

            if let Ok(mut fg) = self.failures.lock()
                && let Some(fail) = fg.get_mut(&key)
            {
                #[allow(clippy::cast_precision_loss)]
                let window_ms = CATALOGUE_REFRESH_TIMEOUT_MS as f64;
                let (held, since_ms) = hold_from(fail.at, now, window_ms);
                fail.at = since_ms;
                if held {
                    return fail.outcome.clone();
                }
            }

            if refresh
                && let (Ok(mut rg), Ok(cg)) = (self.refreshed_at.lock(), self.cache.lock())
                && let (Some(last), Some(cached)) = (rg.get_mut(&key), cg.get(&key))
            {
                let (held, since_ms) = hold_from(*last, now, SERVED_MODEL_MAX_AGE_MS);
                *last = since_ms;
                if held {
                    return ServedModelResolution::Ok {
                        model: cached.model.clone(),
                    };
                }
            }

            let tx = {
                let Ok(mut ig) = self.in_flight.lock() else {
                    return self.read_live(source, &key, refresh).await;
                };
                if ig.contains_key(&key) {
                    continue;
                }
                let (tx, rx) = watch::channel(None);
                ig.insert(key.clone(), InFlightServed { refresh, rx });
                tx
            };

            let res = self.read_live(source, &key, refresh).await;
            if let Ok(mut ig) = self.in_flight.lock() {
                ig.remove(&key);
            }
            let _ = tx.send(Some(res.clone()));
            return res;
        }
    }
}

struct BoundServedModels {
    registry: Arc<LiveServedModelsRegistry>,
    source: ServedModelSource,
}

impl ServedModels for BoundServedModels {
    fn resolve(
        &self,
        refresh: bool,
    ) -> Pin<Box<dyn Future<Output = ServedModelResolution> + Send + '_>> {
        Box::pin(async move { self.registry.resolve(&self.source, refresh).await })
    }
}

// ---------------------------------------------------------------------------
// Cached Stored Catalogue Reader (`src/frontdoor/cachedCatalogue.ts`)
// ---------------------------------------------------------------------------

struct ParsedCatalogueEntry {
    revision: String,
    cache: Option<CatalogueCache>,
    digest: Option<CatalogueDigest>,
}

/// Stat-cached reader over `<catalogueDir>/<provider>.json` & `.settings.json` matching
/// `cachingCatalogueModels` in `src/frontdoor/cachedCatalogue.ts`.
pub struct CachingCatalogueModels {
    fs: Arc<dyn DoorFs>,
    catalogue_dir: PathBuf,
    parsed: Mutex<BTreeMap<String, ParsedCatalogueEntry>>,
}

impl fmt::Debug for CachingCatalogueModels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachingCatalogueModels")
            .field("catalogue_dir", &self.catalogue_dir)
            .finish_non_exhaustive()
    }
}

impl CachingCatalogueModels {
    #[must_use]
    pub fn new(fs: Arc<dyn DoorFs>, catalogue_dir: PathBuf) -> Self {
        Self {
            fs,
            catalogue_dir,
            parsed: Mutex::new(BTreeMap::new()),
        }
    }

    fn cache_path(&self, name: &str) -> PathBuf {
        self.catalogue_dir.join(format!("{name}.json"))
    }

    fn digest_path(&self, name: &str) -> PathBuf {
        self.catalogue_dir.join(format!("{name}.settings.json"))
    }

    fn revision_of(&self, name: &str) -> Option<String> {
        let a = self.fs.lstat_fingerprint(&self.cache_path(name)).ok()??;
        let b = self.fs.lstat_fingerprint(&self.digest_path(name)).ok()??;
        Some(format!(
            "{}:{}|{}:{}",
            a.mtime_ms, a.size_bytes, b.mtime_ms, b.size_bytes
        ))
    }

    fn filtered(
        cache: Option<&CatalogueCache>,
        digest: Option<&CatalogueDigest>,
        provider: &Value,
    ) -> Vec<CatalogueModel> {
        let Some(cat) = provider.get("catalogue").and_then(Value::as_object) else {
            return Vec::new();
        };
        let Some(c) = cache else {
            return Vec::new();
        };
        if !catalogue_matches_settings(digest, c.fetched_at, provider) {
            return Vec::new();
        }
        let include: Option<Vec<String>> = cat.get("include").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
        let exclude: Option<Vec<String>> = cat.get("exclude").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
        filter_catalogue(&c.models, include.as_deref(), exclude.as_deref())
    }

    /// Reads filtered cached catalogue models for `name`, returning `Err` on unreadable local file faults.
    ///
    /// # Errors
    ///
    /// Propagates local filesystem I/O errors reading the stored catalogue files.
    pub fn read_models(&self, name: &str, provider: &Value) -> io::Result<Vec<CatalogueModel>> {
        if provider.get("catalogue").is_none() {
            return Ok(Vec::new());
        }
        let rev = self.revision_of(name);
        if let Some(ref r) = rev
            && let Ok(g) = self.parsed.lock()
            && let Some(kept) = g.get(name)
            && kept.revision == *r
        {
            return Ok(Self::filtered(
                kept.cache.as_ref(),
                kept.digest.as_ref(),
                provider,
            ));
        }
        let cache_raw = self.fs.read_file_utf8(&self.cache_path(name))?;
        let digest_raw = self.fs.read_file_utf8(&self.digest_path(name))?;
        let cache = parse_catalogue_cache(cache_raw.as_deref());
        let digest = parse_catalogue_settings(digest_raw.as_deref());
        if let Some(r) = rev
            && self.revision_of(name).as_deref() == Some(r.as_str())
            && let Ok(mut g) = self.parsed.lock()
        {
            let res = Self::filtered(cache.as_ref(), digest.as_ref(), provider);
            g.insert(
                name.to_owned(),
                ParsedCatalogueEntry {
                    revision: r,
                    cache,
                    digest,
                },
            );
            return Ok(res);
        }
        Ok(Self::filtered(cache.as_ref(), digest.as_ref(), provider))
    }
}

// ---------------------------------------------------------------------------
// Revision-Cached Provider Reads (`src/frontdoor/providerReads.ts`)
// ---------------------------------------------------------------------------

/// Internal error used across request-path local-state reads so [`refusing_local_state_faults`]
/// maps transient I/O errors to 503 and configuration faults to 400.
#[derive(Clone, Debug)]
pub enum LocalStateFault {
    Transient(String),
    Config(String),
}

impl LocalStateFault {
    #[must_use]
    pub fn from_io(err: &io::Error) -> Self {
        if is_transient_read_error(err) {
            Self::Transient(format!("{:?}", err.kind()))
        } else {
            Self::Config(format!("{:?}", err.kind()))
        }
    }

    #[must_use]
    pub fn from_config_error(err: &ConfigStoreError) -> Self {
        match err {
            ConfigStoreError::Io { code, message, .. } => {
                if ConfigStoreError::is_transient_io_code(code.as_deref()) {
                    Self::Transient(code.clone().unwrap_or_else(|| message.clone()))
                } else {
                    Self::Config(config_fault_of(err))
                }
            }
            other => Self::Config(config_fault_of(other)),
        }
    }
}

/// Model-tier resolution verdict for a request routed to a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MappedModel {
    AsIs,
    Mapped(String),
    Refused(String),
}

/// Default model resolution for a bare provider name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderDefault {
    Model(String),
    Refusal(String),
}

/// Outcome of looking up one provider by exact filename.
#[derive(Clone, Debug)]
pub enum ProviderLookup {
    Absent,
    Found(Value),
    Invalid(String),
}

pub fn serves_name(model: &str, lists: &[Vec<String>]) -> bool {
    let bare = without_context_marker(model);
    lists.iter().any(|list| {
        list.iter()
            .any(|named| without_context_marker(named) == bare)
    })
}

struct CachedListed {
    revision: String,
    names: BTreeSet<String>,
}

struct CachedProvider {
    revision: String,
    value: Value,
}

/// Revision-cached provider reader matching `src/frontdoor/providerReads.ts`.
pub struct ProviderReads {
    fs: Arc<dyn DoorFs>,
    paths: LayoutPaths,
    models_for: ModelsForFn,
    catalogue_models_of: Option<Arc<CachingCatalogueModels>>,
    listed: Mutex<Option<CachedListed>>,
    loaded: Mutex<BTreeMap<String, CachedProvider>>,
}

impl fmt::Debug for ProviderReads {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderReads")
            .field("providers_dir", &self.paths.providers_dir)
            .finish_non_exhaustive()
    }
}

impl ProviderReads {
    #[must_use]
    pub fn new(
        fs: Arc<dyn DoorFs>,
        paths: LayoutPaths,
        models_for: ModelsForFn,
        catalogue_models_of: Option<Arc<CachingCatalogueModels>>,
    ) -> Self {
        Self {
            fs,
            paths,
            models_for,
            catalogue_models_of,
            listed: Mutex::new(None),
            loaded: Mutex::new(BTreeMap::new()),
        }
    }

    fn rev_of(&self, path: &Path) -> Option<String> {
        let fp = self.fs.lstat_fingerprint(path).ok()??;
        Some(format!("{}:{}", fp.mtime_ms, fp.size_bytes))
    }

    fn provider_names_listed(&self) -> Result<BTreeSet<String>, LocalStateFault> {
        let providers_dir = Path::new(&self.paths.providers_dir);
        let rev = self.rev_of(providers_dir);
        if let Some(ref r) = rev
            && let Ok(g) = self.listed.lock()
            && let Some(ref cached) = *g
            && cached.revision == *r
        {
            return Ok(cached.names.clone());
        }
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        let listed = list_provider_names(&cfg_fs, providers_dir)
            .map_err(|e| LocalStateFault::from_config_error(&e))?;
        let set: BTreeSet<String> = listed.into_iter().collect();
        if let Some(r) = rev
            && self.rev_of(providers_dir).as_deref() == Some(r.as_str())
            && let Ok(mut g) = self.listed.lock()
        {
            *g = Some(CachedListed {
                revision: r,
                names: set.clone(),
            });
        }
        Ok(set)
    }

    /// Reads provider `name` if its exact filename exists, caching by stat revision.
    ///
    /// # Errors
    ///
    /// Propagates transient I/O errors or invalid-provider errors.
    pub fn provider_of(&self, name: &str) -> Result<Option<Value>, ConfigStoreError> {
        let names = match self.provider_names_listed() {
            Ok(s) => s,
            Err(LocalStateFault::Transient(code)) => {
                return Err(ConfigStoreError::Io {
                    path: PathBuf::from(&self.paths.providers_dir),
                    code: Some(code),
                    message: "transient providers dir read error".to_owned(),
                });
            }
            Err(LocalStateFault::Config(msg)) => {
                return Err(ConfigStoreError::Usage(msg));
            }
        };
        if !names.contains(name) {
            return Ok(None);
        }
        let file = provider_file_path(&self.paths.providers_dir, name, None)
            .map_err(ConfigStoreError::from)?;
        let file_path = Path::new(&file);
        let rev = self.rev_of(file_path);
        if let Some(ref r) = rev
            && let Ok(g) = self.loaded.lock()
            && let Some(kept) = g.get(name)
            && kept.revision == *r
        {
            return Ok(Some(kept.value.clone()));
        }
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        let loaded = read_provider(&cfg_fs, &self.paths, name, &|u| {
            agent_shim_host::parse_url(u)
        })?;
        if let (Some(r), Some(v)) = (rev, &loaded)
            && self.rev_of(file_path).as_deref() == Some(r.as_str())
            && let Ok(mut g) = self.loaded.lock()
        {
            g.insert(
                name.to_owned(),
                CachedProvider {
                    revision: r,
                    value: v.clone(),
                },
            );
        }
        Ok(loaded)
    }

    pub fn lookup_provider(&self, name: &str) -> Result<ProviderLookup, LocalStateFault> {
        match self.provider_of(name) {
            Ok(Some(v)) => Ok(ProviderLookup::Found(v)),
            Ok(None) => Ok(ProviderLookup::Absent),
            Err(ConfigStoreError::Io { ref code, .. })
                if ConfigStoreError::is_transient_io_code(code.as_deref()) =>
            {
                Err(LocalStateFault::Transient(
                    code.clone().unwrap_or_else(|| "IO".to_owned()),
                ))
            }
            Err(other) => Ok(ProviderLookup::Invalid(format!(
                "provider \"{name}\" cannot be used because its file is invalid ({}): agent-shim doctor says what is wrong",
                config_fault_of(&other)
            ))),
        }
    }

    pub fn provider_fault_of(&self, name: &str) -> Result<Option<String>, LocalStateFault> {
        match self.lookup_provider(name)? {
            ProviderLookup::Invalid(reason) => Ok(Some(reason)),
            _ => Ok(None),
        }
    }

    pub fn defines_provider(&self, name: &str) -> Result<bool, LocalStateFault> {
        match self.lookup_provider(name)? {
            ProviderLookup::Found(_) | ProviderLookup::Invalid(_) => Ok(true),
            ProviderLookup::Absent => Ok(false),
        }
    }

    pub fn env_models_of(&self, name: &str) -> Result<Vec<String>, LocalStateFault> {
        let ProviderLookup::Found(def) = self.lookup_provider(name)? else {
            return Ok(Vec::new());
        };
        if def.get("kind").and_then(Value::as_str) == Some("router") {
            return Ok(Vec::new());
        }
        let Some(env) = def.get("env").and_then(Value::as_object) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for key in TIER_MODEL_ENV_VARIABLES
            .iter()
            .chain(OTHER_MODEL_ENV_VARIABLES.iter())
        {
            if let Some(val) = env
                .get(*key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.push(val.to_owned());
            }
        }
        Ok(out)
    }

    fn catalogue_models(
        &self,
        name: &str,
        definition: &Value,
    ) -> Result<(Vec<CatalogueModel>, Option<String>), LocalStateFault> {
        let Some(ref reader) = self.catalogue_models_of else {
            return Ok((Vec::new(), None));
        };
        match reader.read_models(name, definition) {
            Ok(models) => Ok((models, None)),
            Err(ioe) if is_transient_read_error(&ioe) => Err(LocalStateFault::from_io(&ioe)),
            Err(ioe) => Ok((Vec::new(), Some(format!("{:?}", ioe.kind())))),
        }
    }

    pub fn default_model_for(
        &self,
        name: &str,
        definition: &Value,
    ) -> Result<ProviderDefault, LocalStateFault> {
        let kind = definition
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("http");
        if kind == "codex" {
            return Ok(ProviderDefault::Model(
                resolve_codex_config(definition.get("codex")).default_model,
            ));
        }
        if kind == "antigravity" {
            let model = definition
                .get("antigravity")
                .and_then(|a| a.get("defaultModel"))
                .and_then(Value::as_str)
                .unwrap_or(AUTO_ALIAS);
            return Ok(ProviderDefault::Model(model.to_owned()));
        }
        if kind == "router" {
            return Ok(ProviderDefault::Refusal(format!(
                "provider \"{name}\" is a router and has no default model of its own: name a model, as {name}/<model>"
            )));
        }
        let env_obj = definition.get("env").and_then(Value::as_object);
        let main_tier = DEFAULT_MODEL_VARIABLES.iter().find_map(|k| {
            env_obj
                .and_then(|e| e.get(*k))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        if let Some(m) = main_tier {
            return Ok(ProviderDefault::Model(m));
        }
        let (cat_models, fault) = self.catalogue_models(name, definition)?;
        if let Some(f) = fault {
            return Ok(ProviderDefault::Refusal(format!(
                "provider \"{name}\" has no default model: its stored catalogue cannot be read ({f}); fix the file's permissions or run `agent-shim provider models {name} --refresh`"
            )));
        }
        let picked = cat_models
            .into_iter()
            .find(|m| m.id != AUTO_MODEL_LITERAL)
            .map(|m| m.id);
        match picked {
            Some(m) => Ok(ProviderDefault::Model(m)),
            None => Ok(ProviderDefault::Refusal(format!(
                "provider \"{name}\" has no default model: give its env {}, or opt it into a catalogue with `agent-shim provider set {name} --catalogue-tier <tier>`, or name a model as {name}/<model> ({name}/auto is the model its server serves)",
                TIER_MODEL_ENV_VARIABLES[0]
            ))),
        }
    }

    pub fn default_model_of(&self, name: &str) -> Result<Option<ProviderDefault>, LocalStateFault> {
        match self.lookup_provider(name)? {
            ProviderLookup::Absent => Ok(None),
            ProviderLookup::Invalid(reason) => Ok(Some(ProviderDefault::Refusal(reason))),
            ProviderLookup::Found(def) => self.default_model_for(name, &def).map(Some),
        }
    }

    pub fn provider_mapping(
        &self,
        provider: &str,
        session_id: Option<&str>,
        requested: &str,
    ) -> Result<(MappedModel, Option<String>), LocalStateFault> {
        let ProviderLookup::Found(def) = self.lookup_provider(provider)? else {
            return Ok((MappedModel::AsIs, None));
        };
        let credential = def
            .get("credential")
            .and_then(parse_credential_block)
            .map(|b| describe_credential(&b));
        let tier = if requested.contains('/') {
            None
        } else {
            claude_name_tier(requested)
        };
        let Some(tier) = tier else {
            return Ok((MappedModel::AsIs, credential));
        };
        let kind = def.get("kind").and_then(Value::as_str).unwrap_or("http");
        if kind == "http" {
            if let Some(env_var) = TIER_ENV_PAIRS
                .iter()
                .find(|(t, _)| *t == tier)
                .map(|(_, v)| *v)
                && let Some(model) = def
                    .get("env")
                    .and_then(Value::as_object)
                    .and_then(|e| e.get(env_var))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                return Ok((
                    MappedModel::Mapped(without_context_marker(model)),
                    credential,
                ));
            }
            let env_models = self.env_models_of(provider)?;
            let (cat_models, _) = self.catalogue_models(provider, &def)?;
            let picker_models: Vec<String> = provider_model_rows(&def, Some(&cat_models))
                .into_iter()
                .map(|r| r.model)
                .collect();
            if serves_name(requested, &[env_models, picker_models]) {
                return Ok((MappedModel::AsIs, credential));
            }
            return Ok((
                match self.default_model_for(provider, &def)? {
                    ProviderDefault::Model(m) => MappedModel::Mapped(without_context_marker(&m)),
                    ProviderDefault::Refusal(_) => MappedModel::AsIs,
                },
                credential,
            ));
        }
        if kind != "router" {
            return Ok((MappedModel::AsIs, credential));
        }
        let pointer = (self.models_for)(session_id).and_then(|m| {
            m.get("tiers")
                .and_then(|t| t.get(tier))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let model = match pointer {
            Some(p) => MappedModel::Mapped(p),
            None => MappedModel::Refused(format!(
                "provider \"{provider}\" routes by model name and the models block has no {tier} tier pointer, so this {tier}-tier request of the session cannot be routed; set models.tiers.{tier}"
            )),
        };
        Ok((model, credential))
    }

    pub fn selector_target(
        &self,
        provider: &str,
        target: &Target,
        session_id: Option<&str>,
    ) -> Result<Result<String, String>, LocalStateFault> {
        match self.lookup_provider(provider)? {
            ProviderLookup::Invalid(reason) => Ok(Err(reason)),
            ProviderLookup::Absent => Ok(Err(format!("no provider named \"{provider}\""))),
            ProviderLookup::Found(def) => {
                let kind = def.get("kind").and_then(Value::as_str).unwrap_or("http");
                Ok(match target {
                    Target::Model(m) => Ok(format!("{provider}/{m}")),
                    Target::None => match self.default_model_for(provider, &def)? {
                        ProviderDefault::Refusal(r) => Err(r),
                        ProviderDefault::Model(m) => {
                            Ok(format!("{provider}/{}", without_context_marker(&m)))
                        }
                    },
                    Target::Class(tier) => {
                        let (mapped, _) = self.provider_mapping(provider, session_id, tier)?;
                        match mapped {
                            MappedModel::Refused(r) => Err(r),
                            MappedModel::AsIs => Ok(format!("{provider}/{tier}")),
                            MappedModel::Mapped(m) => {
                                if kind == "router" {
                                    Ok(m)
                                } else {
                                    Ok(format!("{provider}/{m}"))
                                }
                            }
                        }
                    }
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Main-loop Route Record & Request Rewriting (`src/frontdoor/mainLoopRoute.ts`)
// ---------------------------------------------------------------------------

struct MainLoopRouteEntry {
    launch: FrontDoorLaunch,
    route: Option<RouteContext>,
    persisted: Option<RouteContext>,
    identity: Option<String>,
}

struct IssuedTicket {
    launch: FrontDoorLaunch,
    ticket: u64,
}

struct ClaudeTierMemory {
    launch: FrontDoorLaunch,
    by_tier: BTreeMap<String, String>,
}

struct MainLoopRecordInner {
    routes: BTreeMap<String, MainLoopRouteEntry>,
    issued: BTreeMap<String, IssuedTicket>,
    recorded_under: BTreeMap<String, u64>,
    failed: BTreeSet<String>,
    claude_names: BTreeMap<String, ClaudeTierMemory>,
}

/// Thread-safe record tracking where each launch's latest main-loop request went (`MainLoopRouteRecord`).
pub struct MainLoopRouteRecord {
    holds_launch: Arc<dyn Fn(FrontDoorLaunch) -> bool + Send + Sync>,
    stored: Arc<dyn MainLoopRouteStore>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    inner: Mutex<MainLoopRecordInner>,
}

impl fmt::Debug for MainLoopRouteRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MainLoopRouteRecord")
            .finish_non_exhaustive()
    }
}

impl MainLoopRouteRecord {
    #[must_use]
    pub fn new(
        holds_launch: Arc<dyn Fn(FrontDoorLaunch) -> bool + Send + Sync>,
        stored: Arc<dyn MainLoopRouteStore>,
        log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Self {
        Self {
            holds_launch,
            stored,
            log,
            inner: Mutex::new(MainLoopRecordInner {
                routes: BTreeMap::new(),
                issued: BTreeMap::new(),
                recorded_under: BTreeMap::new(),
                failed: BTreeSet::new(),
                claude_names: BTreeMap::new(),
            }),
        }
    }

    fn drop_ended(
        inner: &mut MainLoopRecordInner,
        except: &str,
        holds: &dyn Fn(FrontDoorLaunch) -> bool,
    ) {
        let ended_routes: Vec<String> = inner
            .routes
            .iter()
            .filter(|(k, v)| k.as_str() != except && !holds(v.launch))
            .map(|(k, _)| k.clone())
            .collect();
        for k in ended_routes {
            inner.routes.remove(&k);
            inner.failed.remove(&k);
        }
        let ended_tickets: Vec<String> = inner
            .issued
            .iter()
            .filter(|(k, v)| k.as_str() != except && !holds(v.launch))
            .map(|(k, _)| k.clone())
            .collect();
        for k in ended_tickets {
            inner.issued.remove(&k);
            inner.recorded_under.remove(&k);
        }
        let ended_names: Vec<String> = inner
            .claude_names
            .iter()
            .filter(|(k, v)| k.as_str() != except && !holds(v.launch))
            .map(|(k, _)| k.clone())
            .collect();
        for k in ended_names {
            inner.claude_names.remove(&k);
        }
    }

    pub fn begin(&self, launch: FrontDoorLaunch) -> u64 {
        let Ok(mut inner) = self.inner.lock() else {
            return 0;
        };
        let key = launch_key_of(launch);
        Self::drop_ended(&mut inner, &key, self.holds_launch.as_ref());
        let ticket = inner.issued.get(&key).map_or(0, |t| t.ticket) + 1;
        inner.issued.insert(key, IssuedTicket { launch, ticket });
        ticket
    }

    pub fn record(&self, launch: FrontDoorLaunch, context: RouteContext, ticket: Option<u64>) {
        if !(self.holds_launch)(launch) {
            return;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let key = launch_key_of(launch);
        Self::drop_ended(&mut inner, &key, self.holds_launch.as_ref());
        if let Some(t) = ticket {
            if let Some(&prev) = inner.recorded_under.get(&key)
                && t <= prev
            {
                return;
            }
            inner.recorded_under.insert(key.clone(), t);
        }
        let existing_persisted = inner.routes.get(&key).and_then(|e| e.persisted.clone());
        let existing_id = inner.routes.get(&key).and_then(|e| e.identity.clone());
        let unchanged = existing_persisted.as_ref().is_some_and(|p| p == &context);
        let (persisted, identity) = if unchanged {
            (existing_persisted, existing_id)
        } else {
            match self.stored.write(launch, &context) {
                Ok(()) => {
                    inner.failed.remove(&key);
                    (
                        Some(context.clone()),
                        self.stored.identity(launch, self.log.as_ref()),
                    )
                }
                Err(err) => {
                    if inner.failed.insert(key.clone()) {
                        (self.log)(&format!(
                            "front door: could not save where launch {}'s main loop went ({err}); it is kept in memory only",
                            launch.pid
                        ));
                    }
                    (existing_persisted, existing_id)
                }
            }
        };
        inner.routes.insert(
            key,
            MainLoopRouteEntry {
                launch,
                route: Some(context),
                persisted,
                identity,
            },
        );
    }

    #[must_use]
    pub fn route_of(&self, launch: FrontDoorLaunch) -> Option<RouteContext> {
        let Ok(mut inner) = self.inner.lock() else {
            return None;
        };
        let key = launch_key_of(launch);
        Self::drop_ended(&mut inner, &key, self.holds_launch.as_ref());
        if let Some(entry) = inner.routes.get(&key) {
            let current_id = self.stored.identity(launch, self.log.as_ref());
            if current_id.is_none() || entry.identity == current_id {
                return entry.route.clone();
            }
        }
        let read_res = self.stored.read(launch, self.log.as_ref()).ok().flatten();
        let identity = self.stored.identity(launch, self.log.as_ref());
        inner.routes.insert(
            key,
            MainLoopRouteEntry {
                launch,
                route: read_res.clone(),
                persisted: read_res.clone(),
                identity,
            },
        );
        read_res
    }

    pub fn note_claude_name(&self, launch: FrontDoorLaunch, model: &str) {
        if !(self.holds_launch)(launch) {
            return;
        }
        let Some(tier) = claude_name_tier(model) else {
            return;
        };
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let key = launch_key_of(launch);
        Self::drop_ended(&mut inner, &key, self.holds_launch.as_ref());
        let bare = without_context_marker(model);
        inner
            .claude_names
            .entry(key)
            .or_insert_with(|| ClaudeTierMemory {
                launch,
                by_tier: BTreeMap::new(),
            })
            .by_tier
            .insert(tier.to_owned(), bare);
    }

    #[must_use]
    pub fn claude_name_of(&self, launch: FrontDoorLaunch, tier: &str) -> Option<String> {
        let inner = self.inner.lock().ok()?;
        let key = launch_key_of(launch);
        inner
            .claude_names
            .get(&key)
            .and_then(|m| m.by_tier.get(tier))
            .cloned()
    }
}

/// Rewrites `model` in an already-buffered whole JSON request body, removing `Content-Length`.
#[must_use]
pub fn with_model(
    request: RoutedRequest,
    whole_bytes: Bytes,
    old_model: &str,
    new_model: &str,
) -> RoutedRequest {
    let _ = old_model;
    let Some(span) = top_level_model(&whole_bytes) else {
        return RoutedRequest {
            body: segments_body(vec![whole_bytes]),
            ..request
        };
    };
    let rep = serde_json::to_string(new_model).unwrap_or_else(|_| "\"\"".to_owned());
    let parts = edited_segments(
        &whole_bytes,
        &[TextEdit {
            start: span.start,
            end: span.end,
            replacement: Some(Bytes::from(rep)),
        }],
    )
    .unwrap_or_else(|_| vec![whole_bytes.clone()]);
    let mut headers = without_content_length(&request.headers);
    headers.remove(CONTENT_LENGTH);
    RoutedRequest {
        headers,
        body: segments_body(parts),
        ..request
    }
}

/// Rewrites `model` inside `head` bytes without buffering the entire conversation body.
#[must_use]
pub fn with_model_in_head(
    replayed: RoutedRequest,
    head_bytes: &[u8],
    new_model: &str,
) -> RoutedRequest {
    let Some(span) = top_level_model(head_bytes) else {
        return replayed;
    };
    if span.end > head_bytes.len() {
        return replayed;
    }
    let rep = serde_json::to_string(new_model).unwrap_or_else(|_| "\"\"".to_owned());
    let mut patched_head = Vec::with_capacity(head_bytes.len() + rep.len());
    patched_head.extend_from_slice(&head_bytes[..span.start]);
    patched_head.extend_from_slice(rep.as_bytes());
    patched_head.extend_from_slice(&head_bytes[span.end..]);
    let head_len = head_bytes.len();
    let tail_body = replayed.body;

    // Build a stream yielding patched_head then remainder after head_bytes[0..head_len].
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(async move {
        use http_body_util::BodyExt;
        let _ = tx.send(Ok(Bytes::from(patched_head))).await;
        let mut skipped = 0usize;
        let mut body = tail_body;
        while let Some(frame) = body.frame().await {
            match frame {
                Ok(f) => {
                    if let Some(chunk) = f.data_ref() {
                        if skipped < head_len {
                            let need_skip = head_len - skipped;
                            if chunk.len() <= need_skip {
                                skipped += chunk.len();
                                continue;
                            }
                            skipped += need_skip;
                            let rest = chunk.slice(need_skip..);
                            if tx.send(Ok(rest)).await.is_err() {
                                return;
                            }
                        } else if tx.send(Ok(chunk.clone())).await.is_err() {
                            return;
                        }
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(io::Error::other(err.to_string()))).await;
                    return;
                }
            }
        }
    });
    let mut headers = without_content_length(&replayed.headers);
    headers.remove(CONTENT_LENGTH);
    RoutedRequest {
        headers,
        body: agent_shim_net::http_client::channel_body(rx),
        ..replayed
    }
}

/// Output of renaming a main-loop request's model (`override` / `selector` / `acct:` self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameOutcome {
    Unchanged,
    Renamed {
        name: String,
        overridden: bool,
        on_anthropic: bool,
    },
    Refusal(String),
}

pub type RenameModelFn = Arc<
    dyn Fn(
            &str,
            &RoutedRequest,
            bool,
            &dyn Fn() -> Option<String>,
        ) -> Result<RenameOutcome, LocalStateFault>
        + Send
        + Sync,
>;

fn is_rc_session_family_path(path: &str) -> bool {
    path == "/v1/code/sessions"
        || path.starts_with("/v1/code/sessions/")
        || path == "/v1/sessions"
        || path.starts_with("/v1/sessions/")
}

/// Wraps an inner [`ResolveRouteFn`] with main-loop tracking and helper following
/// (`followingMainLoop` in `src/frontdoor/mainLoopRoute.ts`).
#[must_use]
pub fn following_main_loop(
    inner: ResolveRouteFn,
    record: Arc<MainLoopRouteRecord>,
    reads: Arc<ProviderReads>,
    rename: RenameModelFn,
    body_limit_bytes: usize,
) -> ResolveRouteFn {
    Arc::new(move |mut request| {
        let inner = Arc::clone(&inner);
        let record = Arc::clone(&record);
        let reads = Arc::clone(&reads);
        let rename = Arc::clone(&rename);
        Box::pin(async move {
            let path = extract_pathname(&request.url).to_owned();
            let scoped = parse_provider_path(&path);
            let unscoped = scoped.is_none();
            let launch = request.session.launch;
            let cls = request_class_of(&request.headers);
            let is_main_loop = cls.is_none() || cls.as_deref() == Some("main");
            let is_inf = is_messages_request(&request.method, &path);

            let mut moved_by_override = false;
            if is_main_loop && unscoped && !is_rc_session_family_path(&path) && is_inf {
                let head_scan = scan_request_head(
                    request,
                    false,
                    Some(crate::request_scan::REQUEST_SCAN_CAP_BYTES),
                    Some(body_limit_bytes),
                )
                .await;
                if head_scan.too_large {
                    abandon_body(head_scan.replayed.body);
                    return RouteResolution::Err {
                        status: 413,
                        message: "request body too large".to_owned(),
                    };
                }
                let head_model = head_scan.model.clone();
                let several = head_scan.has_several_model_fields();
                let head_bytes = head_scan.head_bytes_buf();
                request = head_scan.replayed;
                if let Some(ref model_name) = head_model {
                    if let Some(l) = launch {
                        record.note_claude_name(l, model_name);
                    }
                    let route_prov = || {
                        launch
                            .and_then(|l| record.route_of(l))
                            .and_then(|ctx| match ctx.kind {
                                LaunchRouteKind::Provider { provider } => Some(provider),
                                LaunchRouteKind::Anthropic => None,
                            })
                            .or_else(|| request.session.provider.clone())
                    };
                    match rename(model_name, &request, true, &route_prov) {
                        Err(fault) => {
                            abandon_body(request.body);
                            return match fault {
                                LocalStateFault::Transient(code) => RouteResolution::Err {
                                    status: 503,
                                    message: format!(
                                        "the front door could not read local configuration ({code}); try again"
                                    ),
                                },
                                LocalStateFault::Config(msg) => RouteResolution::Err {
                                    status: 400,
                                    message: msg,
                                },
                            };
                        }
                        Ok(RenameOutcome::Refusal(msg)) => {
                            abandon_body(request.body);
                            return RouteResolution::Err {
                                status: 400,
                                message: msg,
                            };
                        }
                        Ok(RenameOutcome::Unchanged) => {}
                        Ok(RenameOutcome::Renamed {
                            name,
                            overridden,
                            on_anthropic,
                        }) => {
                            if several {
                                abandon_body(request.body);
                                return RouteResolution::Err {
                                    status: 400,
                                    message: AMBIGUOUS_MODEL_MESSAGE.to_owned(),
                                };
                            }
                            moved_by_override = overridden;
                            let target_model = if on_anthropic && name.starts_with(ANTHROPIC_PREFIX)
                            {
                                name[ANTHROPIC_PREFIX.len()..].to_owned()
                            } else {
                                name
                            };
                            if target_model != *model_name && !head_bytes.is_empty() {
                                request = with_model_in_head(request, &head_bytes, &target_model);
                            }
                        }
                    }
                }
            } else if !is_main_loop
                && unscoped
                && request.session.provider.is_none()
                && !is_rc_session_family_path(&path)
                && path.starts_with("/v1/")
                && let Some(l) = launch
                && let Some(ctx) = record.route_of(l)
                && let LaunchRouteKind::Provider { provider } = ctx.kind
            {
                let suffix = &request.url;
                request.url = format!("{PROVIDER_PATH_PREFIX}{provider}{suffix}");
                request.door_scoped = true;
                if is_inf {
                    let head_scan =
                        scan_request_head(request, false, None, Some(body_limit_bytes)).await;
                    let req_model = head_scan.model.clone();
                    let head_bytes = head_scan.head_bytes_buf();
                    request = head_scan.replayed;
                    if let Some(ref m) = req_model {
                        record.note_claude_name(l, m);
                        if let Ok((mapped, _)) = reads.provider_mapping(
                            &provider,
                            request.session.session_id.as_deref(),
                            m,
                        ) {
                            match mapped {
                                MappedModel::Refused(msg) => {
                                    abandon_body(request.body);
                                    return RouteResolution::Err {
                                        status: 400,
                                        message: msg,
                                    };
                                }
                                MappedModel::Mapped(next) => {
                                    if !head_bytes.is_empty() {
                                        request = with_model_in_head(request, &head_bytes, &next);
                                    }
                                }
                                MappedModel::AsIs => {}
                            }
                        }
                    }
                }
            }

            let ticket = if is_main_loop {
                launch.map(|l| record.begin(l))
            } else {
                None
            };
            let sess_provider = request.session.provider.clone();
            let sess_id = request.session.session_id.clone();
            let resolution = inner(request).await;
            if is_main_loop
                && let Some(l) = launch
                && let RouteResolution::Ok(ref resolved) = resolution
            {
                let route_name = resolved.route.name();
                let mut ctx = if let Some(prov) = route_name
                    .strip_prefix("http:")
                    .or_else(|| route_name.strip_prefix("codex:"))
                    .or_else(|| route_name.strip_prefix("antigravity:"))
                    .or_else(|| route_name.strip_prefix("router:"))
                {
                    let mut c = RouteContext::provider(prov);
                    if let Ok((_, cred)) = reads.provider_mapping(prov, sess_id.as_deref(), "") {
                        c.credential = cred;
                    }
                    c
                } else if route_name == "anthropic" {
                    let mut c = RouteContext::anthropic();
                    c.credential = Some("launch login".to_owned());
                    c
                } else {
                    match sess_provider {
                        Some(p) => RouteContext::provider(p),
                        None => RouteContext::anthropic(),
                    }
                };
                ctx.requested_model.clone_from(&resolved.requested_model);
                ctx.served_model.clone_from(&resolved.served_model);
                ctx.moved_by_override = moved_by_override;
                record.record(l, ctx, ticket);
            }
            resolution
        })
    })
}

/// Validates `x-agent-shim-identity` header ids and translates local-state faults into
/// HTTP 400 / 503 answers without exposing host filesystem paths (`refusingLocalStateFaults`).
#[must_use]
pub fn refusing_local_state_faults(
    resolve: ResolveRouteFn,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> ResolveRouteFn {
    Arc::new(move |request| {
        let resolve = Arc::clone(&resolve);
        let log = Arc::clone(&log);
        Box::pin(async move {
            if let Some(ref id) = request.session.identity
                && !is_identity_directory_name(id)
            {
                log(&format!(
                    "front door: a request was refused because its {IDENTITY_HEADER} header names no identity id"
                ));
                return RouteResolution::Err {
                    status: 400,
                    message: format!(
                        "the {IDENTITY_HEADER} header does not name an identity id: an id must be a valid non-dot file name"
                    ),
                };
            }
            resolve(request).await
        })
    })
}

// ---------------------------------------------------------------------------
// Provider Route Resolver (`src/frontdoor/providerRoute.ts`)
// ---------------------------------------------------------------------------

pub type AccountMovesFn = Arc<
    dyn Fn(String, String, String) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send>>
        + Send
        + Sync,
>;

/// Selector-state ports reading profiles, identities, and pools cleanly for `auto/<selector>`.
pub trait SelectorStateLookup: Send + Sync {
    fn profile(&self, name: &str) -> Lookup<Option<String>>;
    fn identity(&self, name: &str) -> Lookup<Option<String>>;
    fn pool(&self, name: &str) -> Lookup<()>;
    fn pool_pick(&self, name: &str) -> Result<String, String>;
    fn same_login(&self, identity: &str, session_identity_id: &str) -> Result<bool, String>;
}

/// Live runtime state read by [`create_provider_route_resolver`].
pub struct ProviderRouteResolverDeps {
    pub fs: Arc<dyn DoorFs>,
    pub paths: LayoutPaths,
    pub http_client: Arc<PooledHttpClient>,
    pub upstream_fetch: Arc<dyn UpstreamFetch>,
    pub credentials: Arc<dyn AsyncCredentialPort>,
    pub codex_ports: Arc<CodexRoutePorts>,
    pub env: BTreeMap<String, String>,
    pub direct_port: Arc<dyn Fn() -> u16 + Send + Sync>,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
    pub main_loop_routes: Arc<MainLoopRouteRecord>,
    pub models_for: Option<ModelsForFn>,
    pub targets: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    pub usage_snapshot_of: Option<UsageSnapshotOfFn>,
    pub observations: Option<ObservationOfFn>,
    pub account_moves: Option<AccountMovesFn>,
    pub rc_self_host_route: Option<Arc<dyn FrontDoorRoute>>,
    pub catalogue_fetch: Option<CatalogueFetchFn>,
    pub catalogue_models: Option<Arc<CachingCatalogueModels>>,
    pub observe_anthropic_passthrough: Option<AnthropicObserveFn>,
    pub identity_name_of: Option<IdentityNameOfFn>,
    pub route_overrides: Option<RouteOverridesFn>,
    pub selector_state: Option<Arc<dyn SelectorStateLookup>>,
    pub messages_body_limit_bytes: Option<usize>,
}

impl fmt::Debug for ProviderRouteResolverDeps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderRouteResolverDeps")
            .field("providers_dir", &self.paths.providers_dir)
            .finish_non_exhaustive()
    }
}

struct BridgedSelectorPorts {
    reads: Arc<ProviderReads>,
    models: Option<Value>,
    targets: Vec<String>,
    state: Option<Arc<dyn SelectorStateLookup>>,
    launch: Option<FrontDoorLaunch>,
    record: Arc<MainLoopRouteRecord>,
    session_id: Option<String>,
    route_prov: Option<String>,
}

impl SelectorPorts for BridgedSelectorPorts {
    fn profile(&self, name: &str) -> Lookup<Option<String>> {
        self.state
            .as_ref()
            .map_or(Lookup::Absent, |s| s.profile(name))
    }

    fn identity(&self, name: &str) -> Lookup<Option<String>> {
        self.state
            .as_ref()
            .map_or(Lookup::Absent, |s| s.identity(name))
    }

    fn pool(&self, name: &str) -> Lookup<()> {
        self.state.as_ref().map_or(Lookup::Absent, |s| s.pool(name))
    }

    fn pool_pick(&self, name: &str) -> Result<String, String> {
        self.state.as_ref().map_or_else(
            || Err(format!("no pool named \"{name}\"")),
            |s| s.pool_pick(name),
        )
    }

    fn provider(&self, name: &str) -> Lookup<()> {
        match self.reads.lookup_provider(name) {
            Ok(ProviderLookup::Found(_)) => Lookup::Found(()),
            Ok(ProviderLookup::Invalid(r)) => Lookup::Invalid(r),
            Ok(ProviderLookup::Absent) | Err(_) => Lookup::Absent,
        }
    }

    fn provider_target(&self, provider: &str, target: &Target) -> Result<String, String> {
        self.reads
            .selector_target(provider, target, self.session_id.as_deref())
            .unwrap_or_else(|e| Err(format!("provider read fault: {e:?}")))
    }

    fn family(&self, key: &str) -> bool {
        let assertions = self
            .models
            .as_ref()
            .map(assertions_from_models)
            .unwrap_or_else(|| IdentityAssertions {
                same: Vec::new(),
                distinct: Vec::new(),
            });
        let fam_settings = self
            .models
            .as_ref()
            .map(family_settings_from_models)
            .unwrap_or_default();
        let fams = build_families(&self.targets, &assertions, &fam_settings);
        family_named(&fams, &format!("{FAMILY_PREFIX}{key}")).is_some()
    }

    fn same_login(&self, identity: &str, session_identity_id: &str) -> Result<bool, String> {
        self.state.as_ref().map_or_else(
            || Ok(identity == session_identity_id),
            |s| s.same_login(identity, session_identity_id),
        )
    }

    fn claude_name_of(&self, tier: &str) -> Option<String> {
        self.launch
            .and_then(|l| self.record.claude_name_of(l, tier))
    }

    fn route_provider(&self) -> Option<String> {
        self.route_prov.clone()
    }
}

struct AttachingCredRoute {
    inner: Arc<dyn FrontDoorRoute>,
    provider: String,
    cred_block: CredentialBlock,
    raw_block: Value,
    env: BTreeMap<String, String>,
    port: Arc<dyn AsyncCredentialPort>,
    shared: Arc<SharedCredentialResolver>,
}

impl FrontDoorRoute for AttachingCredRoute {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn headroom_eligible(&self) -> bool {
        self.inner.headroom_eligible()
    }

    fn headroom_upstream(&self) -> Option<&str> {
        self.inner.headroom_upstream()
    }

    fn serve<'a>(
        &'a self,
        mut request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let res = self
                .shared
                .resolve(
                    &self.raw_block,
                    self.cred_block.clone(),
                    self.env.clone(),
                    Arc::clone(&self.port),
                    format!("provider {}", self.provider),
                )
                .await;
            let resolved = match res {
                CredentialResolution::Resolved(c) => c,
                CredentialResolution::Unavailable { message, .. } => {
                    let mut h = BTreeMap::new();
                    h.insert("Content-Type".to_owned(), "application/json".to_owned());
                    response.start(502, h);
                    response
                        .write(Bytes::from(error_body(
                            502,
                            &format!("the front door has no credential to attach: {message}"),
                        )))
                        .await;
                    response.end().await;
                    return;
                }
            };
            let mut replacement: HeldCredentials = Vec::new();
            let (hn, hv) = match resolved.target {
                CredentialTarget::ApiKey => (
                    http::header::HeaderName::from_static("x-api-key"),
                    http::HeaderValue::from_str(&resolved.token),
                ),
                CredentialTarget::Bearer | CredentialTarget::OauthToken => (
                    http::header::AUTHORIZATION,
                    http::HeaderValue::from_str(&format!("Bearer {}", resolved.token)),
                ),
            };
            if let Ok(val) = hv {
                replacement.push((hn, vec![val]));
            }
            request.headers = restore_credentials(&request.headers, &replacement);
            self.inner.serve(request, response).await;
        })
    }
}

struct ObservingAnthropicRoute {
    inner: Arc<dyn FrontDoorRoute>,
    observer: AnthropicObserveFn,
}

impl FrontDoorRoute for ObservingAnthropicRoute {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn headroom_eligible(&self) -> bool {
        self.inner.headroom_eligible()
    }
    fn headroom_upstream(&self) -> Option<&str> {
        self.inner.headroom_upstream()
    }
    fn observe_dispatch(&self, request: &RoutedRequest) -> Result<(), String> {
        (self.observer)(request)
    }
    fn serve<'a>(
        &'a self,
        request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        self.inner.serve(request, response)
    }
}

struct ServingRewrittenRoute {
    inner: Arc<dyn FrontDoorRoute>,
    url: String,
    headers: HeaderMap,
    body_holder: Mutex<Option<agent_shim_net::http_client::BoxBody>>,
}

impl FrontDoorRoute for ServingRewrittenRoute {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn headroom_eligible(&self) -> bool {
        self.inner.headroom_eligible()
    }
    fn headroom_upstream(&self) -> Option<&str> {
        self.inner.headroom_upstream()
    }
    fn observe_dispatch(&self, request: &RoutedRequest) -> Result<(), String> {
        self.inner.observe_dispatch(request)
    }
    fn serve<'a>(
        &'a self,
        mut request: RoutedRequest,
        response: Arc<dyn RoutedResponse>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        request.url.clone_from(&self.url);
        request.headers = self.headers.clone();
        if let Ok(mut g) = self.body_holder.lock()
            && let Some(b) = g.take()
        {
            request.body = b;
        }
        self.inner.serve(request, response)
    }
}

fn assertions_from_models(models: &Value) -> IdentityAssertions {
    let parse_groups = |k: &str| {
        models
            .get(k)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| {
                        g.as_array().map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect::<Vec<String>>()
                        })
                    })
                    .collect::<Vec<Vec<String>>>()
            })
            .unwrap_or_default()
    };
    let distinct = models
        .get("distinct")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let items = p.as_array()?;
                    Some((
                        items.first()?.as_str()?.to_owned(),
                        items.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    IdentityAssertions {
        same: parse_groups("same"),
        distinct,
    }
}

fn family_settings_from_models(models: &Value) -> Vec<(String, Value)> {
    models
        .get("families")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

fn whole_body_fact_entries(scan: &RequestScan) -> Vec<(String, NamedFact)> {
    let mut out = Vec::new();
    let push_bool = |out: &mut Vec<(String, NamedFact)>, key: &str, val: bool| {
        if scan.whole || val {
            out.push((key.to_owned(), NamedFact::Boolean(val)));
        }
    };
    push_bool(&mut out, "request.hasImage", scan.has_image);
    push_bool(&mut out, "request.toolsPresent", scan.tools_present);
    push_bool(&mut out, "request.thinking", scan.thinking);
    if let Some(m) = scan.max_tokens {
        #[allow(clippy::cast_precision_loss)]
        out.push(("request.maxTokens".to_owned(), NamedFact::Number(m as f64)));
    }
    if let Some(ref model) = scan.model {
        out.push(("request.model".to_owned(), NamedFact::Text(model.clone())));
    }
    out.push((
        "request.isCountTokens".to_owned(),
        NamedFact::Boolean(scan.is_count_tokens),
    ));
    out
}

fn push_quota_facts(prefix: &str, q: &QuotaFacts, into: &mut Vec<(String, NamedFact)>) {
    for (name, w_opt) in [
        ("fiveHour", q.five_hour),
        ("sevenDay", q.seven_day),
        ("extraUsage", q.extra_usage),
    ] {
        if let Some(PoolWindowFacts {
            remaining,
            utilization,
            hours_until_reset,
        }) = w_opt
        {
            into.push((
                format!("{prefix}.{name}.remaining"),
                NamedFact::Number(remaining),
            ));
            into.push((
                format!("{prefix}.{name}.utilization"),
                NamedFact::Number(utilization),
            ));
            into.push((
                format!("{prefix}.{name}.hoursUntilReset"),
                NamedFact::Number(hours_until_reset),
            ));
        }
    }
}

fn candidate_windows_from_quota(q: &QuotaFacts) -> Vec<(String, WindowFacts)> {
    let mut out = Vec::new();
    for (name, w) in [
        ("fiveHour", q.five_hour),
        ("sevenDay", q.seven_day),
        ("extraUsage", q.extra_usage),
    ] {
        if let Some(pw) = w {
            out.push((
                name.to_owned(),
                WindowFacts {
                    remaining: pw.remaining,
                    hours_until_reset: pw.hours_until_reset,
                },
            ));
        }
    }
    out
}

fn pct_encode_component(s: &str) -> String {
    agent_shim_core::headroom::encode_uri_component(s)
}

struct RoutedModelResult {
    provider: String,
    model: String,
    reference: String,
    requested: Option<String>,
    providers: Vec<String>,
}

/// Builds the full request route resolver wiring `http`, `codex`, `antigravity`, and `router`
/// providers alongside route overrides, virtual models, selectors, and main-loop helper following.
#[must_use]
pub fn create_provider_route_resolver(deps: Arc<ProviderRouteResolverDeps>) -> ResolveRouteFn {
    let reads = Arc::new(ProviderReads::new(
        Arc::clone(&deps.fs),
        deps.paths.clone(),
        deps.models_for
            .clone()
            .unwrap_or_else(|| Arc::new(|_| None)),
        deps.catalogue_models.clone(),
    ));
    let shared_cred = Arc::new(SharedCredentialResolver::new());
    let agy_cred = Arc::new(AgyCredentialResolver::new(
        Arc::new(AsyncCredToCommand(Arc::clone(&deps.credentials))),
        Arc::clone(&deps.now_ms),
    ));
    let could_not_connect_log = Arc::new(Mutex::new(BTreeMap::<String, f64>::new()));
    let could_not_connect_for = {
        let log = Arc::clone(&deps.log);
        let now_ms = Arc::clone(&deps.now_ms);
        let stamp_map = Arc::clone(&could_not_connect_log);
        move |subject: String| -> Arc<dyn Fn(&str) + Send + Sync> {
            let log = Arc::clone(&log);
            let now_ms = Arc::clone(&now_ms);
            let stamp_map = Arc::clone(&stamp_map);
            Arc::new(move |line: &str| {
                let now = now_ms();
                if let Ok(mut g) = stamp_map.lock() {
                    if let Some(&last) = g.get(&subject) {
                        let (held, since_ms) =
                            hold_from(last, now, COULD_NOT_CONNECT_LOG_INTERVAL_MS);
                        g.insert(subject.clone(), since_ms);
                        if held {
                            return;
                        }
                    }
                    g.insert(subject.clone(), now);
                }
                log(&format!("front door: {line}"));
            })
        }
    };

    let passthrough_cache = Arc::new(Mutex::new(
        BTreeMap::<String, Arc<dyn FrontDoorRoute>>::new(),
    ));
    let passthrough_for = {
        let client = Arc::clone(&deps.http_client);
        let cnc = could_not_connect_for.clone();
        let cache = Arc::clone(&passthrough_cache);
        move |name: &str,
              base_url: &str,
              strip_prefix: Option<&str>,
              headroom_upstream: Option<&str>,
              subject: &str,
              connect_timeout_ms: u64|
              -> Arc<dyn FrontDoorRoute> {
            let key = format!(
                "{name}\0{base_url}\0{}\0{}\0{connect_timeout_ms}",
                strip_prefix.unwrap_or(""),
                headroom_upstream.unwrap_or("")
            );
            if let Ok(g) = cache.lock()
                && let Some(r) = g.get(&key)
            {
                return Arc::clone(r);
            }
            let route = create_passthrough_route(
                name,
                PassthroughTarget {
                    base_url: base_url.to_owned(),
                    strip_prefix: strip_prefix.map(str::to_owned),
                    headroom_upstream: headroom_upstream.map(str::to_owned),
                    subject: subject.to_owned(),
                    connect_timeout_ms,
                    could_not_connect: cnc(subject.to_owned()),
                },
                Arc::clone(&client),
            );
            if let Ok(mut g) = cache.lock() {
                g.insert(key, Arc::clone(&route));
            }
            route
        }
    };

    let anthropic_base = passthrough_for(
        "anthropic",
        &format!("https://{CONNECT_INTERCEPT_HOST}:{HTTPS_PORT}"),
        None,
        None,
        "the Anthropic API",
        DEFAULT_PROVIDER_CONNECT_TIMEOUT_MS,
    );
    let oauth_route: Arc<dyn FrontDoorRoute> = match deps.observe_anthropic_passthrough {
        Some(ref obs) => Arc::new(ObservingAnthropicRoute {
            inner: anthropic_base,
            observer: Arc::clone(obs),
        }),
        None => anthropic_base,
    };

    let served_models_reg = deps.catalogue_fetch.as_ref().map(|f| {
        Arc::new(LiveServedModelsRegistry::new(
            Arc::clone(f),
            Arc::clone(&deps.now_ms),
        ))
    });
    let dropped_logged = Arc::new(Mutex::new(DroppedLogCache::new()));
    let agy_quota_sources = Arc::new(Mutex::new(BTreeMap::<
        String,
        Arc<CachedAntigravityQuotaSource>,
    >::new()));
    let agy_memories = Arc::new(Mutex::new(BTreeMap::<
        String,
        Arc<Mutex<AntigravityRouteMemory>>,
    >::new()));
    let routing_memory = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
    let rotations = Arc::new(Mutex::new(BTreeMap::<String, f64>::new()));
    let body_limit_bytes = deps
        .messages_body_limit_bytes
        .unwrap_or(MESSAGES_BODY_LIMIT_BYTES);

    let sync_resolve = {
        let deps = Arc::clone(&deps);
        let reads = Arc::clone(&reads);
        let oauth_route = Arc::clone(&oauth_route);
        let shared_cred = Arc::clone(&shared_cred);
        let agy_cred = Arc::clone(&agy_cred);
        let passthrough_for = passthrough_for;
        let served_models_reg = served_models_reg;
        let dropped_logged = Arc::clone(&dropped_logged);
        let agy_quota_sources = Arc::clone(&agy_quota_sources);
        let agy_memories = Arc::clone(&agy_memories);
        move |request: &RoutedRequest,
              report: &ServedModelReport|
              -> Result<RouteResolution, LocalStateFault> {
            let path = extract_pathname(&request.url);
            let Some((provider, _rest)) = parse_provider_path(path) else {
                if let Some(ref rc) = deps.rc_self_host_route
                    && is_rc_session_family_path(path)
                {
                    return Ok(RouteResolution::Ok(Box::new(
                        crate::pipeline::ResolvedRoute {
                            route: Arc::clone(rc),
                            request: None,
                            model_choice: None,
                            requested_model: None,
                            served_model: None,
                            served_model_report: None,
                        },
                    )));
                }
                if request.session.self_hosted {
                    return Ok(RouteResolution::Err {
                        status: 404,
                        message: format!(
                            "a self-hosted Remote Control session's request is never passed to the real API: {path}"
                        ),
                    });
                }
                return Ok(if path.starts_with("/v1/") {
                    RouteResolution::Ok(Box::new(crate::pipeline::ResolvedRoute {
                        route: Arc::clone(&oauth_route),
                        request: None,
                        model_choice: None,
                        requested_model: None,
                        served_model: None,
                        served_model_report: None,
                    }))
                } else {
                    RouteResolution::Err {
                        status: 404,
                        message: format!("no such endpoint: {path}"),
                    }
                });
            };

            let definition = match reads.lookup_provider(&provider)? {
                ProviderLookup::Absent => {
                    return Ok(RouteResolution::Err {
                        status: 404,
                        message: format!("no provider named \"{provider}\""),
                    });
                }
                ProviderLookup::Invalid(msg) => {
                    return Ok(RouteResolution::Err {
                        status: 500,
                        message: msg,
                    });
                }
                ProviderLookup::Found(v) => v,
            };

            let kind = definition
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("http");
            let origin = direct_origin((deps.direct_port)());

            if kind == "codex" {
                let cfg = resolve_codex_config(definition.get("codex"));
                let ports = Arc::new(CodexRoutePorts {
                    codex_cli: deps.codex_ports.codex_cli.clone(),
                    chatgpt_sign_in: deps.codex_ports.chatgpt_sign_in.clone(),
                    load_provider: Arc::new(move |_| CodexProviderLookup::Ok(cfg.clone())),
                    write_usage_snapshot: deps.codex_ports.write_usage_snapshot.clone(),
                    now_ms: Arc::clone(&deps.codex_ports.now_ms),
                    log: Arc::clone(&deps.codex_ports.log),
                });
                let route = create_codex_route_mount(ports, origin, &provider);
                return Ok(RouteResolution::Ok(Box::new(
                    crate::pipeline::ResolvedRoute {
                        route,
                        request: None,
                        model_choice: None,
                        requested_model: None,
                        served_model: None,
                        served_model_report: None,
                    },
                )));
            }

            if kind == "antigravity" {
                let cfg = resolve_antigravity_config(definition.get("antigravity"));
                let Some(raw_cred) = definition.get("credential").cloned() else {
                    return Ok(RouteResolution::Err {
                        status: 500,
                        message: format!("provider \"{provider}\" missing credential"),
                    });
                };
                let Some(cred_block) = parse_credential_block(&raw_cred) else {
                    return Ok(RouteResolution::Err {
                        status: 500,
                        message: format!("provider \"{provider}\" invalid credential"),
                    });
                };

                let quota_src = {
                    let mut g = agy_quota_sources.lock().ok();
                    match g.as_deref_mut() {
                        Some(m) => {
                            if let Some(s) = m.get(&provider) {
                                Arc::clone(s)
                            } else {
                                let p_name = provider.clone();
                                let rc = raw_cred.clone();
                                let cb = cred_block.clone();
                                let env_c = deps.env.clone();
                                let cred_port = Arc::clone(&deps.credentials);
                                let sc = Arc::clone(&shared_cred);
                                let ac = Arc::clone(&agy_cred);
                                let uf = Arc::clone(&deps.upstream_fetch);
                                let ep = cfg.cloud.endpoint.clone();
                                let pid = cfg.cloud.project_id.clone();
                                let s = Arc::new(CachedAntigravityQuotaSource::new(
                                    Arc::new(move |now_ms| {
                                        let rc = rc.clone();
                                        let cb = cb.clone();
                                        let env_c = env_c.clone();
                                        let cred_port = Arc::clone(&cred_port);
                                        let sc = Arc::clone(&sc);
                                        let ac = Arc::clone(&ac);
                                        let uf = Arc::clone(&uf);
                                        let ep = ep.clone();
                                        let pid = pid.clone();
                                        let p_name = p_name.clone();
                                        Box::pin(async move {
                                            let r = sc
                                                .resolve(
                                                    &rc,
                                                    cb,
                                                    env_c,
                                                    cred_port,
                                                    format!("provider {p_name}"),
                                                )
                                                .await;
                                            let CredentialResolution::Resolved(resolved) =
                                                ac.resolve(r).await
                                            else {
                                                return None;
                                            };
                                            fetch_antigravity_quota_summary(
                                                uf.as_ref(),
                                                &resolved.token,
                                                ep.as_deref(),
                                                pid.as_deref(),
                                                now_ms,
                                            )
                                            .await
                                        })
                                    }),
                                    Arc::clone(&deps.now_ms),
                                    None,
                                ));
                                m.insert(provider.clone(), Arc::clone(&s));
                                s
                            }
                        }
                        None => {
                            return Ok(RouteResolution::Err {
                                status: 500,
                                message: "lock error".to_owned(),
                            });
                        }
                    }
                };

                let mem = {
                    let mut g = agy_memories.lock().unwrap();
                    Arc::clone(
                        g.entry(provider.clone())
                            .or_insert_with(|| Arc::new(Mutex::new(AntigravityRouteMemory::new()))),
                    )
                };
                let target = cred_block.target.unwrap_or(CredentialTarget::Bearer);
                let p_name = provider.clone();
                let sc = Arc::clone(&shared_cred);
                let ac = Arc::clone(&agy_cred);
                let env_c = deps.env.clone();
                let port_c = Arc::clone(&deps.credentials);
                let agy_ports = Arc::new(AntigravityRoutePorts {
                    load_provider: Arc::new(move |_| {
                        let rc = raw_cred.clone();
                        let cb = cred_block.clone();
                        let cfg = cfg.clone();
                        let sc = Arc::clone(&sc);
                        let ac = Arc::clone(&ac);
                        let env_c = env_c.clone();
                        let port_c = Arc::clone(&port_c);
                        let p_name = p_name.clone();
                        Box::pin(async move {
                            let r = sc
                                .resolve(&rc, cb, env_c, port_c, format!("provider {p_name}"))
                                .await;
                            match ac.resolve(r).await {
                                CredentialResolution::Resolved(cred) => {
                                    AntigravityProviderLookup::Ok {
                                        config: cfg,
                                        token: cred.token,
                                        target,
                                    }
                                }
                                CredentialResolution::Unavailable { message, .. } => {
                                    AntigravityProviderLookup::Err {
                                        status: 401,
                                        message,
                                    }
                                }
                            }
                        })
                    }),
                    fetch: Arc::clone(&deps.upstream_fetch),
                    local_connector: None,
                    quota_source: Some(Arc::new(move || quota_src.get())),
                    now_ms: Arc::clone(&deps.now_ms),
                    fallback_id: Arc::new(agent_shim_net::http_server::random_uuid_v4),
                    memory: mem,
                });
                let route = create_antigravity_route_mount(agy_ports, origin, provider);
                return Ok(RouteResolution::Ok(Box::new(
                    crate::pipeline::ResolvedRoute {
                        route,
                        request: None,
                        model_choice: None,
                        requested_model: None,
                        served_model: None,
                        served_model_report: None,
                    },
                )));
            }

            if kind == "router" {
                let prefix = format!("{PROVIDER_PATH_PREFIX}{}", pct_encode_component(&provider));
                let route = passthrough_for(
                    &format!("router:{provider}"),
                    &format!("http://127.0.0.1:{}", (deps.direct_port)()),
                    Some(&prefix),
                    Some(&origin),
                    &format!("router {provider}'s own door listener"),
                    DEFAULT_PROVIDER_CONNECT_TIMEOUT_MS,
                );
                return Ok(RouteResolution::Ok(Box::new(
                    crate::pipeline::ResolvedRoute {
                        route,
                        request: None,
                        model_choice: None,
                        requested_model: None,
                        served_model: None,
                        served_model_report: None,
                    },
                )));
            }

            // Default: http provider
            let base_url = definition
                .get("baseUrl")
                .and_then(Value::as_str)
                .unwrap_or("");
            let prefix = format!("{PROVIDER_PATH_PREFIX}{}", pct_encode_component(&provider));
            let pass = passthrough_for(
                &format!("http:{provider}"),
                base_url,
                Some(&prefix),
                Some(&origin),
                &format!("provider {provider}"),
                provider_connect_timeout_ms(&definition),
            );
            let Some(raw_cred) = definition.get("credential").cloned() else {
                return Ok(RouteResolution::Err {
                    status: 500,
                    message: format!("provider \"{provider}\" missing credential"),
                });
            };
            let Some(cred_block) = parse_credential_block(&raw_cred) else {
                return Ok(RouteResolution::Err {
                    status: 500,
                    message: format!("provider \"{provider}\" invalid credential"),
                });
            };
            let authed: Arc<dyn FrontDoorRoute> = Arc::new(AttachingCredRoute {
                inner: pass,
                provider: provider.clone(),
                cred_block: cred_block.clone(),
                raw_block: raw_cred.clone(),
                env: deps.env.clone(),
                port: Arc::clone(&deps.credentials),
                shared: Arc::clone(&shared_cred),
            });

            let compat = definition.get("compatibility").and_then(Value::as_object);
            let server_tools_drop = compat
                .and_then(|c| c.get("serverTools"))
                .and_then(Value::as_str)
                == Some("drop");
            let tool_references_text = compat
                .and_then(|c| c.get("toolReferences"))
                .and_then(Value::as_str)
                == Some("text");

            let served: Option<Arc<dyn ServedModels>> = served_models_reg.as_ref().map(|reg| {
                let sc = Arc::clone(&shared_cred);
                let rc = raw_cred.clone();
                let cb = cred_block.clone();
                let env_c = deps.env.clone();
                let cp = Arc::clone(&deps.credentials);
                let pn = provider.clone();
                Arc::new(BoundServedModels {
                    registry: Arc::clone(reg),
                    source: ServedModelSource {
                        name: provider.clone(),
                        base_url: base_url.to_owned(),
                        catalogue: definition.get("catalogue").cloned(),
                        resolve_credential: Arc::new(move || {
                            let rc = rc.clone();
                            let cb = cb.clone();
                            let env_c = env_c.clone();
                            let cp = Arc::clone(&cp);
                            let sc = Arc::clone(&sc);
                            let pn = pn.clone();
                            Box::pin(async move {
                                sc.resolve(&rc, cb, env_c, cp, format!("provider {pn}"))
                                    .await
                            })
                        }),
                    },
                }) as Arc<dyn ServedModels>
            });
            let report_slot = Arc::clone(&report.listener);
            let served_cb: Option<crate::splice::ServedModelCallback> =
                Some(Arc::new(move |model: &str| {
                    if let Ok(g) = report_slot.lock()
                        && let Some(ref listener) = *g
                    {
                        listener(model);
                    }
                }));

            let edited = editing_http_request(
                authed,
                HttpRequestEditDeps {
                    provider,
                    server_tools_drop,
                    tool_references_text,
                    served,
                    dropped_logged: Arc::clone(&dropped_logged),
                    dropped_logged_limit: ConnectLimits::production().max_tunnels,
                    log: Arc::clone(&deps.log),
                    served_model_sent: served_cb,
                    body_limit_bytes,
                },
            );

            Ok(RouteResolution::Ok(Box::new(
                crate::pipeline::ResolvedRoute {
                    route: edited,
                    request: None,
                    model_choice: None,
                    requested_model: None,
                    served_model: None,
                    served_model_report: None,
                },
            )))
        }
    };

    let rename_fn: RenameModelFn = {
        let deps = Arc::clone(&deps);
        let reads = Arc::clone(&reads);
        Arc::new(move |model, request, main, route_prov| {
            let path = extract_pathname(&request.url);
            let unscoped = parse_provider_path(path).is_none();
            if !unscoped {
                return Ok(RenameOutcome::Unchanged);
            }
            let overridden = if main
                && is_bare_claude_name(model)
                && let Some(ref ro_fn) = deps.route_overrides
            {
                match ro_fn() {
                    RouteOverridesRead::Fault(msg) => {
                        return Ok(RenameOutcome::Refusal(format!(
                            "{msg}, so the door cannot tell where to route {}; fix or remove the file (agent-shim doctor names what is wrong)",
                            serde_json::to_string(model).unwrap_or_default()
                        )));
                    }
                    RouteOverridesRead::Table(table) => {
                        let identity = request
                            .session
                            .identity
                            .as_deref()
                            .and_then(|id| deps.identity_name_of.as_ref().and_then(|f| f(id)));
                        let provider = if table.get("providers").is_some() {
                            route_prov()
                        } else {
                            None
                        };
                        let ids = OverrideScopeIds {
                            session_id: request.session.session_id.as_deref(),
                            identity: identity.as_deref(),
                            provider: provider.as_deref(),
                        };
                        override_matches(&table, &ids, model)
                            .into_iter()
                            .next()
                            .map(|m| m.target)
                    }
                }
            } else {
                None
            };

            let working_name = overridden.as_deref().unwrap_or(model);
            let selector_ports = BridgedSelectorPorts {
                reads: Arc::clone(&reads),
                models: deps
                    .models_for
                    .as_ref()
                    .and_then(|f| f(request.session.session_id.as_deref())),
                targets: deps.targets.as_ref().map_or_else(Vec::new, |t| t()),
                state: deps.selector_state.clone(),
                launch: request.session.launch,
                record: Arc::clone(&deps.main_loop_routes),
                session_id: request.session.session_id.clone(),
                route_prov: route_prov(),
            };
            let exp = expand_selector_name(
                working_name,
                &selector_ports,
                request.session.identity.as_deref(),
            );
            let outcome = match exp {
                Expansion::Expanded {
                    name, on_anthropic, ..
                } => RenameOutcome::Renamed {
                    name,
                    overridden: overridden.is_some(),
                    on_anthropic,
                },
                Expansion::Refusal(msg) => {
                    return Ok(RenameOutcome::Refusal(if overridden.is_some() {
                        format!(
                            "the route override of {} routes it by {}, which cannot be routed: {msg}",
                            serde_json::to_string(model).unwrap_or_default(),
                            serde_json::to_string(working_name).unwrap_or_default()
                        )
                    } else {
                        msg
                    }));
                }
                Expansion::NotSelector => match overridden {
                    Some(name) => RenameOutcome::Renamed {
                        name,
                        overridden: true,
                        on_anthropic: false,
                    },
                    None => RenameOutcome::Unchanged,
                },
            };

            if let RenameOutcome::Renamed {
                ref name,
                on_anthropic,
                ..
            } = outcome
                && let Some(ref lp) = request.session.provider
                && name.starts_with(ANTHROPIC_PREFIX)
                && (on_anthropic || !reads.defines_provider(ANTHROPIC_ROUTE_NAME)?)
            {
                return Ok(RenameOutcome::Refusal(format!(
                    "this session was launched on provider \"{lp}\", whose requests carry no Anthropic login, so {} cannot be served on the Anthropic route: relaunch the session without --provider (claude @<identity> --resume) to use it",
                    serde_json::to_string(name).unwrap_or_default()
                )));
            }
            Ok(outcome)
        })
    };

    let deps_loop = Arc::clone(&deps);
    let reads_loop = Arc::clone(&reads);
    let core_resolver: ResolveRouteFn = Arc::new(move |orig_request| {
        let deps = Arc::clone(&deps_loop);
        let reads = Arc::clone(&reads_loop);
        let sync_resolve = sync_resolve.clone();
        let routing_memory = Arc::clone(&routing_memory);
        let rotations = Arc::clone(&rotations);
        Box::pin(async move {
            let scoped_request = {
                let p = extract_pathname(&orig_request.url);
                if let Some(ref prov) = orig_request.session.provider
                    && p.starts_with("/v1/")
                    && !is_rc_session_family_path(p)
                {
                    let encoded = pct_encode_component(prov);
                    let mut r = orig_request;
                    r.url = format!("{PROVIDER_PATH_PREFIX}{encoded}{}", r.url);
                    r
                } else {
                    orig_request
                }
            };

            let chose_path = !scoped_request.door_scoped
                && parse_provider_path(extract_pathname(&scoped_request.url)).is_some();
            let mut current = scoped_request;
            let mut name_resolved = false;
            let mut model_choice: Option<ModelChoice> = None;
            let mut requested_model: Option<String> = None;
            let mut served_model: Option<String> = None;
            let report = ServedModelReport::default();
            let mut visited = BTreeSet::new();

            loop {
                let path = extract_pathname(&current.url).to_owned();
                let scoped = parse_provider_path(&path);
                let prov_name = scoped
                    .as_ref()
                    .map(|(p, _)| p.clone())
                    .or_else(|| current.session.provider.clone());
                if let Some(ref pn) = prov_name
                    && !visited.insert(pn.clone())
                {
                    return RouteResolution::Err {
                        status: 500,
                        message: format!(
                            "provider routing cycle: {} -> {pn}",
                            visited.iter().cloned().collect::<Vec<_>>().join(" -> ")
                        ),
                    };
                }

                let is_inf = is_messages_request(&current.method, &path);
                if is_inf
                    && let Some(encoded_msg) =
                        encoded_request_message(&current.headers, prov_name.as_deref())
                {
                    abandon_body(current.body);
                    return RouteResolution::Err {
                        status: 415,
                        message: encoded_msg,
                    };
                }

                let resolves_names = !name_resolved && !is_rc_session_family_path(&path) && is_inf;
                if resolves_names {
                    let scan = scan_request_head(current, true, None, Some(body_limit_bytes)).await;
                    if scan.too_large {
                        abandon_body(scan.replayed.body);
                        return RouteResolution::Err {
                            status: 413,
                            message: format!(
                                "request body too large (limit {body_limit_bytes} bytes)"
                            ),
                        };
                    }
                    if requested_model.is_none() {
                        requested_model.clone_from(&scan.model);
                    }
                    let scan_bytes = scan.bytes.clone().unwrap_or_default();
                    let scan_model = scan.model.clone();
                    let scan_several = scan.has_several_model_fields();
                    let req_needs = RequestNeeds {
                        has_image: scan.has_image,
                        has_tools: scan.tools_present,
                        thinking: scan.thinking,
                        #[allow(clippy::cast_precision_loss)]
                        context_tokens: (scan_bytes.len().div_ceil(CHARS_PER_TOKEN)) as f64,
                    };
                    current = scan.replayed;

                    if let Some(ref asked) = scan_model {
                        let models_val = deps
                            .models_for
                            .as_ref()
                            .and_then(|f| f(current.session.session_id.as_deref()));
                        let acct_target = if !chose_path && asked.starts_with("acct:") {
                            let rest = &asked["acct:".len()..];
                            rest.split_once('/')
                                .filter(|(id, m)| is_stored_name(id) && !m.is_empty())
                                .map(|(id, m)| (id.to_owned(), m.to_owned()))
                        } else {
                            None
                        };
                        if let Some((acct_id, acct_model)) = acct_target {
                            let moved = if let (Some(moves), Some(sid)) =
                                (&deps.account_moves, &current.session.session_id)
                            {
                                moves(sid.clone(), acct_id.clone(), acct_model.clone())
                                    .await
                                    .unwrap_or(false)
                            } else {
                                false
                            };
                            let msg = if moved {
                                format!(
                                    "model \"{acct_model}\" runs under identity \"{acct_id}\"; this session is being moved there and will resume with it"
                                )
                            } else {
                                format!(
                                    "model \"{acct_model}\" runs under identity \"{acct_id}\", which needs a relaunch this session cannot make; start it there with: claude @{acct_id} --resume"
                                )
                            };
                            return RouteResolution::Err {
                                status: 400,
                                message: msg,
                            };
                        }

                        // Resolve qualified / virtual / family / bare provider default.
                        let resolved_model =
                            (|| -> Result<Option<RoutedModelResult>, LocalStateFault> {
                                if asked.contains('/')
                                    && !asked.starts_with("acct:")
                                    && let Some((p, m)) = asked.split_once('/')
                                    && !m.is_empty()
                                {
                                    if let Some(fault) = reads.provider_fault_of(p)? {
                                        return Ok(Some(RoutedModelResult {
                                            provider: String::new(),
                                            model: String::new(),
                                            reference: fault,
                                            requested: Some("__REFUSAL__".to_owned()),
                                            providers: Vec::new(),
                                        }));
                                    }
                                    if reads.defines_provider(p)? {
                                        return Ok(Some(RoutedModelResult {
                                            provider: p.to_owned(),
                                            model: without_context_marker(m),
                                            reference: asked.clone(),
                                            requested: None,
                                            providers: vec![p.to_owned()],
                                        }));
                                    }
                                    return Ok(None);
                                }

                                let is_fam = asked.starts_with(FAMILY_PREFIX);
                                let parsed_models = models_val.as_ref().and_then(|v| {
                                    parse_models_config(
                                        v,
                                        Path::new(&deps.paths.global_config_file),
                                    )
                                    .ok()
                                });
                                let has_virtual = parsed_models
                                    .as_ref()
                                    .and(models_val.as_ref())
                                    .and_then(|v| v.get("virtual"))
                                    .and_then(Value::as_object)
                                    .is_some_and(|virt| virt.contains_key(asked));

                                let served_by_own = if let Some(ref pn) = prov_name {
                                    let env_m = reads.env_models_of(pn)?;
                                    let targets_m: Vec<String> = deps
                                        .targets
                                        .as_ref()
                                        .map_or_else(Vec::new, |t| t())
                                        .into_iter()
                                        .filter_map(|r| {
                                            r.strip_prefix(&format!("{pn}/")).map(str::to_owned)
                                        })
                                        .collect();
                                    serves_name(asked, &[env_m, targets_m])
                                } else {
                                    false
                                };
                                if served_by_own {
                                    return Ok(None);
                                }

                                if !has_virtual && !is_fam {
                                    let bare = without_context_marker(asked);
                                    if reserved_provider_name_reason(&bare).is_none()
                                        && let Some(def) = reads.default_model_of(&bare)?
                                    {
                                        return Ok(Some(match def {
                                            ProviderDefault::Refusal(r) => RoutedModelResult {
                                                provider: String::new(),
                                                model: String::new(),
                                                reference: r,
                                                requested: Some("__REFUSAL__".to_owned()),
                                                providers: Vec::new(),
                                            },
                                            ProviderDefault::Model(m) => RoutedModelResult {
                                                provider: bare.clone(),
                                                model: without_context_marker(&m),
                                                reference: format!("{bare}/{m}"),
                                                requested: None,
                                                providers: vec![bare],
                                            },
                                        }));
                                    }
                                    return Ok(None);
                                }

                                let declared = if is_fam {
                                    vec![asked.clone()]
                                } else {
                                    expand_members(asked, models_val.as_ref()).unwrap_or_default()
                                };
                                let all_targets =
                                    deps.targets.as_ref().map_or_else(Vec::new, |t| t());
                                let assertions = models_val
                                    .as_ref()
                                    .map(assertions_from_models)
                                    .unwrap_or_else(|| IdentityAssertions {
                                        same: Vec::new(),
                                        distinct: Vec::new(),
                                    });
                                let fam_settings = models_val
                                    .as_ref()
                                    .map(family_settings_from_models)
                                    .unwrap_or_default();
                                let fams = build_families(&all_targets, &assertions, &fam_settings);
                                let members: Vec<String> = expand_family_members(&declared, &fams)
                                    .into_iter()
                                    .filter(|m| !m.starts_with("acct:"))
                                    .collect();
                                if members.is_empty() {
                                    return Ok(None);
                                }
                                let mode_str = models_val
                                    .as_ref()
                                    .and_then(|v| v.get("virtual"))
                                    .and_then(|v| v.get(asked))
                                    .and_then(|v| v.get("mode"))
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| {
                                        family_mode(
                                            family_named(&fams, asked)
                                                .map_or(&Value::Null, |f| &f.settings),
                                        )
                                    });
                                let mode = Mode::named(&mode_str).unwrap_or(Mode::Ordered);
                                let snapshot = deps
                                    .usage_snapshot_of
                                    .as_ref()
                                    .and_then(|f| f(current.session.identity.as_deref()));
                                let now = (deps.now_ms)();
                                let cur_ref = routing_memory.lock().ok().and_then(|g| {
                                    current
                                        .session
                                        .session_id
                                        .as_ref()
                                        .and_then(|s| g.get(s).cloned())
                                });

                                let evaluated: Vec<Evaluated> = members
                                    .iter()
                                    .enumerate()
                                    .map(|(idx, member_ref)| {
                                        let p = member_ref.split('/').next().unwrap_or("");
                                        let unified = snapshot
                                            .as_ref()
                                            .and_then(|s| s.providers.get(p))
                                            .and_then(|ps| ps.rate_limit.as_ref())
                                            .and_then(|rl| rl.unified.as_ref());
                                        let q = quota_facts_of(unified, now);
                                        let obs =
                                            deps.observations.as_ref().and_then(|o| o(member_ref));
                                        let price = models_val
                                            .as_ref()
                                            .and_then(|m| m.get("prices"))
                                            .and_then(|pr| pr.get(member_ref))
                                            .and_then(|obj| {
                                                Some((
                                                    obj.get("input")?.as_f64()?,
                                                    obj.get("output")?.as_f64()?,
                                                ))
                                            });
                                        #[allow(clippy::cast_precision_loss)]
                                        let cand = candidate_of(
                                            member_ref,
                                            idx as f64,
                                            &CandidateFacts {
                                                quota: candidate_windows_from_quota(&q),
                                                observation: obs,
                                                price,
                                            },
                                            cur_ref.as_deref() == Some(member_ref.as_str()),
                                        );
                                        let (v, t, th) = family_capabilities(
                                            family_of_ref(&fams, member_ref)
                                                .map_or(&Value::Null, |f| &f.settings),
                                        );
                                        Evaluated {
                                            candidate: cand,
                                            capabilities: Capabilities {
                                                vision: v,
                                                tools: t,
                                                thinking: th,
                                            },
                                        }
                                    })
                                    .collect();
                                let rot = rotations.lock().ok().map_or(0.0, |mut g| {
                                    let entry = g.entry(asked.clone()).or_insert(0.0);
                                    let prev = *entry;
                                    *entry += 1.0;
                                    prev
                                });
                                let sel =
                                    select_member(mode, &evaluated, Some(rot), Some(req_needs));
                                let Some(chosen_ref) = sel.reference else {
                                    return Ok(None);
                                };
                                let Some((p, rest)) = chosen_ref.split_once('/') else {
                                    return Ok(None);
                                };
                                let mut distinct_provs = Vec::new();
                                for m in &members {
                                    if let Some(mp) = m.split('/').next().filter(|s| !s.is_empty())
                                        && !distinct_provs.iter().any(|x| x == mp)
                                    {
                                        distinct_provs.push(mp.to_owned());
                                    }
                                }
                                Ok(Some(RoutedModelResult {
                                    provider: p.to_owned(),
                                    model: without_context_marker(rest),
                                    reference: chosen_ref,
                                    requested: Some(asked.clone()),
                                    providers: distinct_provs,
                                }))
                            })();

                        match resolved_model {
                            Err(LocalStateFault::Transient(code)) => {
                                return RouteResolution::Err {
                                    status: 503,
                                    message: format!(
                                        "the front door could not read local configuration ({code}); try again"
                                    ),
                                };
                            }
                            Err(LocalStateFault::Config(msg)) => {
                                return RouteResolution::Err {
                                    status: 400,
                                    message: msg,
                                };
                            }
                            Ok(Some(res)) if res.requested.as_deref() == Some("__REFUSAL__") => {
                                return RouteResolution::Err {
                                    status: 400,
                                    message: res.reference,
                                };
                            }
                            Ok(Some(routed)) => {
                                if let (Ok(mut g), Some(sid)) =
                                    (routing_memory.lock(), current.session.session_id.clone())
                                {
                                    g.insert(sid, routed.reference.clone());
                                }
                                if served_model.is_none() {
                                    served_model = Some(routed.model.clone());
                                }
                                if let Some(req_alias) = routed.requested {
                                    model_choice = Some(ModelChoice {
                                        requested: req_alias,
                                        providers: routed.providers,
                                    });
                                }
                                if routed.model != *asked {
                                    if scan_several {
                                        return RouteResolution::Err {
                                            status: 400,
                                            message: AMBIGUOUS_MODEL_MESSAGE.to_owned(),
                                        };
                                    }
                                    current = with_model(current, scan_bytes, asked, &routed.model);
                                }
                                if Some(routed.provider.as_str()) != prov_name.as_deref() {
                                    let rest = match prov_name.as_deref() {
                                        Some(pn) => {
                                            let pref = format!(
                                                "{PROVIDER_PATH_PREFIX}{}",
                                                pct_encode_component(pn)
                                            );
                                            path.strip_prefix(&pref).unwrap_or(&path)
                                        }
                                        None => path.as_str(),
                                    };
                                    let q =
                                        current.url.find('?').map_or("", |idx| &current.url[idx..]);
                                    current.url = format!(
                                        "{PROVIDER_PATH_PREFIX}{}{rest}{q}",
                                        pct_encode_component(&routed.provider)
                                    );
                                    name_resolved = true;
                                    continue;
                                }
                            }
                            Ok(None) => {}
                        }
                    }
                }

                // Check HTTP provider's own `routes` list.
                let routes = prov_name
                    .as_deref()
                    .and_then(|pn| reads.provider_of(pn).ok().flatten())
                    .filter(|def| {
                        def.get("kind").and_then(Value::as_str).unwrap_or("http") == "http"
                    })
                    .and_then(|def| def.get("routes").and_then(Value::as_array).cloned())
                    .filter(|r| !r.is_empty());

                let Some(route_entries) = routes else {
                    let sync_res = match sync_resolve(&current, &report) {
                        Ok(r) => r,
                        Err(LocalStateFault::Transient(code)) => {
                            return RouteResolution::Err {
                                status: 503,
                                message: format!(
                                    "the front door could not read local configuration ({code}); try again"
                                ),
                            };
                        }
                        Err(LocalStateFault::Config(msg)) => {
                            return RouteResolution::Err {
                                status: 400,
                                message: msg,
                            };
                        }
                    };
                    return match sync_res {
                        RouteResolution::Ok(mut res) => {
                            let rewritten = Arc::new(ServingRewrittenRoute {
                                inner: Arc::clone(&res.route),
                                url: current.url.clone(),
                                headers: current.headers.clone(),
                                body_holder: Mutex::new(Some(current.body)),
                            });
                            res.route = rewritten;
                            res.model_choice = model_choice;
                            res.requested_model = requested_model;
                            res.served_model = served_model;
                            res.served_model_report = Some(report);
                            RouteResolution::Ok(res)
                        }
                        err => err,
                    };
                };

                let whole = route_entries.iter().any(|entry| {
                    entry.get("model").is_some()
                        || [
                            "request.hasImage",
                            "request.toolsPresent",
                            "request.thinking",
                            "request.maxTokens",
                        ]
                        .iter()
                        .any(|fact| references_fact(entry.get("when"), fact))
                });
                let scan =
                    scan_request_head(current, whole && is_inf, None, Some(body_limit_bytes)).await;
                if scan.too_large {
                    abandon_body(scan.replayed.body);
                    return RouteResolution::Err {
                        status: 413,
                        message: format!("request body too large (limit {body_limit_bytes} bytes)"),
                    };
                }
                if requested_model.is_none() {
                    requested_model.clone_from(&scan.model);
                }
                let mut named_facts = whole_body_fact_entries(&scan);
                let now = (deps.now_ms)();
                if let Some(snap) = deps
                    .usage_snapshot_of
                    .as_ref()
                    .and_then(|f| f(scan.replayed.session.identity.as_deref()))
                {
                    for entry in &route_entries {
                        if let Some(target_prov) = entry.get("provider").and_then(Value::as_str) {
                            let unified = snap
                                .providers
                                .get(target_prov)
                                .and_then(|ps| ps.rate_limit.as_ref())
                                .and_then(|rl| rl.unified.as_ref());
                            let qf = quota_facts_of(unified, now);
                            push_quota_facts(
                                &format!("provider.{target_prov}"),
                                &qf,
                                &mut named_facts,
                            );
                        }
                    }
                }
                let ctx = ConditionContext {
                    now_ms: now,
                    latest_mtime_ms: None,
                    total_size_bytes: None,
                    branch: None,
                    branch_detached: false,
                    env: deps
                        .env
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                    named: named_facts,
                };
                let matched = route_entries.iter().find_map(|entry| {
                    let prov = entry.get("provider")?.as_str()?.to_owned();
                    let mdl = entry
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    match evaluate_when(entry.get("when"), &ctx) {
                        WhenEvaluation::Definite { passed: true, .. } => Some((prov, mdl)),
                        _ => None,
                    }
                });
                let scan_bytes = scan.bytes.clone();
                let scan_model = scan.model.clone();
                let scan_several = scan.has_several_model_fields();
                current = scan.replayed;

                let Some((target_prov, target_model)) = matched else {
                    let sync_res = match sync_resolve(&current, &report) {
                        Ok(r) => r,
                        Err(LocalStateFault::Transient(code)) => {
                            return RouteResolution::Err {
                                status: 503,
                                message: format!(
                                    "the front door could not read local configuration ({code}); try again"
                                ),
                            };
                        }
                        Err(LocalStateFault::Config(msg)) => {
                            return RouteResolution::Err {
                                status: 400,
                                message: msg,
                            };
                        }
                    };
                    return match sync_res {
                        RouteResolution::Ok(mut res) => {
                            res.route = Arc::new(ServingRewrittenRoute {
                                inner: Arc::clone(&res.route),
                                url: current.url.clone(),
                                headers: current.headers.clone(),
                                body_holder: Mutex::new(Some(current.body)),
                            });
                            res.model_choice = model_choice;
                            res.requested_model = requested_model;
                            res.served_model = served_model;
                            res.served_model_report = Some(report);
                            RouteResolution::Ok(res)
                        }
                        err => err,
                    };
                };

                if let (Some(tm), Some(bytes), Some(old_m)) =
                    (target_model.as_deref(), scan_bytes, scan_model.as_deref())
                {
                    if scan_several {
                        return RouteResolution::Err {
                            status: 400,
                            message: AMBIGUOUS_MODEL_MESSAGE.to_owned(),
                        };
                    }
                    current = with_model(current, bytes, old_m, tm);
                    served_model = Some(tm.to_owned());
                } else if let Some(ref old_m) = scan_model {
                    served_model = Some(old_m.clone());
                }

                let rest = match scoped.as_ref() {
                    Some((sp, _)) => {
                        let pref = format!("{PROVIDER_PATH_PREFIX}{}", pct_encode_component(sp));
                        path.strip_prefix(&pref).unwrap_or(&path)
                    }
                    None => path.as_str(),
                };
                let q = current.url.find('?').map_or("", |idx| &current.url[idx..]);
                current.url = format!(
                    "{PROVIDER_PATH_PREFIX}{}{rest}{q}",
                    pct_encode_component(&target_prov)
                );
            }
        })
    });

    refusing_local_state_faults(
        following_main_loop(
            core_resolver,
            Arc::clone(&deps.main_loop_routes),
            reads,
            rename_fn,
            body_limit_bytes,
        ),
        Arc::clone(&deps.log),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::SessionIdentity;
    use crate::state::{FsMainLoopRouteStore, RealDoorFs};
    use agent_shim_net::dial::{DoorDialer, SourcePortRange};
    use agent_shim_net::dns::DoorLookup;
    use agent_shim_net::http_client::full_body;
    use http_body_util::BodyExt;
    use std::net::Ipv4Addr;

    struct FakeCredPort(Mutex<usize>);

    impl AsyncCredentialPort for FakeCredPort {
        fn read_secret_file<'a>(
            &'a self,
            _file_path: &'a str,
        ) -> Pin<Box<dyn Future<Output = SecretFileRead> + Send + 'a>> {
            Box::pin(async { SecretFileRead::Missing })
        }

        fn run_command<'a>(
            &'a self,
            _argv: &'a [String],
            _options: CredentialCommandOptions,
        ) -> Pin<Box<dyn Future<Output = CredentialCommandResult> + Send + 'a>> {
            *self.0.lock().unwrap() += 1;
            Box::pin(async {
                CredentialCommandResult {
                    status: Some(0),
                    stdout: "secret-cmd-tok\n".to_owned(),
                    stderr: String::new(),
                    timed_out: false,
                }
            })
        }

        fn person_present(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn shared_credential_resolver_coalesces_identical_requests() {
        let shared = Arc::new(SharedCredentialResolver::new());
        let port = Arc::new(FakeCredPort(Mutex::new(0)));
        let raw = json!({ "sources": [{ "command": ["echo", "hi"] }] });
        let blk = parse_credential_block(&raw).unwrap();
        let (a, b) = tokio::join!(
            shared.resolve(
                &raw,
                blk.clone(),
                BTreeMap::new(),
                port.clone(),
                "p".to_owned()
            ),
            shared.resolve(&raw, blk, BTreeMap::new(), port.clone(), "p".to_owned()),
        );
        match (a, b) {
            (CredentialResolution::Resolved(ca), CredentialResolution::Resolved(cb)) => {
                assert_eq!(ca.token, "secret-cmd-tok");
                assert_eq!(cb.token, "secret-cmd-tok");
            }
            other => panic!("expected resolved, got {other:?}"),
        }
        assert_eq!(*port.0.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn with_model_and_with_model_in_head_preserve_payload_and_update_model() {
        let (_tx, abort) = watch::channel(false);
        let orig = br#"{"model":"sonnet","messages":[{"role":"user","content":"hi"}]}"#;
        let req = RoutedRequest {
            method: Method::POST,
            url: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            body: full_body(Bytes::from_static(orig)),
            abort: abort.clone(),
            session: SessionIdentity::default(),
            door_scoped: false,
        };
        let patched = with_model(req, Bytes::from_static(orig), "sonnet", "z.ai/glm-5");
        let collected = patched.body.collect().await.unwrap().to_bytes();
        let parsed: Value = serde_json::from_slice(&collected).unwrap();
        assert_eq!(parsed["model"], "z.ai/glm-5");
        assert_eq!(parsed["messages"][0]["content"], "hi");

        let req2 = RoutedRequest {
            method: Method::POST,
            url: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            body: full_body(Bytes::from_static(orig)),
            abort,
            session: SessionIdentity::default(),
            door_scoped: false,
        };
        let patched2 = with_model_in_head(req2, &orig[..24], "opus-custom");
        let collected2 = patched2.body.collect().await.unwrap().to_bytes();
        let parsed2: Value = serde_json::from_slice(&collected2).unwrap();
        assert_eq!(parsed2["model"], "opus-custom");
        assert_eq!(parsed2["messages"][0]["content"], "hi");
    }

    #[tokio::test]
    async fn refusing_local_state_faults_rejects_bad_identity_header_with_400() {
        let inner: ResolveRouteFn = Arc::new(|_| panic!("should not invoke inner resolver"));
        let wrapped = refusing_local_state_faults(inner, Arc::new(|_| {}));
        let (_tx, abort) = watch::channel(false);
        let res = wrapped(RoutedRequest {
            method: Method::POST,
            url: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            body: full_body(""),
            abort,
            session: SessionIdentity {
                identity: Some("../escape".to_owned()),
                ..SessionIdentity::default()
            },
            door_scoped: false,
        })
        .await;
        match res {
            RouteResolution::Err { status, message } => {
                assert_eq!(status, 400);
                assert!(message.contains(IDENTITY_HEADER));
            }
            RouteResolution::Ok(_) => panic!("expected 400 refusal"),
        }
    }

    #[tokio::test]
    async fn provider_route_resolver_resolves_http_codex_antigravity_and_route_overrides() {
        let tmp = std::env::temp_dir().join(format!("agent-shim-pr-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("providers")).unwrap();
        std::fs::create_dir_all(tmp.join("frontdoor/sessions")).unwrap();

        std::fs::write(
            tmp.join("providers/z.ai.json"),
            r#"{"kind":"http","displayName":"z.ai","baseUrl":"https://api.z.ai/api/anthropic","credential":{"sources":[{"literal":"z-tok"}]}}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("providers/cx.json"),
            r#"{"kind":"codex","displayName":"cx","credential":{"sources":[{"literal":"cx-tok"}]},"codex":{"login":"codex-cli"}}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("providers/agy.json"),
            r#"{"kind":"antigravity","displayName":"agy","credential":{"sources":[{"literal":"agy-tok"}]}}"#,
        )
        .unwrap();

        let paths = LayoutPaths::build(&tmp.to_string_lossy());
        let fs = Arc::new(RealDoorFs);
        let dialer = Arc::new(DoorDialer::new(
            Arc::new(SourcePortRange::default_door_range()),
            Arc::new(DoorLookup::with_custom_resolver(|_| async {
                Ok(vec![Ipv4Addr::LOCALHOST])
            })),
        ));
        let client = Arc::new(PooledHttpClient::new(dialer));
        let upstream_fetch: Arc<dyn UpstreamFetch> =
            Arc::new(crate::codex::PooledUpstreamFetch::new(client.clone()));
        let launch = FrontDoorLaunch {
            pid: 901,
            started_at: 42,
        };
        let sessions_dir = tmp.join("frontdoor/sessions");
        crate::state::write_front_door_session(
            fs.as_ref(),
            &sessions_dir,
            &crate::state::FrontDoorSession {
                pid: 901,
                started_at: 42,
                token: "cap".to_owned(),
                supervisor_pid: Some(1),
                session_id: Some("s1".to_owned()),
                identity: None,
                models: None,
                config_dir: None,
                claude_version: None,
            },
        )
        .unwrap();
        let record = Arc::new(MainLoopRouteRecord::new(
            Arc::new(move |l| l == launch),
            Arc::new(FsMainLoopRouteStore::new(fs.clone(), sessions_dir)),
            Arc::new(|_| {}),
        ));
        let dummy_upstream = crate::codex::CodexUpstreamPorts::new(
            upstream_fetch.clone(),
            Arc::new(crate::codex::CodexCliAuthStore::new(
                tmp.join("codex-auth.json"),
                crate::codex::CodexCliAuthPorts {
                    fs: Arc::new(crate::codex::DoorCodexAuthFs(fs.clone())),
                    fetch: upstream_fetch.clone(),
                    now_ms: Arc::new(|| 1_000.0),
                    temp_suffix: "t".to_owned(),
                },
            )),
        );
        let resolver = create_provider_route_resolver(Arc::new(ProviderRouteResolverDeps {
            fs,
            paths,
            http_client: client,
            upstream_fetch: upstream_fetch.clone(),
            credentials: Arc::new(RealAsyncCredentialPort::new(false)),
            codex_ports: Arc::new(CodexRoutePorts {
                codex_cli: dummy_upstream.clone(),
                chatgpt_sign_in: dummy_upstream,
                load_provider: Arc::new(|_| CodexProviderLookup::Ok(resolve_codex_config(None))),
                write_usage_snapshot: None,
                now_ms: Arc::new(|| 1_000.0),
                log: Arc::new(|_| {}),
            }),
            env: BTreeMap::new(),
            direct_port: Arc::new(|| 48_001),
            now_ms: Arc::new(|| 1_700_000_000_000.0),
            log: Arc::new(|_| {}),
            main_loop_routes: Arc::clone(&record),
            models_for: None,
            targets: None,
            usage_snapshot_of: None,
            observations: None,
            account_moves: None,
            rc_self_host_route: None,
            catalogue_fetch: None,
            catalogue_models: None,
            observe_anthropic_passthrough: None,
            identity_name_of: None,
            route_overrides: Some(Arc::new(|| {
                RouteOverridesRead::Table(json!({
                    "schemaVersion": 1,
                    "global": { "haiku": "cx/gpt-5.6-luna" }
                }))
            })),
            selector_state: None,
            messages_body_limit_bytes: None,
        }));

        // Main loop with bare Claude haiku is redirected by route override to codex:cx
        let (_tx, abort) = watch::channel(false);
        let res = resolver(RoutedRequest {
            method: Method::POST,
            url: "/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            body: full_body(r#"{"model":"claude-haiku-4-5","messages":[]}"#),
            abort: abort.clone(),
            session: SessionIdentity {
                launch: Some(launch),
                session_id: Some("s1".to_owned()),
                ..SessionIdentity::default()
            },
            door_scoped: false,
        })
        .await;
        let RouteResolution::Ok(resolved) = res else {
            panic!("expected Ok resolution, got {res:?}");
        };
        assert_eq!(resolved.route.name(), "codex:cx");
        assert!(record.route_of(launch).unwrap().moved_by_override);

        // Background helper follows main loop's recorded provider `cx`
        let mut bg_headers = HeaderMap::new();
        bg_headers.insert(
            http::header::HeaderName::from_static(REQUEST_CLASS_HEADER),
            http::HeaderValue::from_static("background"),
        );
        let bg = resolver(RoutedRequest {
            method: Method::POST,
            url: "/v1/messages".to_owned(),
            headers: bg_headers,
            body: full_body(r#"{"model":"claude-haiku-4-5","messages":[]}"#),
            abort,
            session: SessionIdentity {
                launch: Some(launch),
                session_id: Some("s1".to_owned()),
                ..SessionIdentity::default()
            },
            door_scoped: false,
        })
        .await;
        let RouteResolution::Ok(bg_resolved) = bg else {
            panic!("expected Ok helper follow, got {bg:?}");
        };
        assert_eq!(bg_resolved.route.name(), "codex:cx");

        // Direct Antigravity provider path
        let (_tx2, abort2) = watch::channel(false);
        let agy_res = resolver(RoutedRequest {
            method: Method::POST,
            url: "/providers/agy/v1/messages".to_owned(),
            headers: HeaderMap::new(),
            body: full_body(r#"{"model":"sonnet","messages":[]}"#),
            abort: abort2,
            session: SessionIdentity::default(),
            door_scoped: false,
        })
        .await;
        let RouteResolution::Ok(agy_resolved) = agy_res else {
            panic!("expected antigravity:agy");
        };
        assert_eq!(agy_resolved.route.name(), "antigravity:agy");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
