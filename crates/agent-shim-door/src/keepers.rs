//! Frontdoor background keepers, catalogue & quota refreshers, Anthropic usage probe,
//! window & job schedulers, headroom supervisor coordination, and expiring-quota tracker.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_claude_print::{
    ANTHROPIC_USAGE_FRESHNESS_MS, AbortSignal, ClaudePrintLaunch, NO_PLAN_WINDOWS_FRESHNESS_MS,
    QUOTA_REQUEST_TIMEOUT, RunJobOptions, open_window, probe_usage, run_job,
};
use agent_shim_core::antigravity_core::translate::CCPA_USER_AGENT;
use agent_shim_core::codex_core::auth::CodexCredentials;
use agent_shim_core::config_parse::Parsed;
use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::credentials::CredentialResolution;
use agent_shim_core::doctor::{format_allowlist_file, parse_siwc_file};
use agent_shim_core::elapsed_window::hold_from;
use agent_shim_core::headroom::encode_uri_component;
use agent_shim_core::iso_time::{iso_of, parse_iso_ms};
use agent_shim_core::launcher_core::catalogue::{
    CATALOGUE_BODY_LIMIT_BYTES, CATALOGUE_REFRESH_TIMEOUT_MS, CATALOGUE_REQUEST_TIMEOUT_MS,
    CATALOGUE_RETRY_MS, CandidateFetchAttempt, CatalogueCache, CatalogueFetchError,
    catalogue_binding_path, catalogue_cache_path, catalogue_headers, catalogue_matches_settings,
    catalogue_settings_fingerprint, catalogue_settings_path, catalogue_settings_text,
    catalogue_urls, evaluate_catalogue_responses, parse_catalogue_body, parse_catalogue_cache,
    parse_catalogue_settings, quoted_for_log,
};
use agent_shim_core::launcher_core::identity::pool_name_of;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::pools::pool_member_identity;
use agent_shim_core::resolve::conditions::parse_duration;
use agent_shim_core::runtime_shapes::headroom_state_result;
use agent_shim_core::sha256::{hex, sha256};
use agent_shim_core::stores::identities::require_identity_id;
use agent_shim_core::stores::jobs::list_jobs;
use agent_shim_core::stores::providers::read_provider;
use agent_shim_core::usage::pick::{
    CandidateClass, PoolMember, RankPoolInput, RankPreference, rank_pool,
};
use agent_shim_core::usage::rate_limit::{QuotaWindow, UnifiedRateLimit};
use agent_shim_core::usage::resets::{read_handled_stamps, write_handled_stamps};
use agent_shim_core::usage::windows::{
    AccountMetadata, PlanClass, ProviderAccount, ProviderQuota, ProviderQuotaWindow,
    RateLimitState, UsageRecord, UsageSnapshot, effective_window, format_usage_age_ms, plan_of,
};
use agent_shim_core::usage::{ANTHROPIC_PROVIDER, FIVE_HOUR_WINDOW_MS, SEVEN_DAY_WINDOW_MS};
use agent_shim_host::anchor::{Anchor, due_anchor, zone_offset_ms};
use agent_shim_host::{dial_target_of, parse_url};
use http::Method;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::codex::{CodexAuthStore, UpstreamFetch, UpstreamRequest, extract_pathname};
use crate::provider_route::{
    AsyncCredentialPort, DoorConfigFs, SharedCredentialResolver, parse_credential_block,
};
use crate::state::{
    DoorFs, is_transient_read_error, read_front_door_codex_record, read_front_door_state,
};

const PERCENT: f64 = 100.0;
const SECONDS_PER_HOUR: u64 = 3_600;
const HOURS_PER_DAY: u64 = 24;
const DAYS_PER_MONTH: u64 = 30;
const DAYS_PER_WEEK: u64 = 7;

/// Clock callback returning current epoch milliseconds.
pub type NowMsFn = Arc<dyn Fn() -> f64 + Send + Sync>;
/// Log line sink callback for background keepers.
pub type KeeperLogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// Writes a Codex catalogue credential binding hash atomically.
pub type WriteBindingFn = Arc<dyn Fn(&str, &str) -> io::Result<()> + Send + Sync>;
/// Reads current provider configs for `CatalogueKeeper`.
pub type CatalogueProvidersFn = Arc<dyn Fn() -> Result<Vec<(String, Value)>, String> + Send + Sync>;
/// Reads stored catalogue JSON text for a provider.
pub type CatalogueCacheReadFn =
    Arc<dyn Fn(&str, &Value) -> Result<Option<String>, String> + Send + Sync>;
/// Reads stored settings digest text for an HTTP provider.
pub type CatalogueSettingsReadFn =
    Arc<dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync>;
/// Triggers an asynchronous catalogue refresh for one provider.
pub type CatalogueRefreshFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<(), RefreshError>> + Send>> + Send + Sync,
>;
/// Computes current Codex login binding fingerprint.
pub type CredentialFingerprintFn =
    Arc<dyn Fn(&Value) -> Result<Option<String>, String> + Send + Sync>;
/// Resolves an API key for a quota-endpoint fetch.
pub type QuotaApiKeyFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;
/// Looks up quota-fetching metadata for a named provider.
pub type QuotaLookupFn =
    Arc<dyn Fn(&str) -> Result<Option<QuotaProviderLookup>, String> + Send + Sync>;
/// Reads currently stored quota for `(identity, provider)`.
pub type QuotaReadFn =
    Arc<dyn Fn(&str, &str) -> Result<Option<ProviderQuota>, String> + Send + Sync>;
/// Persists a freshly fetched quota for `(identity, provider)`.
pub type QuotaRecordFn =
    Arc<dyn Fn(&str, &str, ProviderQuota) -> Result<bool, String> + Send + Sync>;
/// Records refreshed Anthropic rate-limit state for an identity.
pub type AnthropicRecordFn = Arc<dyn Fn(&str, RateLimitState) -> Result<(), String> + Send + Sync>;
/// Lists currently anchored identities for the window keeper.
pub type AnchoredListFn = Arc<dyn Fn() -> Vec<AnchoredIdentity> + Send + Sync>;
/// Reads an identity's stored `UsageSnapshot` by id.
pub type SnapshotLookupFn = Arc<dyn Fn(&str) -> Option<UsageSnapshot> + Send + Sync>;
/// Reads current configured jobs for the job keeper.
pub type JobListFn = Arc<dyn Fn() -> Vec<NamedJob> + Send + Sync>;
/// Resolves a job's identity or pool target.
pub type JobTargetResolveFn =
    Arc<dyn Fn(&JobTargetDef) -> Result<Option<String>, String> + Send + Sync>;
/// Spawns a detached headroom supervisor process, returning its PID.
pub type SpawnSupervisorFn = Arc<dyn Fn(&LayoutPaths) -> io::Result<u32> + Send + Sync>;
/// Batch zombie-aware PID liveness query.
pub type RunningAmongFn =
    Arc<dyn Fn(Vec<u32>) -> Pin<Box<dyn Future<Output = BTreeSet<u32>> + Send>> + Send + Sync>;
const HTTP_OK: u16 = 200;
const HTTP_REDIRECTION_START: u16 = 300;
const HTTP_UNAUTHORIZED: u16 = 401;
const HTTP_FORBIDDEN: u16 = 403;

/// Longest recorded catalogue failure reason (`CATALOGUE_FAILURE_REASON_MAX_CHARS`).
pub const CATALOGUE_FAILURE_REASON_MAX_CHARS: usize = 600;

/// Maximum duration one usage-endpoint request may take (`10_000 ms`).
pub const QUOTA_REQUEST_TIMEOUT_MS: u64 = 10_000;

/// Default headroom supervisor start deadline (`120_000 ms`).
pub const HEADROOM_START_TIMEOUT_MS: f64 = 120_000.0;

/// Fraction of a window's span within which `QuotaExpiring` fires (`1/30`).
pub const QUOTA_EXPIRING_WINDOW_FRACTION: f64 = 1.0 / 30.0;

const ZAI_SOURCE: &str = "z.ai";
const ZAI_HOST: &str = "api.z.ai";
const ZAI_QUOTA_URL: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
const ZAI_UNIT_HOURS: i64 = 3;
const ZAI_UNIT_MONTHS: i64 = 5;

const OPENROUTER_SOURCE: &str = "OpenRouter";
const OPENROUTER_HOST: &str = "openrouter.ai";
const OPENROUTER_KEY_URL: &str = "https://openrouter.ai/api/v1/key";
const OPENROUTER_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";

const ANTIGRAVITY_SOURCE: &str = "Cloud Code";
const ANTIGRAVITY_HOST: &str = "daily-cloudcode-pa.googleapis.com";
const ANTIGRAVITY_QUOTA_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";
const ANTIGRAVITY_USER_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const GOOGLE_TOKENINFO_URL: &str = "https://oauth2.googleapis.com/tokeninfo";

fn is_uuid_v4_or_hex(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn current_iso(now_ms: f64) -> String {
    iso_of(now_ms).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

// ===========================================================================
// 1. Stored catalogue, fault isolation, status & failure persistence
// ===========================================================================

/// A stored catalogue or credential file that existed on disk but could not be read.
/// Carries only the fault code/class and never the file path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadableCatalogueError {
    pub fault: String,
    pub code: Option<String>,
}

impl UnreadableCatalogueError {
    #[must_use]
    pub fn new(fault: impl Into<String>, transient: bool) -> Self {
        let fault = fault.into();
        let code = transient.then(|| fault.clone());
        Self { fault, code }
    }
}

impl fmt::Display for UnreadableCatalogueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stored catalogue cannot be read ({})", self.fault)
    }
}

impl std::error::Error for UnreadableCatalogueError {}

/// Extracts a short POSIX/Rust fault code or error class without any filesystem path.
#[must_use]
pub fn catalogue_read_fault(err: &io::Error) -> String {
    let probe = DoorConfigFs(Arc::new(crate::state::RealDoorFs));
    if let Some(code) = probe.fault_code(err) {
        return code;
    }
    "IoError".to_owned()
}

/// Reaction policy when [`TolerantReader`] hits a non-`NotFound` I/O failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnUnreadable {
    /// Swallow fault and treat file as absent.
    Skip,
    /// Raise [`UnreadableCatalogueError`] for every fault.
    RaiseAll,
    /// Raise only when [`is_transient_read_error`] holds; swallow permanent file faults.
    RaiseTransient,
}

/// Single vetted gate for reading stored catalogue state files (`TolerantReader`).
#[derive(Clone)]
pub struct TolerantReader {
    fs: Arc<dyn DoorFs>,
    mode: OnUnreadable,
}

impl fmt::Debug for TolerantReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TolerantReader")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl TolerantReader {
    #[must_use]
    pub fn new(fs: Arc<dyn DoorFs>, mode: OnUnreadable) -> Self {
        Self { fs, mode }
    }

    fn handle_io<T>(&self, err: &io::Error) -> Result<Option<T>, UnreadableCatalogueError> {
        let fault = catalogue_read_fault(err);
        let transient = is_transient_read_error(err);
        match self.mode {
            OnUnreadable::Skip => Ok(None),
            OnUnreadable::RaiseAll => Err(UnreadableCatalogueError::new(fault, transient)),
            OnUnreadable::RaiseTransient => {
                if transient {
                    Err(UnreadableCatalogueError::new(fault, true))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Reads UTF-8 text from `path`.
    ///
    /// # Errors
    ///
    /// Raises [`UnreadableCatalogueError`] according to [`OnUnreadable`].
    pub fn read(&self, path: &Path) -> Result<Option<String>, UnreadableCatalogueError> {
        match self.fs.read_file_utf8(path) {
            Ok(text) => Ok(text),
            Err(err) => self.handle_io(&err),
        }
    }

    /// Returns a revision key `"<mtime>:<size>"` when `path` can be `lstat`ted.
    ///
    /// # Errors
    ///
    /// Raises [`UnreadableCatalogueError`] according to [`OnUnreadable`].
    pub fn revision_of(&self, path: &Path) -> Result<Option<String>, UnreadableCatalogueError> {
        match self.fs.lstat_fingerprint(path) {
            Ok(Some(fp)) => Ok(Some(format!("{}:{}", fp.mtime_ms, fp.size_bytes))),
            Ok(None) => Ok(None),
            Err(err) => self.handle_io(&err),
        }
    }
}

/// Supervisor generation owning a Codex provider's catalogue, binding, status, and failure files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogueOwner {
    pub pid: u32,
    pub generation: String,
}

fn validate_owner_path(paths: &LayoutPaths, owner: &CatalogueOwner, name: &str) -> Option<String> {
    if !is_uuid_v4_or_hex(&owner.generation) {
        return None;
    }
    Some(catalogue_cache_path(
        &paths.catalogue_dir,
        name,
        Some((owner.pid, owner.generation.as_str())),
    ))
}

/// Path holding one provider's refresh state within `owner`'s supervisor generation.
#[must_use]
pub fn catalogue_status_file(paths: &LayoutPaths, owner: &CatalogueOwner, name: &str) -> PathBuf {
    let gen_dir = agent_shim_core::launcher_core::catalogue::catalogue_generation_dir(
        &paths.catalogue_dir,
        owner.pid,
        &owner.generation,
    );
    PathBuf::from(gen_dir).join(format!("{name}.status.json"))
}

/// Path holding why `name`'s last refresh failed in `owner`'s supervisor generation.
#[must_use]
pub fn catalogue_failure_file(paths: &LayoutPaths, owner: &CatalogueOwner, name: &str) -> PathBuf {
    let gen_dir = agent_shim_core::launcher_core::catalogue::catalogue_generation_dir(
        &paths.catalogue_dir,
        owner.pid,
        &owner.generation,
    );
    PathBuf::from(gen_dir)
        .join("failures")
        .join(format!("{name}.json"))
}

/// Reader over a provider's stored catalogue files routed through one [`TolerantReader`].
#[derive(Clone, Debug)]
pub struct StoredCatalogue {
    paths: LayoutPaths,
    reader: TolerantReader,
}

impl StoredCatalogue {
    #[must_use]
    pub const fn new(paths: LayoutPaths, reader: TolerantReader) -> Self {
        Self { paths, reader }
    }

    /// Reads the cached catalogue file for `name`.
    ///
    /// # Errors
    ///
    /// Propagates [`UnreadableCatalogueError`] from [`TolerantReader`].
    pub fn cache_text(
        &self,
        name: &str,
        owner: Option<&CatalogueOwner>,
    ) -> Result<Option<String>, UnreadableCatalogueError> {
        let path_str = match owner {
            Some(o) => validate_owner_path(&self.paths, o, name)
                .ok_or_else(|| UnreadableCatalogueError::new("InvalidGeneration", false))?,
            None => catalogue_cache_path(&self.paths.catalogue_dir, name, None),
        };
        self.reader.read(Path::new(&path_str))
    }

    /// Reads the settings digest file for an HTTP provider's catalogue.
    ///
    /// # Errors
    ///
    /// Propagates [`UnreadableCatalogueError`].
    pub fn digest_text(&self, name: &str) -> Result<Option<String>, UnreadableCatalogueError> {
        let p = catalogue_settings_path(&self.paths.catalogue_dir, name);
        self.reader.read(Path::new(&p))
    }

    /// Reads the non-secret credential binding file for a Codex provider's catalogue.
    ///
    /// # Errors
    ///
    /// Propagates [`UnreadableCatalogueError`].
    pub fn binding_text(
        &self,
        name: &str,
        owner: Option<&CatalogueOwner>,
    ) -> Result<Option<String>, UnreadableCatalogueError> {
        let sup = owner.map(|o| (o.pid, o.generation.as_str()));
        let p = catalogue_binding_path(&self.paths.catalogue_dir, name, sup);
        self.reader.read(Path::new(&p))
    }

    /// Reads the refresh status file in `owner`.
    ///
    /// # Errors
    ///
    /// Propagates [`UnreadableCatalogueError`].
    pub fn status_text(
        &self,
        owner: &CatalogueOwner,
        name: &str,
    ) -> Result<Option<String>, UnreadableCatalogueError> {
        let p = catalogue_status_file(&self.paths, owner, name);
        self.reader.read(&p)
    }

    /// Reads the failure record in `owner`.
    ///
    /// # Errors
    ///
    /// Propagates [`UnreadableCatalogueError`].
    pub fn failure_text(
        &self,
        owner: &CatalogueOwner,
        name: &str,
    ) -> Result<Option<String>, UnreadableCatalogueError> {
        let p = catalogue_failure_file(&self.paths, owner, name);
        self.reader.read(&p)
    }

    /// Composite revision key for an HTTP provider's cache and settings digest files.
    ///
    /// # Errors
    ///
    /// Propagates [`UnreadableCatalogueError`].
    pub fn revision(&self, name: &str) -> Result<Option<String>, UnreadableCatalogueError> {
        let cache_p = catalogue_cache_path(&self.paths.catalogue_dir, name, None);
        let digest_p = catalogue_settings_path(&self.paths.catalogue_dir, name);
        let Some(c_rev) = self.reader.revision_of(Path::new(&cache_p))? else {
            return Ok(None);
        };
        let Some(d_rev) = self.reader.revision_of(Path::new(&digest_p))? else {
            return Ok(None);
        };
        Ok(Some(format!("{c_rev}\0{d_rev}")))
    }
}

/// Lifecycle state published by the catalogue keeper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogueRunStatus {
    Running,
    Ready,
    Failed,
}

impl CatalogueRunStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "running" => Some(Self::Running),
            "ready" => Some(Self::Ready),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Parsed `<name>.status.json` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogueStatusRecord {
    pub status: CatalogueRunStatus,
    pub fingerprint: Option<String>,
    pub recorded_at: Option<f64>,
}

/// Optional metadata persisted beside a failed catalogue refresh.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogueFailureMeta {
    pub redirected: bool,
    pub settings: Option<String>,
}

/// Parsed `failures/<name>.json` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogueFailureRecord {
    pub reason: String,
    pub redirected: bool,
    pub settings: Option<String>,
}

/// Parsed `<name>.binding.json` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogueBinding {
    pub fingerprint: String,
    pub source: String,
    pub revision: String,
}

/// Parses a non-secret catalogue binding file, returning `None` when absent or invalid.
#[must_use]
pub fn parse_catalogue_binding(raw: Option<&str>) -> Option<CatalogueBinding> {
    let raw = raw?;
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "fingerprint" | "source" | "revision"))
    {
        return None;
    }
    let fp = obj
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let src = obj
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let rev = obj
        .get("revision")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    Some(CatalogueBinding {
        fingerprint: fp,
        source: src,
        revision: rev,
    })
}

/// Non-secret SHA-256 fingerprint binding a Codex catalogue to its credentials.
#[must_use]
pub fn catalogue_credential_fingerprint(
    cli: bool,
    token: &str,
    account_id: Option<&str>,
) -> String {
    let encoded = json!([cli, token, account_id]).to_string();
    hex(&sha256(encoded.as_bytes()))
}

/// Computes the fingerprint of a Codex CLI `~/.codex/auth.json` file.
///
/// # Errors
///
/// Returns an error if `raw` is `Some` and not valid JSON.
pub fn cli_catalogue_fingerprint(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let val: Value =
        serde_json::from_str(raw).map_err(|_| "invalid Codex login file".to_owned())?;
    let Some(tokens) = val.get("tokens").and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(access) = tokens.get("access_token").and_then(Value::as_str) else {
        return Ok(None);
    };
    let account_id = tokens.get("account_id").and_then(Value::as_str);
    Ok(Some(catalogue_credential_fingerprint(
        true, access, account_id,
    )))
}

/// Why a Codex provider's saved login gave no fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FingerprintError {
    /// Its file could not be read.
    Unreadable(UnreadableCatalogueError),
    /// Its file was read and is no login this release understands.
    Invalid(String),
}

impl fmt::Display for FingerprintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(error) => error.fmt(f),
            Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl From<UnreadableCatalogueError> for FingerprintError {
    fn from(error: UnreadableCatalogueError) -> Self {
        Self::Unreadable(error)
    }
}

/// Computes the saved login binding for a Codex provider through `reader`.
///
/// # Errors
///
/// Returns [`UnreadableCatalogueError`] on storage read faults or a parse error string if invalid.
pub fn saved_catalogue_fingerprint(
    provider: &Value,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home: &str,
    reader: &TolerantReader,
) -> Result<Option<String>, FingerprintError> {
    let login = provider
        .get("codex")
        .and_then(|c| c.get("login"))
        .and_then(Value::as_str);
    if login == Some("chatgpt-sign-in") {
        let raw = reader.read(Path::new(&paths.chatgpt_sign_in_file))?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let siwc = parse_siwc_file(&raw, &paths.chatgpt_sign_in_file)
            .map_err(FingerprintError::Invalid)?;
        return Ok(siwc
            .grant
            .map(|g| catalogue_credential_fingerprint(false, &g.access_token, None)));
    }
    let codex_home = env
        .get("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map_or_else(|| PathBuf::from(home).join(".codex"), PathBuf::from);
    let auth_path = codex_home.join("auth.json");
    let raw = reader.read(&auth_path)?;
    cli_catalogue_fingerprint(raw.as_deref()).map_err(FingerprintError::Invalid)
}

/// Writes `<name>.status.json` within `owner`.
///
/// # Errors
///
/// Propagates filesystem write errors.
pub fn write_catalogue_status(
    fs: &dyn DoorFs,
    paths: &LayoutPaths,
    owner: &CatalogueOwner,
    name: &str,
    status: CatalogueRunStatus,
    fingerprint: Option<&str>,
    recorded_at: Option<f64>,
) -> io::Result<()> {
    let file = catalogue_status_file(paths, owner, name);
    if let Some(parent) = file.parent() {
        fs.mkdirp(parent)?;
    }
    let mut obj = Map::new();
    obj.insert(
        "status".to_owned(),
        Value::String(status.as_str().to_owned()),
    );
    if let Some(fp) = fingerprint {
        obj.insert("fingerprint".to_owned(), Value::String(fp.to_owned()));
    }
    if let Some(at) = recorded_at
        && let Some(num) = serde_json::Number::from_f64(at)
    {
        obj.insert("recordedAt".to_owned(), Value::Number(num));
    }
    fs.write_file_private(&file, &Value::Object(obj).to_string())
}

/// Reads `<name>.status.json`, returning `None` if absent, unreadable, or wrong shape.
#[must_use]
pub fn read_catalogue_status(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    owner: &CatalogueOwner,
    name: &str,
) -> Option<CatalogueStatusRecord> {
    let stored = StoredCatalogue::new(paths.clone(), TolerantReader::new(fs, OnUnreadable::Skip));
    let raw = stored.status_text(owner, name).ok().flatten()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "status" | "fingerprint" | "recordedAt"))
    {
        return None;
    }
    let status = CatalogueRunStatus::parse(obj.get("status")?.as_str()?)?;
    let fingerprint = match obj.get("fingerprint") {
        None => None,
        Some(v) => Some(v.as_str().filter(|s| !s.is_empty())?.to_owned()),
    };
    let recorded_at = match obj.get("recordedAt") {
        None => None,
        Some(v) => Some(v.as_f64().filter(|n| n.is_finite())?),
    };
    Some(CatalogueStatusRecord {
        status,
        fingerprint,
        recorded_at,
    })
}

/// Records or clears `failures/<name>.json` within `owner`.
///
/// # Errors
///
/// Propagates filesystem write errors.
pub fn write_catalogue_failure_reason(
    fs: &dyn DoorFs,
    paths: &LayoutPaths,
    owner: &CatalogueOwner,
    name: &str,
    reason: Option<&str>,
    failure: &CatalogueFailureMeta,
) -> io::Result<()> {
    let file = catalogue_failure_file(paths, owner, name);
    let Some(reason) = reason else {
        return fs.remove_recursive(&file);
    };
    if let Some(parent) = file.parent() {
        fs.mkdirp(parent)?;
    }
    let clipped: String = reason
        .chars()
        .take(CATALOGUE_FAILURE_REASON_MAX_CHARS)
        .collect();
    let mut obj = Map::new();
    obj.insert("reason".to_owned(), Value::String(clipped));
    if failure.redirected {
        obj.insert("redirected".to_owned(), Value::Bool(true));
    }
    if let Some(ref settings) = failure.settings {
        obj.insert("settings".to_owned(), Value::String(settings.clone()));
    }
    fs.write_file_private(&file, &Value::Object(obj).to_string())
}

/// Reads `failures/<name>.json`, returning `None` if absent, unreadable, or malformed.
#[must_use]
pub fn read_catalogue_failure(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    owner: &CatalogueOwner,
    name: &str,
) -> Option<CatalogueFailureRecord> {
    let stored = StoredCatalogue::new(paths.clone(), TolerantReader::new(fs, OnUnreadable::Skip));
    let raw = stored.failure_text(owner, name).ok().flatten()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "reason" | "redirected" | "settings"))
    {
        return None;
    }
    let reason = obj.get("reason")?.as_str()?;
    if reason.chars().count() > CATALOGUE_FAILURE_REASON_MAX_CHARS {
        return None;
    }
    let redirected = match obj.get("redirected") {
        None => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return None,
    };
    let settings = match obj.get("settings") {
        None => None,
        Some(v) => Some(v.as_str()?.to_owned()),
    };
    Some(CatalogueFailureRecord {
        reason: reason.to_owned(),
        redirected,
        settings,
    })
}

/// Providers whose current frontdoor generation failed a catalogue refresh on an unfollowed redirect
/// under the exact `settings` fingerprint in `settings_of`.
#[must_use]
pub fn providers_with_redirected_catalogue(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    settings_of: &BTreeMap<String, Option<String>>,
) -> BTreeMap<String, String> {
    let state = read_front_door_state(fs.as_ref(), Path::new(&paths.frontdoor_state_file), false)
        .ok()
        .flatten();
    let Some(supervisor_pid) = state.and_then(|s| s.supervisor_pid) else {
        return BTreeMap::new();
    };
    let Some(rec) = read_front_door_codex_record(
        fs.as_ref(),
        Path::new(&paths.frontdoor_dir),
        supervisor_pid,
        false,
    )
    .ok()
    .flatten() else {
        return BTreeMap::new();
    };
    let owner = CatalogueOwner {
        pid: supervisor_pid,
        generation: rec.generation,
    };
    let mut found = BTreeMap::new();
    for (name, settings) in settings_of {
        let Some(settings) = settings else {
            continue;
        };
        let Some(st) = read_catalogue_status(Arc::clone(&fs), paths, &owner, name) else {
            continue;
        };
        if st.status != CatalogueRunStatus::Failed {
            continue;
        }
        if let Some(failure) = read_catalogue_failure(Arc::clone(&fs), paths, &owner, name)
            && failure.redirected
            && failure.settings.as_deref() == Some(settings.as_str())
        {
            found.insert(name.clone(), failure.reason);
        }
    }
    found
}

/// Callback publishing status updates from `CatalogueKeeper`.
pub type PublishStatusFn = Arc<
    dyn Fn(
            &str,
            CatalogueRunStatus,
            Option<&str>,
            Option<&str>,
            &CatalogueFailureMeta,
        ) -> io::Result<()>
        + Send
        + Sync,
>;

/// Builds the frontdoor's status/failure writer callback (`catalogueStatusPublisher`).
#[must_use]
pub fn catalogue_status_publisher(
    fs: Arc<dyn DoorFs>,
    paths: LayoutPaths,
    owner: CatalogueOwner,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
) -> PublishStatusFn {
    Arc::new(move |name, status, fingerprint, reason, failure| {
        write_catalogue_status(
            fs.as_ref(),
            &paths,
            &owner,
            name,
            status,
            fingerprint,
            Some(now_ms()),
        )?;
        let is_failed = status == CatalogueRunStatus::Failed;
        let empty = CatalogueFailureMeta::default();
        write_catalogue_failure_reason(
            fs.as_ref(),
            &paths,
            &owner,
            name,
            if is_failed { reason } else { None },
            if is_failed { failure } else { &empty },
        )
    })
}

/// Response returned by one candidate catalogue fetch probe.
#[derive(Clone, Debug)]
pub struct CatalogueFetchResponse {
    pub status: u16,
    pub body: Value,
    pub located: Option<bool>,
}

/// Async transport seam for [`fetch_catalogue`] and [`refresh_provider_catalogue`].
pub trait CatalogueFetch: Send + Sync {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        headers: BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<CatalogueFetchResponse, String>> + Send + 'a>>;
}

/// Production [`CatalogueFetch`] backed by [`UpstreamFetch`] with `CATALOGUE_BODY_LIMIT_BYTES` cap.
#[derive(Clone)]
pub struct UpstreamCatalogueFetch(pub Arc<dyn UpstreamFetch>);

impl fmt::Debug for UpstreamCatalogueFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamCatalogueFetch")
            .finish_non_exhaustive()
    }
}

async fn read_body_capped(
    mut body: crate::codex::UpstreamResponse,
    limit_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(frame_res) = body.body.frame().await {
        let frame = frame_res.map_err(|e| format!("response body error: {e}"))?;
        if let Some(chunk) = frame.data_ref() {
            if out.len().saturating_add(chunk.len()) > limit_bytes {
                return Err(format!(
                    "catalogue response exceeded {limit_bytes} byte limit"
                ));
            }
            out.extend_from_slice(chunk);
        }
    }
    Ok(out)
}

impl CatalogueFetch for UpstreamCatalogueFetch {
    fn get_json<'a>(
        &'a self,
        url: &'a str,
        headers: BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<CatalogueFetchResponse, String>> + Send + 'a>> {
        let owned_url = url.to_owned();
        Box::pin(async move {
            let resp = self
                .0
                .fetch(
                    &owned_url,
                    UpstreamRequest {
                        method: Method::GET,
                        headers,
                        body: None,
                        timeout_ms: Some(timeout_ms),
                        abort: None,
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            let status = resp.status;
            let located = Some(resp.headers.contains_key("location"));
            let raw = read_body_capped(resp, CATALOGUE_BODY_LIMIT_BYTES).await?;
            let body = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            Ok(CatalogueFetchResponse {
                status,
                body,
                located,
            })
        })
    }
}

/// Probes candidate catalogue URLs in order until one yields at least one model.
///
/// # Errors
///
/// Returns [`CatalogueFetchError`] summarizing every candidate URL outcome when none succeeds.
pub async fn fetch_catalogue(
    base_url: &str,
    configured_url: Option<&str>,
    target: agent_shim_core::credentials::CredentialTarget,
    token: &str,
    fetch: &dyn CatalogueFetch,
    now_ms: &(dyn Fn() -> f64 + Sync),
) -> Result<CatalogueCache, CatalogueFetchError> {
    let hdr_pairs = catalogue_headers(target, token);
    let headers: BTreeMap<String, String> = hdr_pairs.into_iter().collect();
    let urls = catalogue_urls(base_url, configured_url);
    let mut attempts: Vec<(String, CandidateFetchAttempt)> = Vec::with_capacity(urls.len());
    for url in urls {
        let outcome = match fetch
            .get_json(&url, headers.clone(), CATALOGUE_REQUEST_TIMEOUT_MS)
            .await
        {
            Ok(res) => CandidateFetchAttempt::Response {
                status: res.status,
                body: res.body,
                located: res.located,
            },
            Err(err) => CandidateFetchAttempt::Error(err),
        };
        if let CandidateFetchAttempt::Response {
            status: st @ 200..=299,
            ref body,
            ..
        } = outcome
        {
            let _ = st;
            if !parse_catalogue_body(body).is_empty() {
                attempts.push((url, outcome));
                let refs: Vec<(&str, CandidateFetchAttempt)> = attempts
                    .iter()
                    .map(|(u, a)| (u.as_str(), a.clone()))
                    .collect();
                return evaluate_catalogue_responses(&refs, now_ms());
            }
        }
        attempts.push((url, outcome));
    }
    let refs: Vec<(&str, CandidateFetchAttempt)> = attempts
        .iter()
        .map(|(u, a)| (u.as_str(), a.clone()))
        .collect();
    evaluate_catalogue_responses(&refs, now_ms())
}

/// Dependencies for [`refresh_provider_catalogue`].
pub struct RefreshCatalogueDeps {
    pub paths: LayoutPaths,
    pub fs: Arc<dyn DoorFs>,
    pub owner: Option<CatalogueOwner>,
    pub fetch: Arc<dyn CatalogueFetch>,
    pub cred_port: Arc<dyn AsyncCredentialPort>,
    pub resolver: Arc<SharedCredentialResolver>,
    pub env: BTreeMap<String, String>,
    pub codex_auth: Option<Arc<dyn CodexAuthStore>>,
    pub codex_version: Option<String>,
    pub now_ms: NowMsFn,
    pub write_binding: Option<WriteBindingFn>,
}

/// Fetches `name`'s catalogue with its own credential and stores cache + digest atomically.
///
/// # Errors
///
/// Returns [`CatalogueFetchError`] when missing, unconfigured, unauthorized, or fetch fails.
pub async fn refresh_provider_catalogue(
    name: &str,
    deps: &RefreshCatalogueDeps,
) -> Result<CatalogueCache, CatalogueFetchError> {
    let cfg_fs = DoorConfigFs(Arc::clone(&deps.fs));
    let provider = read_provider(&cfg_fs, &deps.paths, name, &|u| parse_url(u))
        .map_err(|e| CatalogueFetchError {
            message: e.to_string(),
            redirected: false,
            unauthorised: false,
        })?
        .ok_or_else(|| CatalogueFetchError {
            message: format!("no provider named \"{name}\""),
            redirected: false,
            unauthorised: false,
        })?;
    let kind = provider.get("kind").and_then(Value::as_str);
    if kind == Some("codex")
        && let Some(ref codex_auth) = deps.codex_auth
    {
        let mut credential = codex_auth
            .current()
            .await
            .map_err(|e| CatalogueFetchError {
                message: e.to_string(),
                redirected: false,
                unauthorised: false,
            })?;
        let login = provider
            .get("codex")
            .and_then(|c| c.get("login"))
            .and_then(Value::as_str);
        let cli = login != Some("chatgpt-sign-in");
        let url = if cli {
            let version = deps
                .codex_version
                .as_deref()
                .ok_or_else(|| CatalogueFetchError {
                    message: "Codex CLI version is unavailable".to_owned(),
                    redirected: false,
                    unauthorised: false,
                })?;
            format!(
                "https://chatgpt.com/backend-api/codex/models?client_version={}",
                encode_uri_component(version)
            )
        } else {
            "https://api.openai.com/v1/models".to_owned()
        };
        let make_headers = |cred: &CodexCredentials| -> BTreeMap<String, String> {
            let mut h = BTreeMap::new();
            h.insert(
                "authorization".to_owned(),
                format!("Bearer {}", cred.access_token),
            );
            if cli {
                if let Some(ref acct) = cred.account_id {
                    h.insert("chatgpt-account-id".to_owned(), acct.clone());
                }
                h.insert("originator".to_owned(), "codex_cli_rs".to_owned());
            }
            h
        };
        let mut response = deps
            .fetch
            .get_json(
                &url,
                make_headers(&credential),
                CATALOGUE_REFRESH_TIMEOUT_MS,
            )
            .await
            .map_err(|e| CatalogueFetchError {
                message: e,
                redirected: false,
                unauthorised: false,
            })?;
        if response.status == HTTP_UNAUTHORIZED {
            credential = codex_auth
                .refresh(&credential.access_token)
                .await
                .map_err(|e| CatalogueFetchError {
                    message: e.to_string(),
                    redirected: false,
                    unauthorised: true,
                })?;
            response = deps
                .fetch
                .get_json(
                    &url,
                    make_headers(&credential),
                    CATALOGUE_REFRESH_TIMEOUT_MS,
                )
                .await
                .map_err(|e| CatalogueFetchError {
                    message: e,
                    redirected: false,
                    unauthorised: false,
                })?;
        }
        if response.status < HTTP_OK || response.status >= HTTP_REDIRECTION_START {
            return Err(CatalogueFetchError {
                message: format!("Codex model catalogue returned HTTP {}", response.status),
                redirected: false,
                unauthorised: matches!(response.status, HTTP_UNAUTHORIZED | HTTP_FORBIDDEN),
            });
        }
        if !response.body.get("models").is_some_and(Value::is_array) {
            return Err(CatalogueFetchError {
                message: "invalid Codex model catalogue: models must be an array".to_owned(),
                redirected: false,
                unauthorised: false,
            });
        }
        let fp = catalogue_credential_fingerprint(
            cli,
            &credential.access_token,
            credential.account_id.as_deref(),
        );
        let current = codex_auth
            .current()
            .await
            .map_err(|e| CatalogueFetchError {
                message: e.to_string(),
                redirected: false,
                unauthorised: false,
            })?;
        let current_fp = catalogue_credential_fingerprint(
            cli,
            &current.access_token,
            current.account_id.as_deref(),
        );
        if current_fp != fp {
            return Err(CatalogueFetchError {
                message: "Codex account changed during catalogue refresh".to_owned(),
                redirected: false,
                unauthorised: false,
            });
        }
        let cache = CatalogueCache {
            fetched_at: (deps.now_ms)(),
            url,
            models: parse_catalogue_body(&response.body),
            credential_fingerprint: Some(fp.clone()),
            supervisor_pid: deps.owner.as_ref().map(|o| o.pid),
        };
        if let Some(ref write_b) = deps.write_binding {
            write_b(name, &fp).map_err(|e| CatalogueFetchError {
                message: e.to_string(),
                redirected: false,
                unauthorised: false,
            })?;
        }
        let sup = deps.owner.as_ref().map(|o| (o.pid, o.generation.as_str()));
        let cache_file = catalogue_cache_path(&deps.paths.catalogue_dir, name, sup);
        deps.fs
            .write_file_private(&PathBuf::from(cache_file), &cache.to_json().to_string())
            .map_err(|e| CatalogueFetchError {
                message: e.to_string(),
                redirected: false,
                unauthorised: false,
            })?;
        return Ok(cache);
    }

    let catalogue_val = provider.get("catalogue");
    let Some(base_url) = provider.get("baseUrl").and_then(Value::as_str) else {
        return Err(CatalogueFetchError {
            message: format!(
                "provider \"{name}\" has no catalogue configured: set one with `agent-shim provider set {name} --catalogue-tier <tier>`"
            ),
            redirected: false,
            unauthorised: false,
        });
    };
    if !matches!(kind, None | Some("http")) || catalogue_val.is_none_or(Value::is_null) {
        return Err(CatalogueFetchError {
            message: format!(
                "provider \"{name}\" has no catalogue configured: set one with `agent-shim provider set {name} --catalogue-tier <tier>`"
            ),
            redirected: false,
            unauthorised: false,
        });
    }
    let configured_url = catalogue_val
        .and_then(|c| c.get("url"))
        .and_then(Value::as_str);
    let raw_cred = provider
        .get("credential")
        .ok_or_else(|| CatalogueFetchError {
            message: format!("provider \"{name}\" has no credential block"),
            redirected: false,
            unauthorised: false,
        })?;
    let cred_block = parse_credential_block(raw_cred).ok_or_else(|| CatalogueFetchError {
        message: format!("provider \"{name}\" has an invalid credential block"),
        redirected: false,
        unauthorised: false,
    })?;
    let resolution = deps
        .resolver
        .resolve(
            raw_cred,
            cred_block,
            deps.env.clone(),
            Arc::clone(&deps.cred_port),
            format!("provider {name}"),
        )
        .await;
    let resolved = match resolution {
        CredentialResolution::Resolved(c) => c,
        CredentialResolution::Unavailable { message, .. } => {
            return Err(CatalogueFetchError {
                message,
                redirected: false,
                unauthorised: true,
            });
        }
    };
    let cache = fetch_catalogue(
        base_url,
        configured_url,
        resolved.target,
        &resolved.token,
        deps.fetch.as_ref(),
        deps.now_ms.as_ref(),
    )
    .await?;

    // Digest goes away first and comes back last so an interrupted write never mismatches.
    let settings_file = catalogue_settings_path(&deps.paths.catalogue_dir, name);
    let settings_path = PathBuf::from(&settings_file);
    deps.fs
        .remove_recursive(&settings_path)
        .map_err(|e| CatalogueFetchError {
            message: e.to_string(),
            redirected: false,
            unauthorised: false,
        })?;
    let cache_file = catalogue_cache_path(&deps.paths.catalogue_dir, name, None);
    deps.fs
        .write_file_private(&PathBuf::from(cache_file), &cache.to_json().to_string())
        .map_err(|e| CatalogueFetchError {
            message: e.to_string(),
            redirected: false,
            unauthorised: false,
        })?;
    let fp = catalogue_settings_fingerprint(&provider);
    deps.fs
        .write_file_private(
            &settings_path,
            &catalogue_settings_text(&fp, cache.fetched_at),
        )
        .map_err(|e| CatalogueFetchError {
            message: e.to_string(),
            redirected: false,
            unauthorised: false,
        })?;
    Ok(cache)
}

#[derive(Clone, Debug)]
struct RecordedFailure {
    at_ms: f64,
    fingerprint: Option<String>,
    settings: Option<String>,
    reason: String,
    redirected: bool,
}

/// Failure payload returned by `CatalogueKeeperDeps::refresh`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshError {
    pub message: String,
    pub redirected: bool,
}

impl From<CatalogueFetchError> for RefreshError {
    fn from(value: CatalogueFetchError) -> Self {
        Self {
            message: value.message,
            redirected: value.redirected,
        }
    }
}

/// External ports injected into [`CatalogueKeeper`].
pub struct CatalogueKeeperDeps {
    pub supervisor_pid: u32,
    pub providers: CatalogueProvidersFn,
    pub read_cache: CatalogueCacheReadFn,
    pub read_settings: CatalogueSettingsReadFn,
    pub refresh: CatalogueRefreshFn,
    pub credential_fingerprint: Option<CredentialFingerprintFn>,
    pub now_ms: NowMsFn,
    pub log: KeeperLogFn,
    pub publish_status: Option<PublishStatusFn>,
}

struct CatalogueKeeperState {
    running: BTreeSet<String>,
    credential_failures: BTreeSet<String>,
    unreadable: BTreeSet<String>,
    failed_at: BTreeMap<String, RecordedFailure>,
}

/// Periodically refreshes missing, stale, or mismatched provider catalogues without overlapping refreshes per provider.
pub struct CatalogueKeeper {
    deps: Arc<CatalogueKeeperDeps>,
    state: Arc<Mutex<CatalogueKeeperState>>,
}

impl fmt::Debug for CatalogueKeeper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatalogueKeeper").finish_non_exhaustive()
    }
}

fn is_catalogued_provider(provider: &Value) -> bool {
    let kind = provider.get("kind").and_then(Value::as_str);
    kind == Some("codex")
        || (matches!(kind, None | Some("http"))
            && provider.get("catalogue").is_some_and(|v| !v.is_null()))
}

impl CatalogueKeeper {
    #[must_use]
    pub fn new(deps: CatalogueKeeperDeps) -> Self {
        Self {
            deps: Arc::new(deps),
            state: Arc::new(Mutex::new(CatalogueKeeperState {
                running: BTreeSet::new(),
                credential_failures: BTreeSet::new(),
                unreadable: BTreeSet::new(),
                failed_at: BTreeMap::new(),
            })),
        }
    }

    /// Current refresh status for `name`, if known in memory.
    #[must_use]
    pub fn status(&self, name: &str) -> Option<CatalogueRunStatus> {
        let Ok(st) = self.state.lock() else {
            return None;
        };
        if st.running.contains(name) {
            Some(CatalogueRunStatus::Running)
        } else if st.failed_at.contains_key(name)
            || st.credential_failures.contains(name)
            || st.unreadable.contains(name)
        {
            Some(CatalogueRunStatus::Failed)
        } else {
            None
        }
    }

    fn publish(
        deps: &CatalogueKeeperDeps,
        name: &str,
        status: CatalogueRunStatus,
        fingerprint: Option<&str>,
        reason: Option<&str>,
        failure: &CatalogueFailureMeta,
    ) {
        if let Some(ref pub_fn) = deps.publish_status
            && let Err(err) = pub_fn(name, status, fingerprint, reason, failure)
        {
            let msg = format!(
                "catalogue status of provider {} could not be written ({})",
                quoted_for_log(name),
                catalogue_read_fault(&err)
            );
            (deps.log)(&msg);
        }
    }

    /// Evaluates every opted-in provider and spawns background refreshes for those that are due.
    /// Returns spawned task handles so callers or tests can optionally await completion.
    pub fn tick(&self) -> Vec<JoinHandle<()>> {
        let mut handles = Vec::new();
        let now = (self.deps.now_ms)();
        let providers = match (self.deps.providers)() {
            Ok(list) => list,
            Err(err) => {
                (self.deps.log)(&format!(
                    "catalogue keeper could not list the providers ({err})"
                ));
                return handles;
            }
        };

        for (name, provider) in providers
            .into_iter()
            .filter(|(_, p)| is_catalogued_provider(p))
        {
            let kind = provider.get("kind").and_then(Value::as_str);
            if kind == Some("codex") && self.deps.credential_fingerprint.is_none() {
                (self.deps.log)("Codex catalogue needs an account fingerprint reader");
                continue;
            }
            let cache_raw = match (self.deps.read_cache)(&name, &provider) {
                Ok(raw) => raw,
                Err(fault) => {
                    if let Ok(mut st) = self.state.lock() {
                        st.unreadable.insert(name.clone());
                    }
                    let msg = format!("stored catalogue cannot be read ({fault})");
                    Self::publish(
                        &self.deps,
                        &name,
                        CatalogueRunStatus::Failed,
                        None,
                        Some(&msg),
                        &CatalogueFailureMeta::default(),
                    );
                    (self.deps.log)(&format!(
                        "catalogue files of provider {name} cannot be read ({fault})"
                    ));
                    continue;
                }
            };
            let cache = parse_catalogue_cache(cache_raw.as_deref());
            let is_http = matches!(kind, None | Some("http"));
            let digest_matches = match cache.as_ref() {
                None => true,
                Some(c) if is_http => match (self.deps.read_settings)(&name) {
                    Ok(raw) => catalogue_matches_settings(
                        parse_catalogue_settings(raw.as_deref()).as_ref(),
                        c.fetched_at,
                        &provider,
                    ),
                    Err(fault) => {
                        if let Ok(mut st) = self.state.lock() {
                            st.unreadable.insert(name.clone());
                        }
                        let msg = format!("stored catalogue cannot be read ({fault})");
                        Self::publish(
                            &self.deps,
                            &name,
                            CatalogueRunStatus::Failed,
                            None,
                            Some(&msg),
                            &CatalogueFailureMeta::default(),
                        );
                        (self.deps.log)(&format!(
                            "catalogue files of provider {name} cannot be read ({fault})"
                        ));
                        continue;
                    }
                },
                Some(_) => true,
            };

            let settings = is_http.then(|| catalogue_settings_fingerprint(&provider));
            let current = if let Some(ref fp_fn) = self.deps.credential_fingerprint {
                match fp_fn(&provider) {
                    Ok(fp) => fp,
                    Err(err) => {
                        if let Ok(mut st) = self.state.lock() {
                            st.credential_failures.insert(name.clone());
                        }
                        Self::publish(
                            &self.deps,
                            &name,
                            CatalogueRunStatus::Failed,
                            None,
                            None,
                            &CatalogueFailureMeta::default(),
                        );
                        (self.deps.log)(&format!(
                            "catalogue credential for provider {name} failed: {err}"
                        ));
                        continue;
                    }
                }
            } else {
                None
            };

            let (should_start, publish_recovery) = {
                let Ok(mut st) = self.state.lock() else {
                    continue;
                };
                let was_unreadable = st.unreadable.remove(&name);
                st.credential_failures.remove(&name);

                let mut held = false;
                let mut recorded_copy = st.failed_at.get(&name).cloned();
                if let Some(ref mut rec) = recorded_copy {
                    let (is_held, since) = hold_from(rec.at_ms, now, CATALOGUE_RETRY_MS);
                    held = is_held;
                    if (since - rec.at_ms).abs() > f64::EPSILON {
                        rec.at_ms = since;
                        if let Some(entry) = st.failed_at.get_mut(&name) {
                            entry.at_ms = since;
                        }
                    }
                }

                let changed = kind == Some("codex")
                    && self.deps.credential_fingerprint.is_some()
                    && (current.is_none()
                        || cache
                            .as_ref()
                            .and_then(|c| c.credential_fingerprint.as_ref())
                            != current.as_ref()
                        || cache.as_ref().and_then(|c| c.supervisor_pid)
                            != Some(self.deps.supervisor_pid));
                let stale = cache.as_ref().is_none_or(|c| {
                    agent_shim_core::launcher_core::catalogue::is_catalogue_stale(c, now)
                });
                let usable = cache.is_some() && digest_matches && !stale && !changed;
                let needs_refresh = cache.is_none() || stale || changed || !digest_matches;
                let suppressed = recorded_copy.as_ref().is_some_and(|rec| {
                    rec.fingerprint == current && rec.settings == settings && held
                });
                let due = needs_refresh && !suppressed;
                if !due || st.running.contains(&name) {
                    let recovery = if st.running.contains(&name) {
                        None
                    } else if usable && (was_unreadable || recorded_copy.is_some()) {
                        st.failed_at.remove(&name);
                        Some((
                            CatalogueRunStatus::Ready,
                            current.clone(),
                            None,
                            CatalogueFailureMeta::default(),
                        ))
                    } else if was_unreadable && let Some(rec) = recorded_copy {
                        Some((
                            CatalogueRunStatus::Failed,
                            rec.fingerprint,
                            Some(rec.reason),
                            CatalogueFailureMeta {
                                redirected: rec.redirected,
                                settings: rec.settings,
                            },
                        ))
                    } else {
                        None
                    };
                    (false, recovery)
                } else {
                    st.running.insert(name.clone());
                    (true, None)
                }
            };

            if let Some((status, fp, reason, meta)) = publish_recovery {
                Self::publish(
                    &self.deps,
                    &name,
                    status,
                    fp.as_deref(),
                    reason.as_deref(),
                    &meta,
                );
                continue;
            }
            if !should_start {
                continue;
            }

            Self::publish(
                &self.deps,
                &name,
                CatalogueRunStatus::Running,
                current.as_deref(),
                None,
                &CatalogueFailureMeta::default(),
            );

            let deps = Arc::clone(&self.deps);
            let state = Arc::clone(&self.state);
            let name_owned = name.clone();
            let current_owned = current.clone();
            let settings_owned = settings.clone();
            let fut = async move {
                let res = (deps.refresh)(name_owned.clone()).await;
                match res {
                    Ok(()) => {
                        if let Ok(mut st) = state.lock() {
                            st.failed_at.remove(&name_owned);
                            st.running.remove(&name_owned);
                        }
                        Self::publish(
                            &deps,
                            &name_owned,
                            CatalogueRunStatus::Ready,
                            None,
                            None,
                            &CatalogueFailureMeta::default(),
                        );
                    }
                    Err(err) => {
                        let at_ms = (deps.now_ms)();
                        let meta = CatalogueFailureMeta {
                            redirected: err.redirected,
                            settings: settings_owned.clone(),
                        };
                        if let Ok(mut st) = state.lock() {
                            st.failed_at.insert(
                                name_owned.clone(),
                                RecordedFailure {
                                    at_ms,
                                    fingerprint: current_owned.clone(),
                                    settings: settings_owned,
                                    reason: err.message.clone(),
                                    redirected: err.redirected,
                                },
                            );
                            st.running.remove(&name_owned);
                        }
                        Self::publish(
                            &deps,
                            &name_owned,
                            CatalogueRunStatus::Failed,
                            current_owned.as_deref(),
                            Some(&err.message),
                            &meta,
                        );
                        (deps.log)(&format!(
                            "catalogue refresh for provider {name_owned} failed: {}",
                            err.message
                        ));
                    }
                }
            };
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handles.push(handle.spawn(fut));
            } else {
                if let Ok(mut st) = self.state.lock() {
                    st.running.remove(&name);
                }
                (self.deps.log)(&format!(
                    "catalogue refresh for provider {name} skipped: no tokio runtime"
                ));
            }
        }
        handles
    }

    /// Runs [`CatalogueKeeper::tick`] and awaits all spawned refresh tasks (deterministic for tests).
    pub async fn tick_and_wait(&self) {
        let handles = self.tick();
        for h in handles {
            let _ = h.await;
        }
    }
}

/// Builds stored-catalogue/login reader closures for the door's `CatalogueKeeper`.
pub type KeeperCacheReader =
    Arc<dyn Fn(&str, &Value) -> Result<Option<String>, String> + Send + Sync>;
pub type KeeperSettingsReader = Arc<dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync>;
pub type KeeperFingerprintReader =
    Arc<dyn Fn(&Value) -> Result<Option<String>, String> + Send + Sync>;

#[must_use]
pub fn keeper_catalogue_readers(
    fs: Arc<dyn DoorFs>,
    paths: LayoutPaths,
    owner: CatalogueOwner,
    env: BTreeMap<String, String>,
    home: String,
) -> (
    KeeperCacheReader,
    KeeperSettingsReader,
    KeeperFingerprintReader,
) {
    let reader = TolerantReader::new(fs, OnUnreadable::RaiseAll);
    let stored = Arc::new(StoredCatalogue::new(paths.clone(), reader.clone()));
    let s1 = Arc::clone(&stored);
    let read_cache: KeeperCacheReader = Arc::new(move |name, provider| {
        let is_codex = provider.get("kind").and_then(Value::as_str) == Some("codex");
        s1.cache_text(name, is_codex.then_some(&owner))
            .map_err(|e| e.fault)
    });
    let s2 = Arc::clone(&stored);
    let read_settings: KeeperSettingsReader =
        Arc::new(move |name| s2.digest_text(name).map_err(|e| e.fault));
    let cred_fp: KeeperFingerprintReader = Arc::new(move |provider| {
        if provider.get("kind").and_then(Value::as_str) != Some("codex") {
            return Ok(None);
        }
        saved_catalogue_fingerprint(provider, &paths, &env, &home, &reader)
            .map_err(|error| error.to_string())
    });
    (read_cache, read_settings, cred_fp)
}

// ===========================================================================
// 2. Provider quota adapters & refresher
// ===========================================================================

/// Returned when a provider's usage endpoint refuses or returns unexpected JSON. Never contains the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderQuotaError {
    pub source: String,
    pub detail: String,
}

impl ProviderQuotaError {
    #[must_use]
    pub fn new(source: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            detail: detail.into(),
        }
    }
}

impl fmt::Display for ProviderQuotaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} usage endpoint: {}", self.source, self.detail)
    }
}

impl std::error::Error for ProviderQuotaError {}

/// Response returned by [`QuotaHttpGet`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaHttpResponse {
    pub status: u16,
    pub text: String,
}

/// Network seam for provider quota adapters.
pub trait QuotaHttpGet: Send + Sync {
    fn request<'a>(
        &'a self,
        url: &'a str,
        headers: BTreeMap<String, String>,
        timeout: Duration,
        method: Method,
        body: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<QuotaHttpResponse, String>> + Send + 'a>>;
}

/// Production [`QuotaHttpGet`] backed by [`UpstreamFetch`].
#[derive(Clone)]
pub struct UpstreamQuotaHttp(pub Arc<dyn UpstreamFetch>);

impl fmt::Debug for UpstreamQuotaHttp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamQuotaHttp").finish_non_exhaustive()
    }
}

impl QuotaHttpGet for UpstreamQuotaHttp {
    fn request<'a>(
        &'a self,
        url: &'a str,
        headers: BTreeMap<String, String>,
        timeout: Duration,
        method: Method,
        body: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<QuotaHttpResponse, String>> + Send + 'a>> {
        let owned_url = url.to_owned();
        Box::pin(async move {
            #[allow(clippy::cast_possible_truncation)]
            let timeout_ms = timeout.as_millis().min(u128::from(u64::MAX)) as u64;
            let resp = self
                .0
                .fetch(
                    &owned_url,
                    UpstreamRequest {
                        method,
                        headers,
                        body,
                        timeout_ms: Some(timeout_ms),
                        abort: None,
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            let status = resp.status;
            let text = resp.text().await?;
            Ok(QuotaHttpResponse { status, text })
        })
    }
}

fn is_hosted_at(base_url: &str, host: &str) -> bool {
    let Some(parsed) = parse_url(base_url) else {
        return false;
    };
    if !matches!(parsed.scheme.as_str(), "http" | "https") {
        return false;
    }
    dial_target_of(base_url).is_ok_and(|(h, _)| h == host)
}

fn nonneg_f64(obj: &Map<String, Value>, key: &str, path: &str) -> Result<f64, String> {
    let Some(val) = obj.get(key) else {
        return Err(format!("{path}: Required"));
    };
    let Some(n) = val.as_f64().filter(|x| x.is_finite() && *x >= 0.0) else {
        return Err(format!("{path}: Expected non-negative number"));
    };
    Ok(n)
}

fn opt_nonneg_f64(obj: &Map<String, Value>, key: &str, path: &str) -> Result<Option<f64>, String> {
    let Some(val) = obj.get(key) else {
        return Ok(None);
    };
    let Some(n) = val.as_f64().filter(|x| x.is_finite() && *x >= 0.0) else {
        return Err(format!("{path}: Expected non-negative number"));
    };
    Ok(Some(n))
}

fn zai_window(limit: &Map<String, Value>, idx: usize) -> Result<ProviderQuotaWindow, String> {
    let prefix = format!("data.limits.{idx}");
    let kind = limit
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{prefix}.type: Expected string"))?;
    let unit = limit
        .get("unit")
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("{prefix}.unit: Expected int"))?;
    let number = limit
        .get("number")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("{prefix}.number: Expected positive int"))?;
    let percentage = nonneg_f64(limit, "percentage", &format!("{prefix}.percentage"))?;
    let next_reset_time = match limit.get("nextResetTime") {
        None => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|n| n.is_finite() && *n > 0.0)
                .ok_or_else(|| format!("{prefix}.nextResetTime: Expected positive number"))?,
        ),
    };
    let usage = opt_nonneg_f64(limit, "usage", &format!("{prefix}.usage"))?;
    let current_value = opt_nonneg_f64(limit, "currentValue", &format!("{prefix}.currentValue"))?;
    let remaining = opt_nonneg_f64(limit, "remaining", &format!("{prefix}.remaining"))?;

    let measures = match kind {
        "TOKENS_LIMIT" => "tokens".to_owned(),
        "TIME_LIMIT" => "tool-calls".to_owned(),
        other => other.to_lowercase(),
    };
    let unit_ms = match unit {
        ZAI_UNIT_HOURS => Some(SECONDS_PER_HOUR * 1_000),
        ZAI_UNIT_MONTHS => Some(DAYS_PER_MONTH * HOURS_PER_DAY * SECONDS_PER_HOUR * 1_000),
        _ => None,
    };
    let (period_ms, period) = match unit_ms {
        Some(ms) => (ms.checked_mul(number), None),
        None => (None, Some(format!("unit {unit} x {number}"))),
    };
    let resets_at = next_reset_time.map(current_iso);
    Ok(ProviderQuotaWindow {
        measures,
        period_ms,
        period,
        utilization: percentage / PERCENT,
        resets_at,
        limit: usage,
        used: current_value,
        remaining,
    })
}

async fn fetch_zai_quota(
    api_key: &str,
    http: &dyn QuotaHttpGet,
    now_ms: f64,
) -> Result<ProviderQuota, ProviderQuotaError> {
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_owned(), api_key.to_owned());
    headers.insert("accept".to_owned(), "application/json".to_owned());
    let response = http
        .request(
            ZAI_QUOTA_URL,
            headers,
            Duration::from_millis(QUOTA_REQUEST_TIMEOUT_MS),
            Method::GET,
            None,
        )
        .await
        .map_err(|e| ProviderQuotaError::new(ZAI_SOURCE, e))?;
    if response.status != HTTP_OK {
        return Err(ProviderQuotaError::new(
            ZAI_SOURCE,
            format!("answered HTTP {}", response.status),
        ));
    }
    let body: Value = serde_json::from_str(&response.text)
        .map_err(|_| ProviderQuotaError::new(ZAI_SOURCE, "answered something that is not JSON"))?;
    let obj = body.as_object().ok_or_else(|| {
        ProviderQuotaError::new(ZAI_SOURCE, "answered an unexpected shape: expected object")
    })?;
    let success = obj.get("success").and_then(Value::as_bool).ok_or_else(|| {
        ProviderQuotaError::new(
            ZAI_SOURCE,
            "answered an unexpected shape: success: Expected boolean",
        )
    })?;
    let msg = obj.get("msg").and_then(Value::as_str);
    let data = obj.get("data").and_then(Value::as_object).ok_or_else(|| {
        ProviderQuotaError::new(
            ZAI_SOURCE,
            "answered an unexpected shape: data: Expected object",
        )
    })?;
    let limits = data
        .get("limits")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderQuotaError::new(
                ZAI_SOURCE,
                "answered an unexpected shape: data.limits: Expected array",
            )
        })?;
    let mut windows = Vec::with_capacity(limits.len());
    for (idx, item) in limits.iter().enumerate() {
        let item_obj = item.as_object().ok_or_else(|| {
            ProviderQuotaError::new(
                ZAI_SOURCE,
                format!("answered an unexpected shape: data.limits.{idx}: Expected object"),
            )
        })?;
        windows.push(zai_window(item_obj, idx).map_err(|detail| {
            ProviderQuotaError::new(
                ZAI_SOURCE,
                format!("answered an unexpected shape: {detail}"),
            )
        })?);
    }
    if !success {
        let suffix = msg.map_or_else(String::new, |m| format!(": {m}"));
        return Err(ProviderQuotaError::new(
            ZAI_SOURCE,
            format!("reported failure{suffix}"),
        ));
    }
    let level = match data.get("level") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| {
                    ProviderQuotaError::new(
                        ZAI_SOURCE,
                        "answered an unexpected shape: data.level: Expected string",
                    )
                })?
                .to_owned(),
        ),
    };
    Ok(ProviderQuota {
        observed_at: current_iso(now_ms),
        source: ZAI_SOURCE.to_owned(),
        level,
        account: None,
        windows,
    })
}

fn next_utc_midnight_iso(now_ms: f64) -> String {
    let ms_per_day = (HOURS_PER_DAY * SECONDS_PER_HOUR * 1_000) as f64;
    let next_day = (now_ms / ms_per_day).floor() + 1.0;
    current_iso(next_day * ms_per_day)
}

async fn openrouter_get(
    url: &str,
    api_key: &str,
    http: &dyn QuotaHttpGet,
) -> Result<Option<Value>, ProviderQuotaError> {
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_owned(), format!("Bearer {api_key}"));
    headers.insert("accept".to_owned(), "application/json".to_owned());
    let path = extract_pathname(url);
    let response = http
        .request(
            url,
            headers,
            Duration::from_millis(QUOTA_REQUEST_TIMEOUT_MS),
            Method::GET,
            None,
        )
        .await
        .map_err(|e| ProviderQuotaError::new(OPENROUTER_SOURCE, e))?;
    if response.status == HTTP_FORBIDDEN {
        return Ok(None);
    }
    if response.status != HTTP_OK {
        return Err(ProviderQuotaError::new(
            OPENROUTER_SOURCE,
            format!("{path} answered HTTP {}", response.status),
        ));
    }
    let body: Value = serde_json::from_str(&response.text).map_err(|_| {
        ProviderQuotaError::new(
            OPENROUTER_SOURCE,
            format!("{path} answered something that is not JSON"),
        )
    })?;
    Ok(Some(body))
}

async fn fetch_openrouter_quota(
    api_key: &str,
    http: &dyn QuotaHttpGet,
    now_ms: f64,
) -> Result<ProviderQuota, ProviderQuotaError> {
    let Some(key_body) = openrouter_get(OPENROUTER_KEY_URL, api_key, http).await? else {
        return Err(ProviderQuotaError::new(
            OPENROUTER_SOURCE,
            "/api/v1/key refused the key (HTTP 403)",
        ));
    };
    let key_data = key_body
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ProviderQuotaError::new(
                OPENROUTER_SOURCE,
                "/api/v1/key answered an unexpected shape: data: Expected object",
            )
        })?;
    let limit = match key_data.get("limit") {
        Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .ok_or_else(|| {
                    ProviderQuotaError::new(
                        OPENROUTER_SOURCE,
                        "/api/v1/key answered an unexpected shape: data.limit: Expected non-negative number or null",
                    )
                })?,
        ),
        None => {
            return Err(ProviderQuotaError::new(
                OPENROUTER_SOURCE,
                "/api/v1/key answered an unexpected shape: data.limit: Required",
            ));
        }
    };
    let limit_remaining = match key_data.get("limit_remaining") {
        Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
                ProviderQuotaError::new(
                    OPENROUTER_SOURCE,
                    "/api/v1/key answered an unexpected shape: data.limit_remaining: Expected number or null",
                )
            })?,
        ),
        None => {
            return Err(ProviderQuotaError::new(
                OPENROUTER_SOURCE,
                "/api/v1/key answered an unexpected shape: data.limit_remaining: Required",
            ));
        }
    };
    let limit_reset = match key_data.get("limit_reset") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => {
            return Err(ProviderQuotaError::new(
                OPENROUTER_SOURCE,
                "/api/v1/key answered an unexpected shape: data.limit_reset: Expected string or null",
            ));
        }
    };
    let is_free_tier = match key_data.get("is_free_tier") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(ProviderQuotaError::new(
                OPENROUTER_SOURCE,
                "/api/v1/key answered an unexpected shape: data.is_free_tier: Expected boolean",
            ));
        }
    };
    let free = match key_data.get("free_model_daily_requests") {
        None => None,
        Some(v) => {
            let f_obj = v.as_object().ok_or_else(|| {
                ProviderQuotaError::new(
                    OPENROUTER_SOURCE,
                    "/api/v1/key answered an unexpected shape: free_model_daily_requests: Expected object",
                )
            })?;
            let used =
                nonneg_f64(f_obj, "used", "data.free_model_daily_requests.used").map_err(|d| {
                    ProviderQuotaError::new(
                        OPENROUTER_SOURCE,
                        format!("/api/v1/key answered an unexpected shape: {d}"),
                    )
                })?;
            let f_limit = nonneg_f64(f_obj, "limit", "data.free_model_daily_requests.limit")
                .map_err(|d| {
                    ProviderQuotaError::new(
                        OPENROUTER_SOURCE,
                        format!("/api/v1/key answered an unexpected shape: {d}"),
                    )
                })?;
            let remaining = f_obj
                .get("remaining")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
                .ok_or_else(|| {
                    ProviderQuotaError::new(
                        OPENROUTER_SOURCE,
                        "/api/v1/key answered an unexpected shape: free_model_daily_requests.remaining: Expected number",
                    )
                })?;
            Some((used, f_limit, remaining))
        }
    };

    let mut windows = Vec::new();
    if let Some(lim) = limit
        && lim > 0.0
    {
        let remaining = limit_remaining.unwrap_or(lim).max(0.0);
        let used = lim - remaining;
        windows.push(ProviderQuotaWindow {
            measures: "key-credits".to_owned(),
            period_ms: None,
            period: Some(limit_reset.unwrap_or_else(|| "no reset".to_owned())),
            utilization: used / lim,
            resets_at: None,
            limit: Some(lim),
            used: Some(used),
            remaining: Some(remaining),
        });
    }

    if let Some(credits_body) = openrouter_get(OPENROUTER_CREDITS_URL, api_key, http).await? {
        let c_data = credits_body
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                ProviderQuotaError::new(
                    OPENROUTER_SOURCE,
                    "/api/v1/credits answered an unexpected shape: data: Expected object",
                )
            })?;
        let total = nonneg_f64(c_data, "total_credits", "data.total_credits").map_err(|d| {
            ProviderQuotaError::new(
                OPENROUTER_SOURCE,
                format!("/api/v1/credits answered an unexpected shape: {d}"),
            )
        })?;
        let used = nonneg_f64(c_data, "total_usage", "data.total_usage").map_err(|d| {
            ProviderQuotaError::new(
                OPENROUTER_SOURCE,
                format!("/api/v1/credits answered an unexpected shape: {d}"),
            )
        })?;
        if total > 0.0 {
            windows.push(ProviderQuotaWindow {
                measures: "account-credits".to_owned(),
                period_ms: None,
                period: Some("prepaid".to_owned()),
                utilization: used / total,
                resets_at: None,
                limit: Some(total),
                used: Some(used),
                remaining: Some((total - used).max(0.0)),
            });
        }
    }

    if let Some((used, f_limit, remaining)) = free
        && f_limit > 0.0
    {
        windows.push(ProviderQuotaWindow {
            measures: "free-model-requests".to_owned(),
            period_ms: Some(HOURS_PER_DAY * SECONDS_PER_HOUR * 1_000),
            period: None,
            utilization: used / f_limit,
            resets_at: Some(next_utc_midnight_iso(now_ms)),
            limit: Some(f_limit),
            used: Some(used),
            remaining: Some(remaining.max(0.0)),
        });
    }

    Ok(ProviderQuota {
        observed_at: current_iso(now_ms),
        source: OPENROUTER_SOURCE.to_owned(),
        level: is_free_tier.then(|| "free".to_owned()),
        account: None,
        windows,
    })
}

fn antigravity_window_ms(bucket_id: &str) -> Option<u64> {
    let five_h = 5 * SECONDS_PER_HOUR * 1_000;
    let week = DAYS_PER_WEEK * HOURS_PER_DAY * SECONDS_PER_HOUR * 1_000;
    match bucket_id {
        "gemini-5h" | "3p-5h" => Some(five_h),
        "gemini-weekly" | "3p-weekly" | "gemini-argon-wtu-weekly" => Some(week),
        _ => None,
    }
}

async fn fetch_antigravity_quota(
    api_key: &str,
    http: &dyn QuotaHttpGet,
    now_ms: f64,
) -> Result<ProviderQuota, ProviderQuotaError> {
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_owned(), format!("Bearer {api_key}"));
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    headers.insert("user-agent".to_owned(), CCPA_USER_AGENT.to_owned());

    let summary_resp = http
        .request(
            ANTIGRAVITY_QUOTA_URL,
            headers.clone(),
            Duration::from_millis(QUOTA_REQUEST_TIMEOUT_MS),
            Method::POST,
            Some(r#"{"project":"aicode-consumers"}"#.to_owned()),
        )
        .await
        .map_err(|e| ProviderQuotaError::new(ANTIGRAVITY_SOURCE, e))?;
    if summary_resp.status != HTTP_OK {
        return Err(ProviderQuotaError::new(
            ANTIGRAVITY_SOURCE,
            format!("answered HTTP {}", summary_resp.status),
        ));
    }
    let summary_body: Value = serde_json::from_str(&summary_resp.text).map_err(|_| {
        ProviderQuotaError::new(ANTIGRAVITY_SOURCE, "answered something that is not JSON")
    })?;
    let groups = summary_body
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderQuotaError::new(
                ANTIGRAVITY_SOURCE,
                "answered an unexpected shape: groups: Expected array",
            )
        })?;
    let mut windows = Vec::new();
    for (gi, g) in groups.iter().enumerate() {
        let buckets = g.get("buckets").and_then(Value::as_array).ok_or_else(|| {
            ProviderQuotaError::new(
                ANTIGRAVITY_SOURCE,
                format!("answered an unexpected shape: groups.{gi}.buckets: Expected array"),
            )
        })?;
        for (bi, b) in buckets.iter().enumerate() {
            let b_obj = b.as_object().ok_or_else(|| {
                ProviderQuotaError::new(
                    ANTIGRAVITY_SOURCE,
                    format!(
                        "answered an unexpected shape: groups.{gi}.buckets.{bi}: Expected object"
                    ),
                )
            })?;
            let bucket_id = b_obj
                .get("bucketId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ProviderQuotaError::new(
                        ANTIGRAVITY_SOURCE,
                        format!(
                            "answered an unexpected shape: groups.{gi}.buckets.{bi}.bucketId: Expected string"
                        ),
                    )
                })?;
            let remaining_fraction = match b_obj.get("remainingFraction") {
                None => None,
                Some(v) => Some(v.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
                    ProviderQuotaError::new(
                        ANTIGRAVITY_SOURCE,
                        format!(
                            "answered an unexpected shape: groups.{gi}.buckets.{bi}.remainingFraction: Expected number"
                        ),
                    )
                })?),
            };
            let reset_time = match b_obj.get("resetTime") {
                None => None,
                Some(v) => Some(
                    v.as_str()
                        .ok_or_else(|| {
                            ProviderQuotaError::new(
                                ANTIGRAVITY_SOURCE,
                                format!(
                                    "answered an unexpected shape: groups.{gi}.buckets.{bi}.resetTime: Expected string"
                                ),
                            )
                        })?
                        .to_owned(),
                ),
            };
            windows.push(ProviderQuotaWindow {
                measures: bucket_id.to_owned(),
                period_ms: antigravity_window_ms(bucket_id),
                period: None,
                utilization: remaining_fraction.map_or(0.0, |f| (1.0 - f).max(0.0)),
                resets_at: reset_time,
                limit: None,
                used: None,
                remaining: None,
            });
        }
    }

    let mut token_headers = BTreeMap::new();
    token_headers.insert("accept".to_owned(), "application/json".to_owned());
    let token_url = format!(
        "{GOOGLE_TOKENINFO_URL}?access_token={}",
        encode_uri_component(api_key)
    );
    let mut account: Option<ProviderAccount> = None;
    if let Ok(token_resp) = http
        .request(
            &token_url,
            token_headers,
            Duration::from_millis(QUOTA_REQUEST_TIMEOUT_MS),
            Method::GET,
            None,
        )
        .await
        && token_resp.status == HTTP_OK
        && let Ok(val) = serde_json::from_str::<Value>(&token_resp.text)
    {
        let email = val.get("email").and_then(Value::as_str).map(str::to_owned);
        let sub = val.get("sub").and_then(Value::as_str).map(str::to_owned);
        if email.is_some() || sub.is_some() {
            account = Some(ProviderAccount {
                email,
                account_id: sub,
            });
        }
    }

    let mut level: Option<String> = None;
    if let Ok(user_resp) = http
        .request(
            ANTIGRAVITY_USER_URL,
            headers,
            Duration::from_millis(QUOTA_REQUEST_TIMEOUT_MS),
            Method::POST,
            Some("{}".to_owned()),
        )
        .await
        && user_resp.status == HTTP_OK
        && let Ok(val) = serde_json::from_str::<Value>(&user_resp.text)
    {
        let tier = val
            .get("paidTier")
            .or_else(|| val.get("currentTier"))
            .and_then(Value::as_object);
        level = tier
            .and_then(|t| t.get("name").or_else(|| t.get("id")))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }

    Ok(ProviderQuota {
        observed_at: current_iso(now_ms),
        source: ANTIGRAVITY_SOURCE.to_owned(),
        level,
        account,
        windows,
    })
}

/// Identifies a provider quota backend matched against its base URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderQuotaKind {
    Zai,
    OpenRouter,
    Antigravity,
}

impl ProviderQuotaKind {
    #[must_use]
    pub const fn source(self) -> &'static str {
        match self {
            Self::Zai => ZAI_SOURCE,
            Self::OpenRouter => OPENROUTER_SOURCE,
            Self::Antigravity => ANTIGRAVITY_SOURCE,
        }
    }

    /// Fetches normalized quota for this backend using `api_key`.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderQuotaError`] if the request or schema fails.
    pub async fn fetch(
        self,
        api_key: &str,
        http: &dyn QuotaHttpGet,
        now_ms: f64,
    ) -> Result<ProviderQuota, ProviderQuotaError> {
        match self {
            Self::Zai => fetch_zai_quota(api_key, http, now_ms).await,
            Self::OpenRouter => fetch_openrouter_quota(api_key, http, now_ms).await,
            Self::Antigravity => fetch_antigravity_quota(api_key, http, now_ms).await,
        }
    }
}

/// Returns the quota backend serving `base_url`, if supported (`adapterFor`).
#[must_use]
pub fn adapter_for(base_url: &str) -> Option<ProviderQuotaKind> {
    if is_hosted_at(base_url, ZAI_HOST) {
        Some(ProviderQuotaKind::Zai)
    } else if is_hosted_at(base_url, OPENROUTER_HOST) {
        Some(ProviderQuotaKind::OpenRouter)
    } else if is_hosted_at(base_url, ANTIGRAVITY_HOST) {
        Some(ProviderQuotaKind::Antigravity)
    } else {
        None
    }
}

/// Freshness duration (ms) for a stored `ProviderQuota` (`1%` of shortest known window, or infinity).
#[must_use]
pub fn quota_freshness_ms(quota: &ProviderQuota) -> f64 {
    let min_ms = quota.windows.iter().filter_map(|w| w.period_ms).min();
    #[allow(clippy::cast_precision_loss)]
    match min_ms {
        None => f64::INFINITY,
        Some(ms) => (ms as f64) / PERCENT,
    }
}

/// Provider configuration + credential fetcher resolved by `QuotaRefresher`.
pub struct QuotaProviderLookup {
    pub base_url: String,
    pub api_key: QuotaApiKeyFn,
}

impl fmt::Debug for QuotaProviderLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuotaProviderLookup")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// Outcome of one [`QuotaRefresher::refresh`] invocation.
#[derive(Clone, Debug, PartialEq)]
pub enum QuotaRefreshOutcome {
    Refreshed(ProviderQuota),
    Fresh,
    Unsupported,
    NoUsage,
    Failed(String),
}

/// Ports required by [`QuotaRefresher`].
pub struct QuotaRefresherDeps {
    pub lookup: QuotaLookupFn,
    pub http: Arc<dyn QuotaHttpGet>,
    pub read_quota: QuotaReadFn,
    pub record: QuotaRecordFn,
    pub now_ms: NowMsFn,
    pub log: KeeperLogFn,
}

/// Deduplicated, cooldown-guarded provider quota refresher.
pub struct QuotaRefresher {
    deps: Arc<QuotaRefresherDeps>,
    in_flight: Mutex<BTreeMap<String, watch::Receiver<Option<QuotaRefreshOutcome>>>>,
    failed_at: Mutex<BTreeMap<String, f64>>,
}

impl fmt::Debug for QuotaRefresher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuotaRefresher").finish_non_exhaustive()
    }
}

impl QuotaRefresher {
    #[must_use]
    pub fn new(deps: QuotaRefresherDeps) -> Self {
        Self {
            deps: Arc::new(deps),
            in_flight: Mutex::new(BTreeMap::new()),
            failed_at: Mutex::new(BTreeMap::new()),
        }
    }

    async fn fetch_now(
        &self,
        identity: &str,
        provider: &str,
        lookup: &QuotaProviderLookup,
        adapter: ProviderQuotaKind,
        key: &str,
    ) -> QuotaRefreshOutcome {
        let res: Result<QuotaRefreshOutcome, String> = async {
            let api_key = (lookup.api_key)().await?;
            let quota = adapter
                .fetch(&api_key, self.deps.http.as_ref(), (self.deps.now_ms)())
                .await
                .map_err(|e| e.to_string())?;
            let recorded = (self.deps.record)(identity, provider, quota.clone())?;
            if recorded {
                Ok(QuotaRefreshOutcome::Refreshed(quota))
            } else {
                Ok(QuotaRefreshOutcome::NoUsage)
            }
        }
        .await;
        match res {
            Ok(outcome) => {
                if let Ok(mut map) = self.failed_at.lock() {
                    map.remove(key);
                }
                outcome
            }
            Err(message) => {
                if let Ok(mut map) = self.failed_at.lock() {
                    map.insert(key.to_owned(), (self.deps.now_ms)());
                }
                (self.deps.log)(&format!(
                    "usage: quota refresh for {identity} via {provider} failed: {message}"
                ));
                QuotaRefreshOutcome::Failed(message)
            }
        }
    }

    /// Fetches updated quota unless still within freshness window (or failed within request timeout).
    pub async fn refresh(
        &self,
        identity: &str,
        provider: &str,
        force: bool,
    ) -> QuotaRefreshOutcome {
        let lookup = match (self.deps.lookup)(provider) {
            Ok(Some(l)) => l,
            Ok(None) => return QuotaRefreshOutcome::Unsupported,
            Err(message) => {
                (self.deps.log)(&format!(
                    "usage: quota refresh for {identity} via {provider} failed: {message}"
                ));
                return QuotaRefreshOutcome::Failed(message);
            }
        };
        let Some(adapter) = adapter_for(&lookup.base_url) else {
            return QuotaRefreshOutcome::Unsupported;
        };
        let key = format!("{identity}\0{provider}");

        let (owner_tx, mut peer_rx) = {
            let Ok(mut guard) = self.in_flight.lock() else {
                return QuotaRefreshOutcome::Failed("quota refresher lock poisoned".to_owned());
            };
            if let Some(rx) = guard.get(&key) {
                (None, Some(rx.clone()))
            } else {
                if !force {
                    let now = (self.deps.now_ms)();
                    if let Ok(failed) = self.failed_at.lock()
                        && let Some(&at) = failed.get(&key)
                        && now - at < (QUOTA_REQUEST_TIMEOUT_MS as f64)
                    {
                        return QuotaRefreshOutcome::Fresh;
                    }
                    match (self.deps.read_quota)(identity, provider) {
                        Ok(Some(stored)) => {
                            if let Some(obs_ms) = parse_iso_ms(&stored.observed_at)
                                && now - obs_ms < quota_freshness_ms(&stored)
                            {
                                return QuotaRefreshOutcome::Fresh;
                            }
                        }
                        Ok(None) => {}
                        Err(message) => {
                            (self.deps.log)(&format!(
                                "usage: quota refresh for {identity} via {provider} failed: {message}"
                            ));
                            return QuotaRefreshOutcome::Failed(message);
                        }
                    }
                }
                let (tx, rx) = watch::channel(None);
                guard.insert(key.clone(), rx);
                (Some(tx), None)
            }
        };

        if let Some(ref mut rx) = peer_rx {
            loop {
                if let Some(outcome) = rx.borrow_and_update().clone() {
                    return outcome;
                }
                if rx.changed().await.is_err() {
                    return QuotaRefreshOutcome::Failed("quota refresh cancelled".to_owned());
                }
            }
        }

        let outcome = self
            .fetch_now(identity, provider, &lookup, adapter, &key)
            .await;
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&key);
        }
        if let Some(tx) = owner_tx {
            let _ = tx.send(Some(outcome.clone()));
        }
        outcome
    }
}

/// Builds a fresh-reading provider lookup closure.
pub type QuotaProviderLookupFn =
    Arc<dyn Fn(&str) -> Result<Option<QuotaProviderLookup>, String> + Send + Sync>;

#[must_use]
pub fn create_provider_lookup(
    fs: Arc<dyn DoorFs>,
    paths: LayoutPaths,
    env: BTreeMap<String, String>,
    cred_port: Arc<dyn AsyncCredentialPort>,
    resolver: Arc<SharedCredentialResolver>,
) -> QuotaProviderLookupFn {
    Arc::new(move |name| {
        let cfg_fs = DoorConfigFs(Arc::clone(&fs));
        let Some(definition) =
            read_provider(&cfg_fs, &paths, name, &|u| parse_url(u)).map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let kind = definition.get("kind").and_then(Value::as_str);
        let base_url = match kind {
            Some("antigravity") => Some("https://daily-cloudcode-pa.googleapis.com".to_owned()),
            None | Some("http") => definition
                .get("baseUrl")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        };
        let Some(base_url) = base_url else {
            return Ok(None);
        };
        let is_router = kind == Some("router");
        let raw_cred = if is_router {
            json!({ "sources": [] })
        } else {
            definition
                .get("credential")
                .cloned()
                .unwrap_or_else(|| json!({ "sources": [] }))
        };
        let cred_port = Arc::clone(&cred_port);
        let resolver = Arc::clone(&resolver);
        let env = env.clone();
        let subject = format!("provider {name}");
        Ok(Some(QuotaProviderLookup {
            base_url,
            api_key: Arc::new(move || {
                let raw_cred = raw_cred.clone();
                let cred_port = Arc::clone(&cred_port);
                let resolver = Arc::clone(&resolver);
                let env = env.clone();
                let subject = subject.clone();
                Box::pin(async move {
                    let block = parse_credential_block(&raw_cred)
                        .ok_or_else(|| format!("{subject}: invalid credential configuration"))?;
                    match resolver
                        .resolve(&raw_cred, block, env, cred_port, subject)
                        .await
                    {
                        CredentialResolution::Resolved(c) => Ok(c.token),
                        CredentialResolution::Unavailable { message, .. } => Err(message),
                    }
                })
            }),
        }))
    })
}

/// Wraps `record` so non-Anthropic identity requests trigger a background quota refresh without
/// delaying request processing (`withQuotaRefresh`).
pub fn with_quota_refresh(
    record: Arc<dyn Fn(&UsageRecord) + Send + Sync>,
    refresher: Arc<QuotaRefresher>,
) -> Arc<dyn Fn(&UsageRecord) + Send + Sync> {
    Arc::new(move |usage_record| {
        record(usage_record);
        if let Some(ref identity) = usage_record.identity
            && usage_record.provider != ANTHROPIC_PROVIDER
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let refresher = Arc::clone(&refresher);
            let identity = identity.clone();
            let provider = usage_record.provider.clone();
            handle.spawn(async move {
                let _ = refresher.refresh(&identity, &provider, false).await;
            });
        }
    })
}

// ===========================================================================
// 3. Anthropic usage refresher & claude-print probe wrapper
// ===========================================================================

/// Whether `member` has a subscription account whose Anthropic usage can be probed.
#[must_use]
pub fn is_anthropic_usage_probeable(
    snapshot: Option<&UsageSnapshot>,
    account: Option<&AccountMetadata>,
) -> bool {
    let eff = account.or_else(|| snapshot.and_then(|s| s.account.as_ref()));
    matches!(plan_of(eff), PlanClass::Subscription { .. })
}

/// Whether `member`'s recorded Anthropic rate-limit state is stale or absent (`isAnthropicUsageStale`).
#[must_use]
pub fn is_anthropic_usage_stale(
    snapshot: Option<&UsageSnapshot>,
    account: Option<&AccountMetadata>,
    now_ms: f64,
) -> bool {
    if !is_anthropic_usage_probeable(snapshot, account) {
        return false;
    }
    let rl = snapshot
        .and_then(|s| s.providers.get(ANTHROPIC_PROVIDER))
        .and_then(|p| p.rate_limit.as_ref());
    let answered_nothing =
        rl.is_none_or(|r| r.unified.is_none() || r.plan_windows_unavailable_at.is_some());
    #[allow(clippy::cast_precision_loss)]
    let freshness_ms = if answered_nothing {
        NO_PLAN_WINDOWS_FRESHNESS_MS as f64
    } else {
        ANTHROPIC_USAGE_FRESHNESS_MS as f64
    };
    let checked_at = rl.and_then(|r| {
        parse_iso_ms(
            r.plan_windows_unavailable_at
                .as_deref()
                .unwrap_or(&r.observed_at),
        )
    });
    checked_at.is_none_or(|ts| now_ms - ts >= freshness_ms)
}

/// Flattens unique identity names across `pool_name` and nested pools in first-seen order
/// (`poolIdentityNames`).
#[must_use]
pub fn pool_identity_names(pools: &Map<String, Value>, pool_name: &str) -> Vec<String> {
    fn walk(
        pools: &Map<String, Value>,
        name: &str,
        seen_pools: &mut BTreeSet<String>,
        seen_ids: &mut BTreeSet<String>,
        ordered: &mut Vec<String>,
    ) {
        let Some(pool) = pools.get(name) else {
            return;
        };
        if !seen_pools.insert(name.to_owned()) {
            return;
        }
        if let Some(entries) = pool.get("identities").and_then(Value::as_array) {
            for entry in entries {
                let member = pool_member_identity(entry);
                if let Some(nested) = pool_name_of(&member) {
                    walk(pools, nested, seen_pools, seen_ids, ordered);
                } else if seen_ids.insert(member.clone()) {
                    ordered.push(member);
                }
            }
        }
    }
    let mut seen_pools = BTreeSet::new();
    let mut seen_ids = BTreeSet::new();
    let mut ordered = Vec::new();
    walk(
        pools,
        pool_name,
        &mut seen_pools,
        &mut seen_ids,
        &mut ordered,
    );
    ordered
}

/// Outcome of refreshing one identity's Anthropic usage windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnthropicRefreshOutcome {
    Refreshed,
    Unavailable,
    Failed(String),
}

/// Probe request input for [`AnthropicUsageRefresherDeps`].
pub type AnthropicUsageProbeFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Option<UnifiedRateLimit>, String>> + Send>>
        + Send
        + Sync,
>;

/// Dependencies injected into [`AnthropicUsageRefresher`].
pub struct AnthropicUsageRefresherDeps {
    pub probe: AnthropicUsageProbeFn,
    pub record: AnthropicRecordFn,
    pub now_ms: NowMsFn,
    pub log: KeeperLogFn,
    pub concurrency: usize,
}

/// Refreshes stale Anthropic rate-limit windows up to configured concurrency.
pub struct AnthropicUsageRefresher {
    deps: Arc<AnthropicUsageRefresherDeps>,
    in_flight: Mutex<BTreeMap<String, watch::Receiver<Option<AnthropicRefreshOutcome>>>>,
    failed_at: Mutex<BTreeMap<String, f64>>,
}

impl fmt::Debug for AnthropicUsageRefresher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicUsageRefresher")
            .finish_non_exhaustive()
    }
}

impl AnthropicUsageRefresher {
    #[must_use]
    pub fn new(deps: AnthropicUsageRefresherDeps) -> Self {
        Self {
            deps: Arc::new(deps),
            in_flight: Mutex::new(BTreeMap::new()),
            failed_at: Mutex::new(BTreeMap::new()),
        }
    }

    async fn fetch_now(&self, identity: &str) -> AnthropicRefreshOutcome {
        match (self.deps.probe)(identity.to_owned()).await {
            Ok(unified) => {
                let state = RateLimitState {
                    observed_at: current_iso((self.deps.now_ms)()),
                    headers: BTreeMap::new(),
                    unified: unified.clone(),
                    plan_windows_unavailable_at: None,
                };
                if let Err(err) = (self.deps.record)(identity, state) {
                    if let Ok(mut map) = self.failed_at.lock() {
                        map.insert(identity.to_owned(), (self.deps.now_ms)());
                    }
                    (self.deps.log)(&format!(
                        "usage: refreshing the Anthropic usage of {identity} failed: {err}"
                    ));
                    return AnthropicRefreshOutcome::Failed(err);
                }
                if let Ok(mut map) = self.failed_at.lock() {
                    map.remove(identity);
                }
                if unified.is_some() {
                    AnthropicRefreshOutcome::Refreshed
                } else {
                    AnthropicRefreshOutcome::Unavailable
                }
            }
            Err(message) => {
                if let Ok(mut map) = self.failed_at.lock() {
                    map.insert(identity.to_owned(), (self.deps.now_ms)());
                }
                (self.deps.log)(&format!(
                    "usage: refreshing the Anthropic usage of {identity} failed: {message}"
                ));
                AnthropicRefreshOutcome::Failed(message)
            }
        }
    }

    /// Probes and records one identity regardless of freshness, coalescing concurrent calls.
    pub async fn refresh(&self, identity: &str) -> AnthropicRefreshOutcome {
        let (owner_tx, mut peer_rx) = {
            let Ok(mut guard) = self.in_flight.lock() else {
                return AnthropicRefreshOutcome::Failed("refresher lock poisoned".to_owned());
            };
            if let Some(rx) = guard.get(identity) {
                (None, Some(rx.clone()))
            } else {
                let (tx, rx) = watch::channel(None);
                guard.insert(identity.to_owned(), rx);
                (Some(tx), None)
            }
        };

        if let Some(ref mut rx) = peer_rx {
            loop {
                if let Some(outcome) = rx.borrow_and_update().clone() {
                    return outcome;
                }
                if rx.changed().await.is_err() {
                    return AnthropicRefreshOutcome::Failed(
                        "Anthropic usage refresh cancelled".to_owned(),
                    );
                }
            }
        }

        let outcome = self.fetch_now(identity).await;
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(identity);
        }
        if let Some(tx) = owner_tx {
            let _ = tx.send(Some(outcome.clone()));
        }
        outcome
    }

    /// Refreshes all stale members in `members` (up to `concurrency` concurrent probes).
    pub async fn refresh_stale(&self, members: &[PoolMember]) {
        let now_ms = (self.deps.now_ms)();
        #[allow(clippy::cast_precision_loss)]
        let freshness_ms = ANTHROPIC_USAGE_FRESHNESS_MS as f64;
        let due: Vec<String> = {
            let failed_guard = self.failed_at.lock().ok();
            members
                .iter()
                .filter(|m| {
                    let failed = failed_guard
                        .as_ref()
                        .and_then(|map| map.get(&m.identity).copied());
                    is_anthropic_usage_stale(m.snapshot.as_ref(), m.account.as_ref(), now_ms)
                        && failed.is_none_or(|ts| now_ms - ts >= freshness_ms)
                })
                .map(|m| m.identity.clone())
                .collect()
        };
        let queue = Arc::new(tokio::sync::Mutex::new(std::collections::VecDeque::from(
            due,
        )));
        let worker_count = self.deps.concurrency.max(1).min(queue.lock().await.len());
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let queue = Arc::clone(&queue);
            workers.push(async move {
                loop {
                    let next = {
                        let mut q = queue.lock().await;
                        q.pop_front()
                    };
                    let Some(identity) = next else {
                        break;
                    };
                    let _ = self.refresh(&identity).await;
                }
            });
        }
        for w in workers {
            w.await;
        }
    }
}

/// Real Anthropic quota probe delegating to `agent_shim_claude_print::probe_usage`.
///
/// # Errors
///
/// Returns `ClaudePrintError` formatted string on transport/protocol/timeout failure.
pub async fn probe_anthropic_usage_with_claude_print(
    launch: &ClaudePrintLaunch,
    timeout: Duration,
    abort: AbortSignal,
) -> Result<Option<UnifiedRateLimit>, String> {
    probe_usage(launch, timeout, abort)
        .await
        .map_err(|e| e.to_string())
}

/// Default timeout (`QUOTA_REQUEST_TIMEOUT`) helper for [`probe_anthropic_usage_with_claude_print`].
#[must_use]
pub const fn default_anthropic_probe_timeout() -> Duration {
    QUOTA_REQUEST_TIMEOUT
}

// ===========================================================================
// 4. Window keeper & job keeper
// ===========================================================================

/// Why `identity` cannot currently be served, or `None` when eligible (`refusalReason`).
#[must_use]
pub fn refusal_reason(
    identity: &str,
    snapshot: Option<&UsageSnapshot>,
    now_ms: f64,
) -> Option<String> {
    let snap = snapshot?;
    let members = vec![PoolMember {
        identity: identity.to_owned(),
        snapshot: Some(snap.clone()),
        ..PoolMember::default()
    }];
    let ranking = rank_pool(&RankPoolInput {
        members: &members,
        now_ms,
        sticky: None,
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        preference: RankPreference::Score,
    });
    let cand = ranking.candidates.first()?;
    (cand.class == CandidateClass::Ineligible).then(|| {
        let why = cand
            .reasons
            .first()
            .map_or("no reason recorded", String::as_str);
        format!("it is refused right now ({why})")
    })
}

/// Explains why a five-hour window must not be opened right now, or `None` when opening is safe.
#[must_use]
pub fn reason_not_to_open(
    identity: &str,
    snapshot: Option<&UsageSnapshot>,
    now_ms: f64,
) -> Option<String> {
    let unified = snapshot
        .and_then(|s| s.providers.get(ANTHROPIC_PROVIDER))
        .and_then(|p| p.rate_limit.as_ref())
        .and_then(|r| r.unified.as_ref());
    let (Some(_), Some(unified)) = (snapshot, unified) else {
        return Some(
            "its quota has not been read, so whether a window is open is unknown".to_owned(),
        );
    };
    if unified.five_hour.is_none() && unified.seven_day.is_none() {
        return Some(
            "it reports no plan windows, so there is no five-hour window to anchor".to_owned(),
        );
    }
    let five = unified
        .five_hour
        .as_ref()
        .map(|w| effective_window(w, now_ms));
    if let Some(ref five_eff) = five
        && let Some(resets_at_ms) = five_eff.resets_at_ms
    {
        return Some(format!(
            "a five-hour window is already open, resetting in {}",
            format_usage_age_ms(resets_at_ms - now_ms)
        ));
    }
    if let Some(refusal) = refusal_reason(identity, snapshot, now_ms) {
        return Some(refusal);
    }
    if five.is_some() {
        return None;
    }
    Some("it reports a seven-day window and no five-hour one, so there is no five-hour window to anchor".to_owned())
}

/// Configured anchors for one identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchoredIdentity {
    pub id: String,
    pub identity: String,
    pub anchors: Vec<Anchor>,
}

/// Status of one [`run_window_keeper`] identity evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKeeperStatus {
    Armed,
    Waiting,
    Opened,
    Skipped,
    Failed,
}

/// Outcome recorded by [`run_window_keeper`] for one identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowKeeperOutcome {
    pub identity: String,
    pub status: WindowKeeperStatus,
    pub detail: String,
}

/// Async window opener callback (`WindowOpener`).
pub type WindowOpenerFn =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

/// Ports for [`run_window_keeper`].
pub struct WindowKeeperPorts {
    pub fs: Arc<dyn DoorFs>,
    pub stamps_file: PathBuf,
    pub now_ms: NowMsFn,
    pub time_zone: String,
    pub anchored: AnchoredListFn,
    pub snapshot: SnapshotLookupFn,
    pub open: WindowOpenerFn,
    pub log: KeeperLogFn,
}

/// Handles any fallen anchors once per identity (`runWindowKeeper`).
pub async fn run_window_keeper(ports: &WindowKeeperPorts) -> Vec<WindowKeeperOutcome> {
    let cfg_fs = DoorConfigFs(Arc::clone(&ports.fs));
    let now_ms = (ports.now_ms)();
    #[allow(clippy::cast_possible_truncation)]
    let now_i64 = now_ms as i64;
    let anchored = (ports.anchored)();
    let previous = read_handled_stamps(&cfg_fs, &ports.stamps_file);
    let mut handled = BTreeMap::new();
    for item in &anchored {
        if let Some(&stamp) = previous.get(&item.id) {
            handled.insert(item.id.clone(), stamp);
        }
    }
    let mut changed: BTreeMap<String, f64> = BTreeMap::new();
    let mut outcomes = Vec::with_capacity(anchored.len());

    for item in &anchored {
        let Some(&last) = handled.get(&item.id) else {
            changed.insert(item.id.clone(), now_ms);
            outcomes.push(WindowKeeperOutcome {
                identity: item.identity.clone(),
                status: WindowKeeperStatus::Armed,
                detail: "anchors noted; the next anchor to fall is the first acted on".to_owned(),
            });
            continue;
        };
        #[allow(clippy::cast_possible_truncation)]
        let last_i64 = last as i64;
        let due = match due_anchor(&item.anchors, now_i64, last_i64, &ports.time_zone) {
            Ok(Some(ts)) => ts,
            Ok(None) => {
                outcomes.push(WindowKeeperOutcome {
                    identity: item.identity.clone(),
                    status: WindowKeeperStatus::Waiting,
                    detail: "no anchor has fallen since the last handled".to_owned(),
                });
                continue;
            }
            Err(err) => {
                outcomes.push(WindowKeeperOutcome {
                    identity: item.identity.clone(),
                    status: WindowKeeperStatus::Failed,
                    detail: err.to_string(),
                });
                continue;
            }
        };
        changed.insert(item.id.clone(), now_ms);
        #[allow(clippy::cast_precision_loss)]
        let due_iso = current_iso(due as f64);
        let snap = (ports.snapshot)(&item.id);
        if let Some(reason) = reason_not_to_open(&item.identity, snap.as_ref(), now_ms) {
            outcomes.push(WindowKeeperOutcome {
                identity: item.identity.clone(),
                status: WindowKeeperStatus::Skipped,
                detail: format!("anchor {due_iso}: {reason}"),
            });
            continue;
        }
        match (ports.open)(item.identity.clone()).await {
            Ok(()) => {
                outcomes.push(WindowKeeperOutcome {
                    identity: item.identity.clone(),
                    status: WindowKeeperStatus::Opened,
                    detail: format!("anchor {due_iso}: opened a five-hour window"),
                });
            }
            Err(err) => {
                outcomes.push(WindowKeeperOutcome {
                    identity: item.identity.clone(),
                    status: WindowKeeperStatus::Failed,
                    detail: format!("anchor {due_iso}: could not open a window: {err}"),
                });
            }
        }
    }

    let still_anchored: BTreeSet<String> = (ports.anchored)().into_iter().map(|a| a.id).collect();
    let mut latest = read_handled_stamps(&cfg_fs, &ports.stamps_file);
    for (k, v) in changed {
        latest.insert(k, v);
    }
    latest.retain(|id, _| still_anchored.contains(id));
    if let Err(err) = write_handled_stamps(&cfg_fs, &ports.stamps_file, &latest) {
        (ports.log)(&format!(
            "window keeper: could not persist handled stamps: {err}"
        ));
    }
    for outcome in &outcomes {
        if matches!(
            outcome.status,
            WindowKeeperStatus::Opened | WindowKeeperStatus::Skipped | WindowKeeperStatus::Failed
        ) {
            (ports.log)(&format!(
                "window keeper: {}: {}",
                outcome.identity, outcome.detail
            ));
        }
    }
    outcomes
}

/// Real five-hour window opener delegating to `agent_shim_claude_print::open_window`.
///
/// # Errors
///
/// Returns an error string if launching, opening the window, or getting a result fails.
pub async fn open_window_with_claude_print(
    launch: &ClaudePrintLaunch,
    timeout: Duration,
    abort: AbortSignal,
) -> Result<(), String> {
    open_window(launch, timeout, abort)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Target quota window for a `beforeReset` job trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobWindowKind {
    FiveHour,
    SevenDay,
}

impl JobWindowKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FiveHour => "fiveHour",
            Self::SevenDay => "sevenDay",
        }
    }

    #[must_use]
    pub fn window_ms(self) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        match self {
            Self::FiveHour => FIVE_HOUR_WINDOW_MS as f64,
            Self::SevenDay => SEVEN_DAY_WINDOW_MS as f64,
        }
    }
}

/// Job execution trigger definition (`at` anchors or `beforeReset` quota lead).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobTriggerDef {
    At(Vec<Anchor>),
    BeforeReset { window: JobWindowKind, lead: String },
}

/// Target identity or pool selector for a scheduled job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobTargetDef {
    Identity(String),
    Pool(String),
}

/// Validated job definition consumed by [`run_jobs`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobDef {
    pub target: JobTargetDef,
    pub trigger: JobTriggerDef,
    pub prompt: String,
    pub cwd: String,
    pub timeout: String,
    pub model: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
}

/// A named job (`NamedJob`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedJob {
    pub name: String,
    pub job: JobDef,
}

fn parse_anchor_val(val: &Value) -> Option<Anchor> {
    let obj = val.as_object()?;
    let days = obj
        .get("days")?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()?;
    let time = obj.get("time")?.as_str()?.to_owned();
    let time_zone = obj
        .get("timeZone")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(Anchor {
        days,
        time,
        time_zone,
    })
}

/// Parses a validated job JSON entry from `config.json` into [`JobDef`].
#[must_use]
pub fn parse_job_def(val: &Value) -> Option<JobDef> {
    let obj = val.as_object()?;
    let tgt_obj = obj.get("target")?.as_object()?;
    let target = if let Some(id) = tgt_obj.get("identity").and_then(Value::as_str) {
        JobTargetDef::Identity(id.to_owned())
    } else {
        let pool = tgt_obj.get("pool").and_then(Value::as_str)?;
        JobTargetDef::Pool(pool.to_owned())
    };
    let trig_obj = obj.get("trigger")?.as_object()?;
    let trigger = if let Some(at_arr) = trig_obj.get("at").and_then(Value::as_array) {
        let anchors = at_arr
            .iter()
            .map(parse_anchor_val)
            .collect::<Option<Vec<Anchor>>>()?;
        JobTriggerDef::At(anchors)
    } else {
        let br = trig_obj.get("beforeReset").and_then(Value::as_str)?;
        let window = match br {
            "fiveHour" => JobWindowKind::FiveHour,
            "sevenDay" => JobWindowKind::SevenDay,
            _ => return None,
        };
        let lead = trig_obj.get("lead")?.as_str()?.to_owned();
        JobTriggerDef::BeforeReset { window, lead }
    };
    let prompt = obj.get("prompt")?.as_str()?.to_owned();
    let cwd = obj.get("cwd")?.as_str()?.to_owned();
    let timeout = obj.get("timeout")?.as_str()?.to_owned();
    let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
    let allowed_tools = obj.get("allowedTools").and_then(|v| {
        v.as_array()?
            .iter()
            .map(|t| t.as_str().map(str::to_owned))
            .collect::<Option<Vec<String>>>()
    });
    Some(JobDef {
        target,
        trigger,
        prompt,
        cwd,
        timeout,
        model,
        allowed_tools,
    })
}

/// Reads all configured jobs from `config.json` through `DoorFs`.
///
/// # Errors
///
/// Returns a [`ConfigStoreError`] string on malformed JSON/validation failure.
pub fn load_named_jobs(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
) -> Result<Vec<NamedJob>, ConfigStoreError> {
    let cfg_fs = DoorConfigFs(fs);
    let tz_check = |tz: &str| zone_offset_ms(0, tz).is_ok();
    let entries = list_jobs(&cfg_fs, paths, &tz_check)?;
    Ok(entries
        .into_iter()
        .filter_map(|e| parse_job_def(&e.job).map(|job| NamedJob { name: e.name, job }))
        .collect())
}

/// Lifecycle outcome recorded by [`run_jobs`] for one job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobOutcomeStatus {
    Armed,
    Waiting,
    Running,
    Started,
    Skipped,
}

/// Per-job outcome entry returned by [`run_jobs`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobOutcome {
    pub name: String,
    pub status: JobOutcomeStatus,
    pub detail: String,
}

/// Async runner callback for one scheduled job.
pub type JobRunnerFn = Arc<
    dyn Fn(String, String, JobDef) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// External ports injected into [`run_jobs`].
pub struct JobKeeperPorts {
    pub fs: Arc<dyn DoorFs>,
    pub stamps_file: PathBuf,
    pub now_ms: NowMsFn,
    pub time_zone: String,
    pub jobs: JobListFn,
    pub resolve_identity: JobTargetResolveFn,
    pub snapshot: SnapshotLookupFn,
    pub run: JobRunnerFn,
    pub running: Arc<Mutex<BTreeSet<String>>>,
    pub log: KeeperLogFn,
}

/// Output from [`run_jobs`]: immediate outcomes and spawned job handles.
pub struct JobKeeperResult {
    pub outcomes: Vec<JobOutcome>,
    pub handles: Vec<JoinHandle<()>>,
}

impl JobKeeperResult {
    /// Awaits all background job tasks started by this run (useful in tests and CLI `job run`).
    pub async fn settled(self) {
        for h in self.handles {
            let _ = h.await;
        }
    }
}

fn same_window_instance(handled_ms: Option<f64>, resets_at_ms: f64, window: JobWindowKind) -> bool {
    handled_ms.is_some_and(|h| (h - resets_at_ms).abs() < window.window_ms() / 2.0)
}

fn pending_reset(
    snapshot: Option<&UsageSnapshot>,
    window: JobWindowKind,
    now_ms: f64,
) -> Option<f64> {
    let rl = snapshot
        .and_then(|s| s.providers.get(ANTHROPIC_PROVIDER))
        .and_then(|p| p.rate_limit.as_ref())
        .and_then(|r| r.unified.as_ref())?;
    let recorded: &QuotaWindow = match window {
        JobWindowKind::FiveHour => rl.five_hour.as_ref()?,
        JobWindowKind::SevenDay => rl.seven_day.as_ref()?,
    };
    effective_window(recorded, now_ms).resets_at_ms
}

/// Evaluates every configured job trigger and launches due runs without awaiting them (`runJobs`).
pub fn run_jobs(ports: &JobKeeperPorts) -> JobKeeperResult {
    let cfg_fs = DoorConfigFs(Arc::clone(&ports.fs));
    let now_ms = (ports.now_ms)();
    #[allow(clippy::cast_possible_truncation)]
    let now_i64 = now_ms as i64;
    let jobs = (ports.jobs)();
    let previous = read_handled_stamps(&cfg_fs, &ports.stamps_file);
    let mut handled = BTreeMap::new();
    for j in &jobs {
        if let Some(&stamp) = previous.get(&j.name) {
            handled.insert(j.name.clone(), stamp);
        }
    }
    let mut outcomes = Vec::with_capacity(jobs.len());
    let mut handles = Vec::new();

    let start_job = |name: String,
                     identity: String,
                     job: JobDef,
                     stamp: f64,
                     detail: String,
                     handled: &mut BTreeMap<String, f64>,
                     outcomes: &mut Vec<JobOutcome>,
                     handles: &mut Vec<JoinHandle<()>>| {
        handled.insert(name.clone(), stamp);
        if let Ok(mut running) = ports.running.lock() {
            running.insert(name.clone());
        }
        outcomes.push(JobOutcome {
            name: name.clone(),
            status: JobOutcomeStatus::Started,
            detail,
        });
        let run_fn = Arc::clone(&ports.run);
        let running_set = Arc::clone(&ports.running);
        let log_fn = Arc::clone(&ports.log);
        let task_name = name.clone();
        let fut = async move {
            let res = run_fn(task_name.clone(), identity.clone(), job).await;
            if let Ok(mut running) = running_set.lock() {
                running.remove(&task_name);
            }
            if let Err(err) = res {
                (log_fn)(&format!("job {task_name}: failed as {identity}: {err}"));
            }
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            handles.push(rt.spawn(fut));
        } else {
            if let Ok(mut running) = ports.running.lock() {
                running.remove(&name);
            }
            (ports.log)(&format!("job {name}: skipped: no tokio runtime"));
        }
    };

    for entry in &jobs {
        let already_running = ports
            .running
            .lock()
            .is_ok_and(|set| set.contains(&entry.name));
        if already_running {
            outcomes.push(JobOutcome {
                name: entry.name.clone(),
                status: JobOutcomeStatus::Running,
                detail: "a previous run is still going".to_owned(),
            });
            continue;
        }
        match &entry.job.trigger {
            JobTriggerDef::At(anchors) => {
                let Some(&last) = handled.get(&entry.name) else {
                    handled.insert(entry.name.clone(), now_ms);
                    outcomes.push(JobOutcome {
                        name: entry.name.clone(),
                        status: JobOutcomeStatus::Armed,
                        detail: "schedule noted; the next anchor to fall is the first acted on"
                            .to_owned(),
                    });
                    continue;
                };
                #[allow(clippy::cast_possible_truncation)]
                let last_i64 = last as i64;
                let due = match due_anchor(anchors, now_i64, last_i64, &ports.time_zone) {
                    Ok(Some(ts)) => ts,
                    Ok(None) => {
                        outcomes.push(JobOutcome {
                            name: entry.name.clone(),
                            status: JobOutcomeStatus::Waiting,
                            detail: "no anchor has fallen since the last handled".to_owned(),
                        });
                        continue;
                    }
                    Err(err) => {
                        outcomes.push(JobOutcome {
                            name: entry.name.clone(),
                            status: JobOutcomeStatus::Skipped,
                            detail: err.to_string(),
                        });
                        continue;
                    }
                };
                #[allow(clippy::cast_precision_loss)]
                let fired_for = format!("anchor {}", current_iso(due as f64));
                let identity = match (ports.resolve_identity)(&entry.job.target) {
                    Ok(Some(id)) => id,
                    Ok(None) => {
                        handled.insert(entry.name.clone(), now_ms);
                        outcomes.push(JobOutcome {
                            name: entry.name.clone(),
                            status: JobOutcomeStatus::Skipped,
                            detail: format!("{fired_for}: no member of its pool can be picked"),
                        });
                        continue;
                    }
                    Err(problem) => {
                        handled.insert(entry.name.clone(), now_ms);
                        outcomes.push(JobOutcome {
                            name: entry.name.clone(),
                            status: JobOutcomeStatus::Skipped,
                            detail: format!("{fired_for}: {problem}"),
                        });
                        continue;
                    }
                };
                let snap = (ports.snapshot)(&identity);
                if let Some(refusal) = refusal_reason(&identity, snap.as_ref(), now_ms) {
                    handled.insert(entry.name.clone(), now_ms);
                    outcomes.push(JobOutcome {
                        name: entry.name.clone(),
                        status: JobOutcomeStatus::Skipped,
                        detail: format!("{fired_for}: {identity}: {refusal}"),
                    });
                } else {
                    start_job(
                        entry.name.clone(),
                        identity.clone(),
                        entry.job.clone(),
                        now_ms,
                        format!("{fired_for}: running as {identity}"),
                        &mut handled,
                        &mut outcomes,
                        &mut handles,
                    );
                }
            }
            JobTriggerDef::BeforeReset { window, lead } => {
                let identity = match (ports.resolve_identity)(&entry.job.target) {
                    Ok(Some(id)) => id,
                    Ok(None) => {
                        outcomes.push(JobOutcome {
                            name: entry.name.clone(),
                            status: JobOutcomeStatus::Skipped,
                            detail: "no member of its pool can be picked".to_owned(),
                        });
                        continue;
                    }
                    Err(problem) => {
                        outcomes.push(JobOutcome {
                            name: entry.name.clone(),
                            status: JobOutcomeStatus::Skipped,
                            detail: problem,
                        });
                        continue;
                    }
                };
                let snap = (ports.snapshot)(&identity);
                let Some(resets_at_ms) = pending_reset(snap.as_ref(), *window, now_ms) else {
                    outcomes.push(JobOutcome {
                        name: entry.name.clone(),
                        status: JobOutcomeStatus::Skipped,
                        detail: format!(
                            "{identity} has no {} window to run before",
                            window.as_str()
                        ),
                    });
                    continue;
                };
                let lead_ms = parse_duration(lead).unwrap_or(0.0);
                if resets_at_ms - lead_ms > now_ms
                    || same_window_instance(
                        handled.get(&entry.name).copied(),
                        resets_at_ms,
                        *window,
                    )
                {
                    outcomes.push(JobOutcome {
                        name: entry.name.clone(),
                        status: JobOutcomeStatus::Waiting,
                        detail: format!(
                            "{} window resets in {}",
                            window.as_str(),
                            format_usage_age_ms(resets_at_ms - now_ms)
                        ),
                    });
                    continue;
                }
                let fired_for = format!(
                    "{} window resetting in {}",
                    window.as_str(),
                    format_usage_age_ms(resets_at_ms - now_ms)
                );
                if let Some(refusal) = refusal_reason(&identity, snap.as_ref(), now_ms) {
                    handled.insert(entry.name.clone(), resets_at_ms);
                    outcomes.push(JobOutcome {
                        name: entry.name.clone(),
                        status: JobOutcomeStatus::Skipped,
                        detail: format!("{fired_for}: {identity}: {refusal}"),
                    });
                } else {
                    start_job(
                        entry.name.clone(),
                        identity.clone(),
                        entry.job.clone(),
                        resets_at_ms,
                        format!("{fired_for}: running as {identity}"),
                        &mut handled,
                        &mut outcomes,
                        &mut handles,
                    );
                }
            }
        }
    }

    if let Err(err) = write_handled_stamps(&cfg_fs, &ports.stamps_file, &handled) {
        (ports.log)(&format!(
            "job keeper: could not persist handled stamps: {err}"
        ));
    }
    for outcome in &outcomes {
        if matches!(
            outcome.status,
            JobOutcomeStatus::Started | JobOutcomeStatus::Skipped
        ) && handled.get(&outcome.name) != previous.get(&outcome.name)
        {
            (ports.log)(&format!("job {}: {}", outcome.name, outcome.detail));
        }
    }
    JobKeeperResult { outcomes, handles }
}

/// Real scheduled job runner delegating to `agent_shim_claude_print::run_job` and appending to
/// `<job_logs_dir>/<name>.log` with private permissions.
///
/// # Errors
///
/// Returns an error string when spawning, execution, timeout, or log writing fails.
#[allow(
    clippy::too_many_arguments,
    reason = "matches realJobRunner launch + log arguments"
)]
pub async fn run_job_with_claude_print(
    launch: &ClaudePrintLaunch,
    options: &RunJobOptions,
    abort: AbortSignal,
    fs: Arc<dyn DoorFs>,
    job_logs_dir: &Path,
    name: &str,
    identity: &str,
    now_ms: &dyn Fn() -> f64,
) -> Result<(), String> {
    let log_file = job_logs_dir.join(format!("{name}.log"));
    let cfg_fs = DoorConfigFs(Arc::clone(&fs));
    let append = |outcome: &str| {
        let ended_at = current_iso(now_ms());
        let entry = format!(
            "{ended_at} job {name} as {identity}\n{}\n\n",
            outcome.trim_end()
        );
        let _ = fs.mkdir_private(job_logs_dir);
        let _ = cfg_fs.append_private(&log_file, &entry);
    };
    match run_job(launch, options, abort).await {
        Ok(result) => {
            append(&result);
            Ok(())
        }
        Err(err) => {
            let msg = err.to_string();
            append(&format!("FAILED: {msg}"));
            Err(msg)
        }
    }
}

/// Resolves `identity` storage id against `paths` (`requireIdentityId`), bridging config FS.
///
/// # Errors
///
/// Returns `ConfigStoreError` formatted string if the identity cannot be located.
pub fn resolve_identity_storage_id(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    identity: &str,
) -> Result<String, String> {
    let cfg_fs = DoorConfigFs(fs);
    require_identity_id(&cfg_fs, paths, identity).map_err(|e| e.to_string())
}

// ===========================================================================
// 5. Headroom coordination state & keeper
// ===========================================================================

/// Paths to the current and legacy headroom supervisor state files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadroomStateFiles {
    pub state_file: PathBuf,
    pub legacy_state_file: PathBuf,
}

/// Parsed `headroom/state.json` coordination record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeadroomStateRecord {
    pub supervisor_pid: Option<u32>,
    pub headroom_pid: Option<u32>,
    pub socket_path: Option<String>,
    pub version: Option<String>,
    pub allowlist_hash: Option<String>,
    pub settings_hash: Option<String>,
    pub installed_source: Option<String>,
    pub installing: Option<String>,
    pub last_error: Option<String>,
}

impl HeadroomStateRecord {
    /// Parses strictly according to `HEADROOM_STATE` shape rules.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        if !matches!(headroom_state_result(value), Parsed::Ok(_)) {
            return None;
        }
        let obj = value.as_object()?;
        let opt_u32 = |k: &str| {
            obj.get(k)
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
        };
        let opt_str = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            supervisor_pid: opt_u32("supervisorPid"),
            headroom_pid: opt_u32("headroomPid"),
            socket_path: opt_str("socketPath"),
            version: opt_str("version"),
            allowlist_hash: opt_str("allowlistHash"),
            settings_hash: opt_str("settingsHash"),
            installed_source: opt_str("installedSource"),
            installing: opt_str("installing"),
            last_error: opt_str("lastError"),
        })
    }

    /// Serializes populated fields to JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(pid) = self.supervisor_pid {
            obj.insert("supervisorPid".to_owned(), Value::Number(pid.into()));
        }
        if let Some(pid) = self.headroom_pid {
            obj.insert("headroomPid".to_owned(), Value::Number(pid.into()));
        }
        if let Some(ref s) = self.socket_path {
            obj.insert("socketPath".to_owned(), Value::String(s.clone()));
        }
        if let Some(ref v) = self.version {
            obj.insert("version".to_owned(), Value::String(v.clone()));
        }
        if let Some(ref h) = self.allowlist_hash {
            obj.insert("allowlistHash".to_owned(), Value::String(h.clone()));
        }
        if let Some(ref h) = self.settings_hash {
            obj.insert("settingsHash".to_owned(), Value::String(h.clone()));
        }
        if let Some(ref src) = self.installed_source {
            obj.insert("installedSource".to_owned(), Value::String(src.clone()));
        }
        if let Some(ref inst) = self.installing {
            obj.insert("installing".to_owned(), Value::String(inst.clone()));
        }
        if let Some(ref err) = self.last_error {
            obj.insert("lastError".to_owned(), Value::String(err.clone()));
        }
        Value::Object(obj)
    }
}

/// Active launcher entry in `<headroom>/sessions/<pid>.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomSessionRecord {
    pub pid: u32,
    pub started_at: f64,
    pub supervisor_pid: u32,
}

impl HeadroomSessionRecord {
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "pid" | "startedAt" | "supervisorPid"))
        {
            return None;
        }
        let pid = u32::try_from(obj.get("pid")?.as_u64()?)
            .ok()
            .filter(|n| *n > 0)?;
        let started_at = obj.get("startedAt")?.as_f64().filter(|n| n.is_finite())?;
        let supervisor_pid = u32::try_from(obj.get("supervisorPid")?.as_u64()?)
            .ok()
            .filter(|n| *n > 0)?;
        Some(Self {
            pid,
            started_at,
            supervisor_pid,
        })
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "startedAt": self.started_at,
            "supervisorPid": self.supervisor_pid,
        })
    }
}

/// Exclusive start lock record (`headroom/start.lock`).
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomLockRecord {
    pub pid: u32,
    pub at: f64,
}

impl HeadroomLockRecord {
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        if !obj.keys().all(|k| matches!(k.as_str(), "pid" | "at")) {
            return None;
        }
        let pid = u32::try_from(obj.get("pid")?.as_u64()?)
            .ok()
            .filter(|n| *n > 0)?;
        let at = obj.get("at")?.as_f64().filter(|n| n.is_finite())?;
        Some(Self { pid, at })
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "at": self.at,
        })
    }
}

/// Resolved serving headroom state paired with the file it was read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServingHeadroomState {
    pub path: PathBuf,
    pub state: HeadroomStateRecord,
}

/// Reads and strictly validates `headroom/state.json`, treating malformed files as absent.
#[must_use]
pub fn read_headroom_state(fs: &dyn DoorFs, state_file: &Path) -> Option<HeadroomStateRecord> {
    let raw = fs.read_file_utf8(state_file).ok().flatten()?;
    if raw.trim().is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(&raw).ok()?;
    HeadroomStateRecord::from_json(&val)
}

/// Writes `headroom/state.json` atomically with `0600` permissions.
///
/// # Errors
///
/// Propagates directory creation or file write errors.
pub fn write_headroom_state(
    fs: &dyn DoorFs,
    state_file: &Path,
    state: &HeadroomStateRecord,
) -> io::Result<()> {
    if let Some(parent) = state_file.parent() {
        fs.mkdirp(parent)?;
    }
    let pretty = format!(
        "{}\n",
        agent_shim_core::config_store::json_pretty(&state.to_json())
    );
    fs.write_file_private(state_file, &pretty)
}

/// Resolves serving state read-only: prefers shared state file, falling back to a live legacy
/// state file (`resolveServingHeadroomState`).
#[must_use]
pub fn resolve_serving_headroom_state(
    fs: &dyn DoorFs,
    files: &HeadroomStateFiles,
    is_running: &dyn Fn(u32) -> bool,
) -> Option<ServingHeadroomState> {
    if let Some(current) = read_headroom_state(fs, &files.state_file) {
        return Some(ServingHeadroomState {
            path: files.state_file.clone(),
            state: current,
        });
    }
    let legacy = read_headroom_state(fs, &files.legacy_state_file)?;
    if legacy.supervisor_pid.is_some_and(is_running) {
        Some(ServingHeadroomState {
            path: files.legacy_state_file.clone(),
            state: legacy,
        })
    } else {
        None
    }
}

/// Migrates legacy headroom state toward `state_file` without disturbing a live legacy supervisor.
///
/// # Errors
///
/// Propagates write or cleanup errors.
pub fn migrate_headroom_state(
    fs: &dyn DoorFs,
    files: &HeadroomStateFiles,
    is_running: &dyn Fn(u32) -> bool,
) -> io::Result<()> {
    let legacy = read_headroom_state(fs, &files.legacy_state_file);
    let legacy_live = legacy
        .as_ref()
        .and_then(|s| s.supervisor_pid)
        .is_some_and(is_running);
    let current = read_headroom_state(fs, &files.state_file);
    if current.is_some() || legacy_live {
        if !legacy_live
            && fs
                .read_file_utf8(&files.legacy_state_file)
                .ok()
                .flatten()
                .is_some()
        {
            fs.remove_recursive(&files.legacy_state_file)?;
        }
        return Ok(());
    }
    if let Some(leg) = legacy {
        write_headroom_state(fs, &files.state_file, &leg)?;
    }
    fs.remove_recursive(&files.legacy_state_file)
}

/// Writes headroom allowlist atomically (`writeAllowlistFile`).
///
/// # Errors
///
/// Propagates directory or write errors.
pub fn write_allowlist_file(
    fs: &dyn DoorFs,
    allowlist_file: &Path,
    allowlist: &[String],
) -> io::Result<()> {
    if let Some(parent) = allowlist_file.parent() {
        fs.mkdir_private(parent)?;
    }
    let formatted = format_allowlist_file(allowlist);
    fs.write_file_private(allowlist_file, &formatted)
}

/// Removes orphaned `<allowlist>.<pid>.tmp` files whose writer PID has died.
pub fn prune_stale_allowlist_temporaries(
    fs: &dyn DoorFs,
    allowlist_file: &Path,
    is_running: &dyn Fn(u32) -> bool,
) {
    let Some(parent) = allowlist_file.parent() else {
        return;
    };
    let Some(base) = allowlist_file.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let prefix = format!("{base}.");
    let Ok(entries) = fs.readdir(parent) else {
        return;
    };
    for name in entries {
        if let Some(rest) = name.strip_prefix(&prefix)
            && let Some(pid_str) = rest.strip_suffix(".tmp")
            && !pid_str.is_empty()
            && !pid_str.starts_with('0')
            && pid_str.bytes().all(|b| b.is_ascii_digit())
            && let Ok(pid) = pid_str.parse::<u32>()
            && !is_running(pid)
        {
            let _ = fs.remove_recursive(&parent.join(name));
        }
    }
}

/// Re-exported allowlist parser & hashing matching `headroom/proxy/upstream_guard.py`.
pub use agent_shim_core::doctor::{
    hash_allowlist as compute_allowlist_hash, hash_allowlist_file as compute_allowlist_file_hash,
    parse_allowlist_file as parse_headroom_allowlist_file,
};

#[must_use]
pub fn read_headroom_session(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    pid: u32,
) -> Option<HeadroomSessionRecord> {
    let raw = fs
        .read_file_utf8(&sessions_dir.join(format!("{pid}.json")))
        .ok()
        .flatten()?;
    if raw.trim().is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(&raw).ok()?;
    HeadroomSessionRecord::from_json(&val)
}

/// Persists a launcher's headroom session entry.
///
/// # Errors
///
/// Propagates directory or write errors.
pub fn write_headroom_session(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    session: &HeadroomSessionRecord,
) -> io::Result<()> {
    fs.mkdirp(sessions_dir)?;
    let pretty = format!(
        "{}\n",
        agent_shim_core::config_store::json_pretty(&session.to_json())
    );
    fs.write_file_private(&sessions_dir.join(format!("{}.json", session.pid)), &pretty)
}

/// Idempotently removes a launcher's session entry.
pub fn remove_headroom_session(fs: &dyn DoorFs, sessions_dir: &Path, pid: u32) {
    let _ = fs.remove_recursive(&sessions_dir.join(format!("{pid}.json")));
}

/// Reads all valid session entries sorted by PID (`listSessions`), and none when there is no registry.
///
/// # Errors
///
/// Returns the filesystem error when the registry cannot be listed, which says nothing about whether a session is using the daemon.
pub fn list_headroom_sessions(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
) -> io::Result<Vec<HeadroomSessionRecord>> {
    let mut sessions = Vec::new();
    for name in fs.readdir(sessions_dir)? {
        if !name.ends_with(".json") {
            continue;
        }
        let Ok(Some(raw)) = fs.read_file_utf8(&sessions_dir.join(&name)) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(parsed) = HeadroomSessionRecord::from_json(&val) {
            sessions.push(parsed);
        }
    }
    sessions.sort_by_key(|s| s.pid);
    Ok(sessions)
}

/// Filters headroom sessions bound to `supervisor_pid`.
///
/// # Errors
///
/// As [`list_headroom_sessions`].
pub fn sessions_for_supervisor(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    supervisor_pid: u32,
) -> io::Result<Vec<HeadroomSessionRecord>> {
    let mut sessions = list_headroom_sessions(fs, sessions_dir)?;
    sessions.retain(|s| s.supervisor_pid == supervisor_pid);
    Ok(sessions)
}

/// Prunes dead launcher entries using zombie-aware `is_running`.
///
/// # Errors
///
/// As [`list_headroom_sessions`].
pub fn prune_dead_headroom_sessions(
    fs: &dyn DoorFs,
    sessions_dir: &Path,
    is_running: &dyn Fn(u32) -> bool,
) -> io::Result<Vec<u32>> {
    let mut removed = Vec::new();
    for session in list_headroom_sessions(fs, sessions_dir)? {
        if !is_running(session.pid) {
            remove_headroom_session(fs, sessions_dir, session.pid);
            removed.push(session.pid);
        }
    }
    Ok(removed)
}

/// Reads the exclusive start lock record (`readStartLock`).
#[must_use]
pub fn read_headroom_start_lock(fs: &dyn DoorFs, lock_file: &Path) -> Option<HeadroomLockRecord> {
    let raw = fs.read_file_utf8(lock_file).ok().flatten()?;
    if raw.trim().is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(&raw).ok()?;
    HeadroomLockRecord::from_json(&val)
}

/// Result of calling [`start_supervisor_under_lock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorStart {
    Spawned,
    Held,
    ClearedStaleLock,
}

impl SupervisorStart {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spawned => "spawned",
            Self::Held => "held",
            Self::ClearedStaleLock => "cleared-stale-lock",
        }
    }
}

/// Claims `headroom_lock_file` exclusively and spawns the supervisor when free, or clears dead locks
/// (`startSupervisorUnderLock`).
///
/// # Errors
///
/// Propagates directory creation or lock write errors.
pub fn start_supervisor_under_lock(
    paths: &LayoutPaths,
    holder_pid: u32,
    fs: &dyn DoorFs,
    now_ms: &dyn Fn() -> f64,
    is_running: &dyn Fn(u32) -> bool,
    spawn_supervisor: &dyn Fn(&LayoutPaths) -> io::Result<u32>,
) -> io::Result<SupervisorStart> {
    fs.mkdirp(Path::new(&paths.headroom_dir))?;
    let lock_path = Path::new(&paths.headroom_lock_file);
    let body = format!(
        "{}\n",
        HeadroomLockRecord {
            pid: holder_pid,
            at: now_ms(),
        }
        .to_json()
    );
    if fs.write_file_exclusive(lock_path, &body)? {
        spawn_supervisor(paths)?;
        return Ok(SupervisorStart::Spawned);
    }
    let lock = read_headroom_start_lock(fs, lock_path);
    if lock.is_none_or(|l| !is_running(l.pid)) {
        fs.remove_recursive(lock_path)?;
        return Ok(SupervisorStart::ClearedStaleLock);
    }
    Ok(SupervisorStart::Held)
}

/// Result of one [`HeadroomKeeper::tick`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadroomKeeperOutcome {
    Serving {
        rebound: Vec<u32>,
    },
    Idle,
    BackingOff {
        waiting: usize,
    },
    Starting {
        start: SupervisorStart,
        waiting: usize,
    },
}

/// Dependencies for [`HeadroomKeeper`].
pub struct HeadroomKeeperPorts {
    pub paths: LayoutPaths,
    pub own_pid: u32,
    pub fs: Arc<dyn DoorFs>,
    pub now_ms: NowMsFn,
    pub spawn_supervisor: SpawnSupervisorFn,
    pub running_among: RunningAmongFn,
    pub log: KeeperLogFn,
}

/// Keeps the headroom supervisor running whenever live launchers are registered against it,
/// and rebinds orphaned launcher session entries after a supervisor restart (`createHeadroomKeeper`).
pub struct HeadroomKeeper {
    deps: HeadroomKeeperPorts,
    last_attempt_at: Mutex<Option<f64>>,
}

impl fmt::Debug for HeadroomKeeper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeadroomKeeper")
            .field("own_pid", &self.deps.own_pid)
            .finish_non_exhaustive()
    }
}

impl HeadroomKeeper {
    #[must_use]
    pub fn new(deps: HeadroomKeeperPorts) -> Self {
        Self {
            deps,
            last_attempt_at: Mutex::new(None),
        }
    }

    fn release_own_lock(&self) {
        let lock_path = Path::new(&self.deps.paths.headroom_lock_file);
        if read_headroom_start_lock(self.deps.fs.as_ref(), lock_path)
            .is_some_and(|l| l.pid == self.deps.own_pid)
        {
            let _ = self.deps.fs.remove_recursive(lock_path);
        }
    }

    /// Evaluates headroom supervisor health and orphaned sessions against a single PID liveness snapshot.
    pub async fn tick(&self) -> HeadroomKeeperOutcome {
        let files = HeadroomStateFiles {
            state_file: PathBuf::from(&self.deps.paths.headroom_state_file),
            legacy_state_file: PathBuf::from(&self.deps.paths.headroom_legacy_state_file),
        };
        let sessions_dir = Path::new(&self.deps.paths.headroom_sessions_dir);
        // A registry that cannot be listed asks for no daemon until the next tick reads it.
        let sessions =
            list_headroom_sessions(self.deps.fs.as_ref(), sessions_dir).unwrap_or_default();

        let mut asked = BTreeSet::new();
        if let Some(pid) = read_headroom_state(self.deps.fs.as_ref(), &files.state_file)
            .and_then(|s| s.supervisor_pid)
        {
            asked.insert(pid);
        }
        if let Some(pid) = read_headroom_state(self.deps.fs.as_ref(), &files.legacy_state_file)
            .and_then(|s| s.supervisor_pid)
        {
            asked.insert(pid);
        }
        if let Some(lock) = read_headroom_start_lock(
            self.deps.fs.as_ref(),
            Path::new(&self.deps.paths.headroom_lock_file),
        ) {
            asked.insert(lock.pid);
        }
        for s in &sessions {
            asked.insert(s.pid);
            asked.insert(s.supervisor_pid);
        }

        let running = (self.deps.running_among)(asked.iter().copied().collect()).await;
        let is_running = |pid: u32| !asked.contains(&pid) || running.contains(&pid);

        let state = resolve_serving_headroom_state(self.deps.fs.as_ref(), &files, &is_running)
            .map(|s| s.state);
        let supervisor_pid = state.and_then(|s| s.supervisor_pid);
        let orphans: Vec<HeadroomSessionRecord> = sessions
            .into_iter()
            .filter(|s| is_running(s.pid) && !is_running(s.supervisor_pid))
            .collect();

        if let Some(sup_pid) = supervisor_pid
            && is_running(sup_pid)
        {
            if let Ok(mut guard) = self.last_attempt_at.lock() {
                *guard = None;
            }
            self.release_own_lock();
            let mut rebound = Vec::with_capacity(orphans.len());
            for mut orphan in orphans {
                orphan.supervisor_pid = sup_pid;
                if write_headroom_session(self.deps.fs.as_ref(), sessions_dir, &orphan).is_ok() {
                    rebound.push(orphan.pid);
                }
            }
            if !rebound.is_empty() {
                (self.deps.log)(&format!(
                    "front door: re-registered {} launcher(s) against headroom supervisor {sup_pid}",
                    rebound.len()
                ));
            }
            return HeadroomKeeperOutcome::Serving { rebound };
        }

        if orphans.is_empty() {
            return HeadroomKeeperOutcome::Idle;
        }
        let now = (self.deps.now_ms)();
        if let Ok(guard) = self.last_attempt_at.lock()
            && let Some(prev) = *guard
            && now - prev < HEADROOM_START_TIMEOUT_MS
        {
            return HeadroomKeeperOutcome::BackingOff {
                waiting: orphans.len(),
            };
        }

        self.release_own_lock();
        if let Ok(mut guard) = self.last_attempt_at.lock() {
            *guard = Some(now);
        }
        let start = start_supervisor_under_lock(
            &self.deps.paths,
            self.deps.own_pid,
            self.deps.fs.as_ref(),
            self.deps.now_ms.as_ref(),
            &is_running,
            self.deps.spawn_supervisor.as_ref(),
        )
        .unwrap_or(SupervisorStart::Held);
        (self.deps.log)(&format!(
            "front door: headroom supervisor is not running and {} launcher(s) are registered against it ({})",
            orphans.len(),
            start.as_str()
        ));
        HeadroomKeeperOutcome::Starting {
            start,
            waiting: orphans.len(),
        }
    }
}

// ===========================================================================
// 6. Expiring quota tracker
// ===========================================================================

/// Window category for [`QuotaExpiringEvent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaExpiringWindow {
    FiveHour,
    SevenDay,
}

impl QuotaExpiringWindow {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FiveHour => "fiveHour",
            Self::SevenDay => "sevenDay",
        }
    }

    #[must_use]
    pub fn span_ms(self) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        match self {
            Self::FiveHour => FIVE_HOUR_WINDOW_MS as f64,
            Self::SevenDay => SEVEN_DAY_WINDOW_MS as f64,
        }
    }
}

/// Published once when an identity's unspent quota window enters its final `1/30` span.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaExpiringEvent {
    pub id: String,
    pub name: Option<String>,
    pub provider: String,
    pub window: QuotaExpiringWindow,
    pub utilization: f64,
    pub resets_at: String,
    pub observed_at: f64,
}

impl QuotaExpiringEvent {
    /// Serializes this event matching `QuotaExpiringEventSchema`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        if let Some(ref name) = self.name {
            obj.insert("name".to_owned(), Value::String(name.clone()));
        }
        obj.insert("provider".to_owned(), Value::String(self.provider.clone()));
        obj.insert(
            "window".to_owned(),
            Value::String(self.window.as_str().to_owned()),
        );
        obj.insert("utilization".to_owned(), json!(self.utilization));
        obj.insert("resetsAt".to_owned(), Value::String(self.resets_at.clone()));
        obj.insert("observedAt".to_owned(), json!(self.observed_at));
        Value::Object(obj)
    }
}

/// Tracks latest per-identity snapshots and emits deduplicated expiring-quota events per window reset.
#[derive(Clone, Debug, Default)]
pub struct QuotaExpiringTracker {
    latest: BTreeMap<String, UsageSnapshot>,
    announced: BTreeSet<String>,
}

impl QuotaExpiringTracker {
    #[must_use]
    pub fn new(seed: &[UsageSnapshot]) -> Self {
        let mut latest = BTreeMap::new();
        for snap in seed {
            latest.insert(snap.identity.clone(), snap.clone());
        }
        Self {
            latest,
            announced: BTreeSet::new(),
        }
    }

    pub fn on_snapshot(&mut self, snapshot: &UsageSnapshot) {
        self.latest
            .insert(snapshot.identity.clone(), snapshot.clone());
    }

    /// Scans all tracked windows against `now_ms` and returns newly triggered events.
    pub fn check(
        &mut self,
        now_ms: f64,
        name_of: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<QuotaExpiringEvent> {
        let mut emitted = Vec::new();
        for (id, snapshot) in &self.latest {
            for (provider, state) in &snapshot.providers {
                let Some(unified) = state.rate_limit.as_ref().and_then(|r| r.unified.as_ref())
                else {
                    continue;
                };
                let candidates = [
                    (QuotaExpiringWindow::FiveHour, unified.five_hour.as_ref()),
                    (QuotaExpiringWindow::SevenDay, unified.seven_day.as_ref()),
                ];
                for (window, win_opt) in candidates {
                    let Some(w) = win_opt else {
                        continue;
                    };
                    let Some(utilization) = w.utilization else {
                        continue;
                    };
                    let Some(resets_at_ms) = w.resets_at.as_deref().and_then(parse_iso_ms) else {
                        continue;
                    };
                    if utilization >= 1.0
                        || resets_at_ms <= now_ms
                        || (resets_at_ms - now_ms)
                            >= window.span_ms() * QUOTA_EXPIRING_WINDOW_FRACTION
                    {
                        continue;
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    let reset_key = resets_at_ms as i64;
                    let key = format!("{id}:{provider}:{}:{reset_key}", window.as_str());
                    if !self.announced.insert(key) {
                        continue;
                    }
                    emitted.push(QuotaExpiringEvent {
                        id: id.clone(),
                        name: name_of(id),
                        provider: provider.clone(),
                        window,
                        utilization,
                        resets_at: current_iso(resets_at_ms),
                        observed_at: now_ms,
                    });
                }
            }
        }
        emitted
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use agent_shim_core::usage::windows::ProviderUsageState;

    use super::*;
    use crate::state::{FileFingerprint, RealDoorFs};

    #[derive(Default)]
    struct MemFs {
        files: Mutex<BTreeMap<PathBuf, String>>,
        unreadable: Mutex<BTreeSet<PathBuf>>,
    }

    impl DoorFs for MemFs {
        fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
            if self.unreadable.lock().expect("lock").contains(path) {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "EACCES"));
            }
            Ok(self.files.lock().expect("lock").get(path).cloned())
        }

        fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
            self.files
                .lock()
                .expect("lock")
                .insert(path.to_path_buf(), content.to_owned());
            Ok(())
        }

        fn write_file_exclusive(&self, path: &Path, content: &str) -> io::Result<bool> {
            let mut map = self.files.lock().expect("lock");
            if map.contains_key(path) {
                return Ok(false);
            }
            map.insert(path.to_path_buf(), content.to_owned());
            Ok(true)
        }

        fn mkdirp(&self, _dir: &Path) -> io::Result<()> {
            Ok(())
        }

        fn mkdir_private(&self, _dir: &Path) -> io::Result<()> {
            Ok(())
        }

        fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
            let map = self.files.lock().expect("lock");
            let mut names = BTreeSet::new();
            for p in map.keys() {
                if let Ok(rel) = p.strip_prefix(dir)
                    && let Some(first) = rel.iter().next()
                {
                    names.insert(first.to_string_lossy().into_owned());
                }
            }
            Ok(names.into_iter().collect())
        }

        fn remove_recursive(&self, path: &Path) -> io::Result<()> {
            let mut map = self.files.lock().expect("lock");
            map.retain(|k, _| k != path && !k.starts_with(path));
            Ok(())
        }

        fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>> {
            Ok(self
                .files
                .lock()
                .expect("lock")
                .get(path)
                .map(|s| FileFingerprint {
                    mtime_ms: 1_000,
                    size_bytes: s.len() as u64,
                }))
        }

        fn is_dir(&self, _path: &Path) -> bool {
            false
        }
    }

    type StubHttpHandler = Arc<
        dyn Fn(&str, &BTreeMap<String, String>, Method, Option<&str>) -> QuotaHttpResponse
            + Send
            + Sync,
    >;

    struct StubQuotaHttp {
        handler: StubHttpHandler,
    }

    impl QuotaHttpGet for StubQuotaHttp {
        fn request<'a>(
            &'a self,
            url: &'a str,
            headers: BTreeMap<String, String>,
            _timeout: Duration,
            method: Method,
            body: Option<String>,
        ) -> Pin<Box<dyn Future<Output = Result<QuotaHttpResponse, String>> + Send + 'a>> {
            let handler = Arc::clone(&self.handler);
            Box::pin(async move {
                tokio::task::yield_now().await;
                Ok((handler)(url, &headers, method, body.as_deref()))
            })
        }
    }

    fn temp_dir_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "agent-shim-door-keepers-{tag}-{}-{id}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn quota_adapters_and_refresher_coalesce_and_record() {
        let http: Arc<dyn QuotaHttpGet> = Arc::new(StubQuotaHttp {
            handler: Arc::new(|url, headers, _, _| {
                if url == ZAI_QUOTA_URL {
                    assert_eq!(
                        headers.get("authorization").map(String::as_str),
                        Some("raw-zai-key")
                    );
                    QuotaHttpResponse {
                        status: 200,
                        text: json!({
                            "success": true,
                            "data": {
                                "level": "pro",
                                "limits": [
                                    { "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 42, "nextResetTime": 1_800_000_000_000_i64 }
                                ]
                            }
                        })
                        .to_string(),
                    }
                } else if url == OPENROUTER_KEY_URL {
                    QuotaHttpResponse {
                        status: 200,
                        text: json!({
                            "data": {
                                "limit": 10.0,
                                "limit_remaining": 4.0,
                                "limit_reset": "daily",
                                "is_free_tier": true
                            }
                        })
                        .to_string(),
                    }
                } else {
                    QuotaHttpResponse {
                        status: 403,
                        text: "forbidden".to_owned(),
                    }
                }
            }),
        });

        let zai = adapter_for("https://api.z.ai/v1").expect("zai");
        let zai_quota = zai
            .fetch("raw-zai-key", http.as_ref(), 1_700_000_000_000.0)
            .await
            .expect("zai fetch");
        assert_eq!(zai_quota.source, "z.ai");
        assert_eq!(zai_quota.windows[0].measures, "tokens");
        assert_eq!(zai_quota.windows[0].period_ms, Some(18_000_000));
        assert!((quota_freshness_ms(&zai_quota) - 180_000.0).abs() < 1.0);

        let or_kind = adapter_for("https://openrouter.ai/api/v1").expect("or");
        let or_quota = or_kind
            .fetch("or-key", http.as_ref(), 1_700_000_000_000.0)
            .await
            .expect("or fetch");
        assert_eq!(or_quota.level.as_deref(), Some("free"));
        assert_eq!(or_quota.windows.len(), 1);
        assert_eq!(or_quota.windows[0].measures, "key-credits");

        let stored: Arc<std::sync::Mutex<Option<ProviderQuota>>> =
            Arc::new(std::sync::Mutex::new(None));
        let stored_read = Arc::clone(&stored);
        let stored_write = Arc::clone(&stored);
        let recorded = Arc::new(AtomicUsize::new(0));
        let rec_clone = Arc::clone(&recorded);
        let refresher = QuotaRefresher::new(QuotaRefresherDeps {
            lookup: Arc::new(|_| {
                Ok(Some(QuotaProviderLookup {
                    base_url: "https://api.z.ai/v1".to_owned(),
                    api_key: Arc::new(|| Box::pin(async { Ok("raw-zai-key".to_owned()) })),
                }))
            }),
            http: Arc::clone(&http),
            read_quota: Arc::new(move |_, _| Ok(stored_read.lock().expect("lock").clone())),
            record: Arc::new(move |_, _, quota| {
                rec_clone.fetch_add(1, Ordering::Relaxed);
                *stored_write.lock().expect("lock") = Some(quota);
                Ok(true)
            }),
            now_ms: Arc::new(|| 1_700_000_000_000.0),
            log: Arc::new(|_| {}),
        });
        let (a, b) = tokio::join!(
            refresher.refresh("id1", "zai", false),
            refresher.refresh("id1", "zai", false)
        );
        assert!(matches!(a, QuotaRefreshOutcome::Refreshed(_)));
        assert!(matches!(b, QuotaRefreshOutcome::Refreshed(_)));
        assert_eq!(recorded.load(Ordering::Relaxed), 1);
        let c = refresher.refresh("id1", "zai", false).await;
        assert!(matches!(c, QuotaRefreshOutcome::Fresh));
        assert_eq!(recorded.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn anthropic_refresher_and_window_and_job_keepers() {
        let mem = Arc::new(MemFs::default());
        let root = temp_dir_root("keepers");
        let paths = LayoutPaths::build(&root.to_string_lossy());
        let now = Arc::new(AtomicU64::new(1_700_000_000_000));

        // Window keeper: first run arms; second run after an anchor opens when no 5h window open.
        let opened = Arc::new(AtomicUsize::new(0));
        let opened_clone = Arc::clone(&opened);
        let stamp_path = PathBuf::from(&paths.usage_anchors_file);
        let mut unified_map = BTreeMap::new();
        unified_map.insert(
            ANTHROPIC_PROVIDER.to_owned(),
            ProviderUsageState {
                rate_limit: Some(RateLimitState {
                    observed_at: current_iso(1_700_000_000_000.0),
                    headers: BTreeMap::new(),
                    unified: Some(UnifiedRateLimit {
                        status: None,
                        five_hour: Some(QuotaWindow {
                            utilization: Some(0.0),
                            resets_at: None,
                            status: None,
                            grace_utilization: None,
                        }),
                        seven_day: None,
                        seven_day_overage_included: None,
                        representative_claim: None,
                        reset_at: None,
                        overage_status: None,
                        overage_utilization: None,
                        overage_resets_at: None,
                        overage_disabled_reason: None,
                        overage_in_use: None,
                        extra_usage_spend: None,
                        fallback_available: None,
                    }),
                    plan_windows_unavailable_at: None,
                }),
                ..ProviderUsageState::default()
            },
        );
        let snap = UsageSnapshot {
            identity: "id1".to_owned(),
            updated_at: current_iso(1_700_000_000_000.0),
            account: None,
            providers: unified_map,
        };
        let now_ref = Arc::clone(&now);
        let wk_ports = WindowKeeperPorts {
            fs: Arc::clone(&mem) as Arc<dyn DoorFs>,
            stamps_file: stamp_path.clone(),
            now_ms: Arc::new(move || now_ref.load(Ordering::Relaxed) as f64),
            time_zone: "UTC".to_owned(),
            anchored: Arc::new(|| {
                vec![AnchoredIdentity {
                    id: "id1".to_owned(),
                    identity: "alice".to_owned(),
                    anchors: vec![Anchor {
                        days: vec!["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
                            .into_iter()
                            .map(str::to_owned)
                            .collect(),
                        time: "00:00".to_owned(),
                        time_zone: Some("UTC".to_owned()),
                    }],
                }]
            }),
            snapshot: Arc::new(move |_| Some(snap.clone())),
            open: Arc::new(move |_| {
                let opened = Arc::clone(&opened_clone);
                Box::pin(async move {
                    opened.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })
            }),
            log: Arc::new(|_| {}),
        };
        let first = run_window_keeper(&wk_ports).await;
        assert_eq!(first[0].status, WindowKeeperStatus::Armed);
        assert_eq!(opened.load(Ordering::Relaxed), 0);

        // Step clock across midnight UTC (next anchor).
        let day_ms = 86_400_000_u64;
        now.store(
            ((now.load(Ordering::Relaxed) / day_ms) + 2) * day_ms + 60_000,
            Ordering::Relaxed,
        );
        let second = run_window_keeper(&wk_ports).await;
        assert_eq!(second[0].status, WindowKeeperStatus::Opened);
        assert_eq!(opened.load(Ordering::Relaxed), 1);

        // Expiring quota tracker fires once per window reset instant.
        let five_h_reset = 1_700_000_500_000.0;
        let now_exp = 1_700_000_000_000.0;
        let mut exp_map = BTreeMap::new();
        exp_map.insert(
            ANTHROPIC_PROVIDER.to_owned(),
            ProviderUsageState {
                rate_limit: Some(RateLimitState {
                    observed_at: current_iso(now_exp),
                    headers: BTreeMap::new(),
                    unified: Some(UnifiedRateLimit {
                        status: None,
                        five_hour: Some(QuotaWindow {
                            utilization: Some(0.4),
                            resets_at: Some(current_iso(five_h_reset)),
                            status: None,
                            grace_utilization: None,
                        }),
                        seven_day: None,
                        seven_day_overage_included: None,
                        representative_claim: None,
                        reset_at: None,
                        overage_status: None,
                        overage_utilization: None,
                        overage_resets_at: None,
                        overage_disabled_reason: None,
                        overage_in_use: None,
                        extra_usage_spend: None,
                        fallback_available: None,
                    }),
                    plan_windows_unavailable_at: None,
                }),
                ..ProviderUsageState::default()
            },
        );
        let mut tracker = QuotaExpiringTracker::new(&[UsageSnapshot {
            identity: "id1".to_owned(),
            updated_at: current_iso(now_exp),
            account: None,
            providers: exp_map,
        }]);
        let ev1 = tracker.check(now_exp, &|_| Some("alice".to_owned()));
        assert_eq!(ev1.len(), 1);
        assert_eq!(ev1[0].name.as_deref(), Some("alice"));
        let ev2 = tracker.check(now_exp + 1_000.0, &|_| Some("alice".to_owned()));
        assert!(ev2.is_empty());

        let _ = std::fs::remove_dir_all(&root);
        let _ = RealDoorFs;
    }

    #[tokio::test]
    async fn headroom_keeper_starts_rebinds_and_catalogue_keeper_refreshes() {
        let mem = Arc::new(MemFs::default());
        let root = temp_dir_root("hk");
        let paths = LayoutPaths::build(&root.to_string_lossy());
        write_headroom_session(
            mem.as_ref(),
            Path::new(&paths.headroom_sessions_dir),
            &HeadroomSessionRecord {
                pid: 200,
                started_at: 100.0,
                supervisor_pid: 99,
            },
        )
        .expect("write session");
        let spawned = Arc::new(AtomicUsize::new(0));
        let spawned_clone = Arc::clone(&spawned);
        let keeper = HeadroomKeeper::new(HeadroomKeeperPorts {
            paths: paths.clone(),
            own_pid: 500,
            fs: Arc::clone(&mem) as Arc<dyn DoorFs>,
            now_ms: Arc::new(|| 1_000_000.0),
            spawn_supervisor: Arc::new(move |_| {
                spawned_clone.fetch_add(1, Ordering::Relaxed);
                Ok(777)
            }),
            running_among: Arc::new(|_| {
                Box::pin(async move {
                    let mut live = BTreeSet::new();
                    live.insert(200);
                    live
                })
            }),
            log: Arc::new(|_| {}),
        });
        let outcome = keeper.tick().await;
        assert_eq!(
            outcome,
            HeadroomKeeperOutcome::Starting {
                start: SupervisorStart::Spawned,
                waiting: 1
            }
        );
        assert_eq!(spawned.load(Ordering::Relaxed), 1);

        // Now simulate live supervisor 777 taking over: orphan 200 gets rebound.
        write_headroom_state(
            mem.as_ref(),
            Path::new(&paths.headroom_state_file),
            &HeadroomStateRecord {
                supervisor_pid: Some(777),
                ..HeadroomStateRecord::default()
            },
        )
        .expect("write state");
        let keeper2 = HeadroomKeeper::new(HeadroomKeeperPorts {
            paths: paths.clone(),
            own_pid: 500,
            fs: Arc::clone(&mem) as Arc<dyn DoorFs>,
            now_ms: Arc::new(|| 1_000_500.0),
            spawn_supervisor: Arc::new(|_| Ok(777)),
            running_among: Arc::new(|_| {
                Box::pin(async move {
                    let mut live = BTreeSet::new();
                    live.insert(200);
                    live.insert(777);
                    live
                })
            }),
            log: Arc::new(|_| {}),
        });
        assert_eq!(
            keeper2.tick().await,
            HeadroomKeeperOutcome::Serving { rebound: vec![200] }
        );

        // Redirected failure detection test.
        let owner = CatalogueOwner {
            pid: 500,
            generation: "11111111-1111-4111-8111-111111111111".to_owned(),
        };
        let pub_fn = catalogue_status_publisher(
            Arc::clone(&mem) as Arc<dyn DoorFs>,
            paths.clone(),
            owner.clone(),
            Arc::new(|| 5_000.0),
        );
        pub_fn(
            "spark",
            CatalogueRunStatus::Failed,
            None,
            Some("status 302, a redirect, which is not followed"),
            &CatalogueFailureMeta {
                redirected: true,
                settings: Some("abc".to_owned()),
            },
        )
        .expect("publish");
        assert!(
            read_catalogue_failure(Arc::clone(&mem) as Arc<dyn DoorFs>, &paths, &owner, "spark")
                .is_some_and(|r| r.redirected)
        );
    }
}
