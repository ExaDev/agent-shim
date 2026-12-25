//! Full front door daemon assembly, production adapters, report builders, background keepers,
//! and supervisor runtime (`src/frontdoor/{commands,assembly,server,connect}.ts`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_shim_claude_print::abort::AbortHandle;
use agent_shim_claude_print::operations::{open_window, probe_usage, run_job};
use agent_shim_claude_print::session::ClaudePrintLaunch;
use agent_shim_core::agents::read::{AgentDirEntry, AgentFs, SessionSummary};
use agent_shim_core::agents::sessions::{
    IdentityStoreInput, SessionView, collect_session_list, show_session,
};
use agent_shim_core::check_report::{
    BaseUrlProbe, CheckBorrowedLogin, CheckCredentialCacheEnv, CheckProviderInput, CheckReport,
    CommandRunPort, CommandRunResult, PoolPickReport, RunCheckParams,
    default_classification_defaults, run_check,
};
use agent_shim_core::claude_shim::{
    ShimFs, ShimLinkError, find_path_shadow, is_own_binary, read_claude_shim_state,
};
use agent_shim_core::config_store::ConfigFs;
use agent_shim_core::credentials::cache::FileCredentialCache;
use agent_shim_core::credentials::lending::{ConnectorOwnersMemo, LenderLoginPort};
use agent_shim_core::doctor::checks::{
    DoctorFarmLinksInput, FrontDoorListenerReading as DoctorFrontDoorListenerReading,
    FrontDoorSessionSummary as DoctorFrontDoorSessionSummary, FrontDoorSupervisorListing,
};
use agent_shim_core::doctor::report::{
    DoctorBinaryDiscovery, DoctorClaudeShimInput, DoctorConfigProfileInput, DoctorFileInput,
    DoctorFrontDoorInput, DoctorHeadroomInput, DoctorIdentityInput, DoctorIdentityRecordsInput,
    DoctorPathResolution, DoctorProviderInput, DoctorReport, RunDoctorParams, run_doctor,
};
use agent_shim_core::identity_records::{
    NameRead, RecordsPort, identity_id_in, read_identity_records,
};
use agent_shim_core::identity_rename::journal::{list_rename_journals, read_name_rename_records};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::decide::{EntryFact, EntryFacts};
use agent_shim_core::resolve::extends::ProfileSource;
use agent_shim_core::resolve::walk::{CascadeInput, ConfigSource, DirectoryLevel};
use agent_shim_core::selection::{Observation, ObservedRecord, observation_of};
use agent_shim_core::selectors::Lookup;
use agent_shim_core::stores::directory_rules::list_directory_rules;
use agent_shim_core::stores::identities::{
    grants_from_value, list_identities, list_identity_directories, read_active_identity,
    read_identity, read_identity_by_id,
};
use agent_shim_core::stores::jobs::list_jobs;
use agent_shim_core::stores::pools::read_pools;
use agent_shim_core::stores::profiles::{list_profiles, read_profile};
use agent_shim_core::stores::providers::{
    canonical_provider_name, list_providers, read_provider, read_provider_aliases,
};
use agent_shim_core::stores::read_global_config;
use agent_shim_core::stores::route_overrides::{
    RouteOverridesRead, read_canonical_route_overrides,
};
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::pool_pick::{
    PoolDefinition, RankPoolGraphInput, rank_pool_graph, read_sticky_pick,
};
use agent_shim_core::usage::store::{
    AccountMetadataError, UsageStore, list_usage_snapshots, read_account_metadata_strict,
    read_recent_usage_records, read_usage_snapshot,
};
use agent_shim_core::usage::windows::{
    AccountMetadata, ProviderQuota, RateLimitState, RequestOutcome, UsageRecord, UsageSnapshot,
};
use agent_shim_core::version_discovery::{
    VersionsDirEntry, discover_claude_binary, installed_versions,
};
use agent_shim_host::anchor::parse_anchor;
use agent_shim_host::{is_time_zone, parse_url};
use agent_shim_net::connect::{
    CONNECT_INTERCEPT_HOST, CONNECT_INTERCEPT_HOSTS, CONNECT_TAP_HOSTS, ConnectLimits,
    ConnectLocalSurface, ConnectServerConfig, ConnectServerHandle, LocalSurfaceOutcome,
    RewriteForwardedFn, ServeRoutedFn, start_connect_server,
};
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::{DnsConfig, DoorLookup};
use agent_shim_net::http_client::{BoxBody, HttpTarget, ListenSource, PooledHttpClient};
use agent_shim_net::http_server::{HttpServerHandler, random_uuid_v4, start_http_server};
use agent_shim_net::x509::{FsCaStore, LeafCache, ensure_ca, generate_ca, now_unix_secs};
use http::Request;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};

use crate::antigravity::CachedAntigravityQuotaSource;
use crate::capture::{append_door_log, capture_from_env, declare_this_process_the_front_door};
use crate::codex::{
    CodexAuthFs, CodexCliAuthPorts, CodexCliAuthStore, CodexProviderLookup, CodexRoutePorts,
    CodexUpstreamPorts, PooledUpstreamFetch, RealCodexAuthFs, SiwcPorts, SiwcStore, UpstreamFetch,
    run_siwc_logout,
};
use crate::control_api::{
    AgentTreeSessionItem, BoxFuture, DoorApiDeps, DoorApiError, RcControlDeps, RcRuntimePort,
    UpdateCheckError, create_door_api_surface, create_rc_control_surface,
};
use crate::custody::CredentialCustody;
use crate::ensure::FRONTDOOR_START_TIMEOUT_MS;
use crate::events::{
    DoorEventHub, DoorEventPublisher, DoorHealthPublisher, DoorListenerKind, IdentityNameLookup,
    LaunchEventPublisher, QuotaExpiringPublisher, RcEventFanout, RcSessionEventLog,
    USAGE_EVENT_SOURCE, rc_fanout_on_door_hub, usage_change_event_of,
};
use crate::handover::{HANDOVER_SOCKET_ENV, HandoverFds, predecessor_from_env};
use crate::headroom_routing::{
    HeadroomDecision, RealHeadroomSocketTrust, RoutingSettingReader, empty_routing_setting,
    verify_headroom_socket,
};
use crate::keepers::{
    AnchoredIdentity, AnthropicUsageProbeFn, AnthropicUsageRefresher, AnthropicUsageRefresherDeps,
    CatalogueKeeper, CatalogueKeeperDeps, CatalogueOwner, HeadroomKeeper, HeadroomKeeperPorts,
    JobKeeperPorts, JobRunnerFn, JobTargetDef, NamedJob, QuotaRefresher, QuotaRefresherDeps,
    RefreshCatalogueDeps, UpstreamQuotaHttp, WindowKeeperPorts, WindowOpenerFn,
    catalogue_status_publisher, create_provider_lookup, keeper_catalogue_readers,
    read_headroom_state, refresh_provider_catalogue, run_jobs, run_window_keeper,
};
use crate::lending::{
    ArtifactLender, ArtifactLendingDeps, ConnectorListMergeDeps, ConnectorProxyAuthDeps,
    DoorLenderLoginPort, FetchArtifactHttp, IdentitiesFn, LendingIdentity, SharedConnectorOwners,
    ToolSurfaceAuthDeps, artifact_authorization_rewriter, compose_rewrite_forwarded,
    connector_http_get_from_fetch, connector_proxy_authorization_rewriter,
    create_lender_connector_id_lookup, parse_tool_logins, tool_surface_authorization_rewriter,
    wired_lend_web_search, wired_merge_connector_list,
};
use crate::listeners::{FrontDoorListenerHandle, build_frontdoor_http_handler};
use crate::pipeline::{DoorPipelineDeps, create_door_pipelines, serve_routed};
use crate::provider_route::{
    CachingCatalogueModels, DoorConfigFs, MainLoopRouteRecord, ModelsForFn, ObservationOfFn,
    ProviderRouteResolverDeps, RealAsyncCredentialPort, SelectorStateLookup,
    SharedCredentialResolver, UsageSnapshotOfFn, catalogue_fetch_from_upstream,
    create_provider_route_resolver, refusing_local_state_faults,
};
use crate::rc_client_page::create_rc_client_page;
use crate::rc_mirror::{
    RealRcSelfHostConfig, RealRcSelfHostHandle, RealRcTapMirror, create_real_rc_self_host_surface,
    create_real_rc_tap_mirror,
};
use crate::rc_self_host::{LocalServeOutcome, RcSelfHostSurface, rc_self_host_from_env};
use crate::rc_session_commands::{
    LiveRcRuntime, RcLocalLookupFn, RcSelfHostCommandDeps, RcSessionCommandDeps, RcSessionCommands,
    RcSessionStringResolver,
};
use crate::rc_sessions::{
    FsRcCredentialStore, RcCredentialStore, RcLiveUsage, RcSessionRegistryReader, RcSessionTracker,
    RcTrackerConfig, RealRcSessionRegistryFs, rc_observing_resolver, rc_registry_identities_of,
};
use crate::rc_stream::{
    LateRcStreamDial, RC_PRESENCE_INTERVAL_MS, RcStreamDial, RcStreamHub, RcStreamHubConfig,
    RealRcStreamDial,
};
use crate::rc_writes::{LateRcEventDial, RcDialTarget, RcEventDial, RealRcEventDial};
use crate::real_port::{
    RealDoorKeychainPort, own_executable, read_front_door_listeners,
    real_front_door_listener_probes, real_is_process_running, real_running_among, send_kill_signal,
    start_replacement_door,
};
#[cfg(unix)]
use crate::replacement::{
    DoorExitFacts, already_handing_over_line, already_retiring_line, exit_now_line, handover_line,
    retire_line,
};
use crate::state::{
    DoorFs, FrontDoorLaunch, FsMainLoopRouteStore, RealDoorFs, read_front_door_state,
};
#[cfg(unix)]
use crate::state::{FRONT_DOOR_PROTOCOL, list_front_door_sessions};
use crate::supervisor::{
    DoorHealthSink, FrontDoorSupervisorPorts, HandoverHooks, OwnExecutableStat, RespawnChain,
    RunFrontDoorSupervisorOptions, StartListenerFn, run_front_door_supervisor,
    watched_install_entry,
};
use crate::usage_middleware::{UsageMiddlewareDeps, create_usage_middleware};
use crate::watchdog::{
    DOOR_AWAIT_PID_ENV, DOOR_RESPAWN_DELAY_ENV, DOOR_RESPAWN_GENERATION_ENV, DoorWatchdog,
    MachineLoadReading, WatchdogConfig,
};

/// Maximum historical usage records held in memory for pool target selection (`src/selection/targetStore.ts`).
pub const TARGET_OBSERVATION_LOOKBACK: usize = 500;
const ANTHROPIC_ORIGIN: &str = "https://api.anthropic.com";
const FRONTDOOR_TRANSPARENT_ENV: &str = "AGENT_SHIM_FRONTDOOR_TRANSPARENT";
const CATALOGUE_TICK_INTERVAL: Duration = Duration::from_secs(60);
const WINDOW_KEEPER_INTERVAL: Duration = Duration::from_secs(60);
const JOB_KEEPER_INTERVAL: Duration = Duration::from_secs(60);
const HEADROOM_KEEPER_INTERVAL: Duration = Duration::from_secs(5);
const QUOTA_EXPIRY_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_IDLE_SHUTDOWN_MINUTES: u64 = 15;
const CODEX_HOME_NAME: &str = "codex-home";

const fn door_host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    }
}

/// Injectable `checkForUpdate` callback type for [`FrontDoorRuntimeHooks`].
pub type CheckForUpdateFn =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Value, UpdateCheckError>> + Send + Sync>;

/// Injectable `resolveLaunch` callback type for [`FrontDoorRuntimeHooks`].
pub type ResolveLaunchFn = Arc<
    dyn Fn(
            String,
            Vec<String>,
            BTreeMap<String, String>,
        ) -> BoxFuture<'static, Result<Value, DoorApiError>>
        + Send
        + Sync,
>;

/// Injectable headroom supervisor spawner for [`HeadroomKeeperPorts`].
pub type SpawnHeadroomSupervisorFn = crate::keepers::SpawnSupervisorFn;

/// Optional override mapping an upstream HTTPS hostname (e.g. `api.anthropic.com`) to a custom [`HttpTarget`].
pub type UpstreamForFn = Arc<dyn Fn(&str) -> HttpTarget + Send + Sync>;

// ---------------------------------------------------------------------------
// Process env scrubbing & timing helpers
// ---------------------------------------------------------------------------

/// Strips internal handover and respawn supervisor env vars from an owned env map without mutating
/// process-global state (safe under `#![forbid(unsafe_code)]`).
#[must_use]
pub fn scrub_supervisor_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut cleaned = env.clone();
    cleaned.remove(DOOR_AWAIT_PID_ENV);
    cleaned.remove(DOOR_RESPAWN_GENERATION_ENV);
    cleaned.remove(DOOR_RESPAWN_DELAY_ENV);
    cleaned.remove(HANDOVER_SOCKET_ENV);
    cleaned
}

fn current_process_env_map() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

fn parse_u32_env(env: &BTreeMap<String, String>, key: &str) -> Option<u32> {
    env.get(key)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
}

fn parse_u64_env(env: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    env.get(key).and_then(|v| v.trim().parse::<u64>().ok())
}

fn now_epoch_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[allow(clippy::cast_precision_loss)]
fn now_epoch_ms_f64() -> f64 {
    now_epoch_ms_u64() as f64
}

fn real_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn stat_own_executable() -> Option<OwnExecutableStat> {
    let entry = watched_install_entry(&own_executable().ok()?, Path::exists);
    let meta = std::fs::metadata(entry)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    let size = meta.len();
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0_u64, 0_u64);
    Some(OwnExecutableStat {
        dev,
        ino,
        size,
        mtime_ms,
    })
}

// ---------------------------------------------------------------------------
// Core trait adapters over OS filesystem
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct StdCorePorts;

impl AgentFs for StdCorePorts {
    fn read_dir_entries(&self, dir: &Path) -> Result<Vec<AgentDirEntry>, String> {
        let rd = match std::fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.to_string()),
        };
        let mut out = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let meta = std::fs::metadata(&path);
            let is_dir = meta.as_ref().is_ok_and(std::fs::Metadata::is_dir);
            let is_file = meta.as_ref().is_ok_and(std::fs::Metadata::is_file);
            out.push(AgentDirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_file,
                is_dir,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String> {
        match std::fs::read_to_string(path) {
            Ok(s) => Ok(Some(s)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn mtime_ms(&self, path: &Path) -> Option<f64> {
        std::fs::symlink_metadata(path)
            .ok()?
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs_f64() * 1000.0)
    }

    fn realpath(&self, path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }
}

impl RecordsPort for StdCorePorts {
    fn readdir(&self, directory: &str) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(directory) else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for entry in rd.flatten() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        names
    }

    fn read_name(&self, identity_json: &str) -> NameRead {
        match std::fs::read_to_string(identity_json) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
            {
                Some(name) if !name.is_empty() => NameRead::Name(name),
                _ => NameRead::Unreadable,
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => NameRead::Absent,
            Err(_) => NameRead::Unreadable,
        }
    }

    fn same_directory(&self, first: &str, second: &str) -> bool {
        match (std::fs::canonicalize(first), std::fs::canonicalize(second)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }

    fn is_symlink(&self, entry: &str) -> bool {
        std::fs::symlink_metadata(entry).is_ok_and(|m| m.file_type().is_symlink())
    }
}

fn file_id_from_meta(meta: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

impl ShimFs for StdCorePorts {
    fn lstat_exists(&self, path: &Path) -> Result<bool, String> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.to_string()),
        }
    }

    fn lstat_file_id(&self, path: &Path) -> Option<(u64, u64)> {
        std::fs::symlink_metadata(path)
            .ok()
            .map(|m| file_id_from_meta(&m))
    }

    fn stat_file_id(&self, path: &Path) -> Option<(u64, u64)> {
        std::fs::metadata(path).ok().map(|m| file_id_from_meta(&m))
    }

    fn realpath(&self, path: &Path) -> Result<PathBuf, String> {
        std::fs::canonicalize(path).map_err(|e| e.to_string())
    }

    fn read_prefix_bytes(&self, path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
        use std::io::Read;
        let mut fh = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Ok(None),
        };
        let mut buf = vec![0_u8; max_bytes];
        match fh.read(&mut buf) {
            Ok(n) => {
                buf.truncate(n);
                Ok(Some(buf))
            }
            Err(_) => Ok(None),
        }
    }

    fn read_file_utf8(&self, path: &Path) -> Result<Option<String>, String> {
        AgentFs::read_file_utf8(self, path)
    }

    fn write_file_atomic(&self, path: &Path, contents: &str) -> Result<(), String> {
        RealDoorFs
            .write_file_private(path, contents)
            .map_err(|e| e.to_string())
    }

    fn mkdir_p(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> Result<(), ShimLinkError> {
        match std::fs::hard_link(src, dst) {
            Ok(()) => Ok(()),
            Err(err) => {
                if err.raw_os_error() == Some(18) {
                    Err(ShimLinkError::CrossDevice)
                } else {
                    Err(ShimLinkError::Other(err.to_string()))
                }
            }
        }
    }

    fn copy_file(&self, src: &Path, dst: &Path) -> Result<(), String> {
        std::fs::copy(src, dst)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn set_executable(&self, path: &Path) -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path)
                .map_err(|e| e.to_string())?
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).map_err(|e| e.to_string())
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(())
        }
    }

    fn remove_entry(&self, path: &Path) -> Result<(), String> {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_dir() {
                std::fs::remove_dir_all(path).map_err(|e| e.to_string())
            } else {
                std::fs::remove_file(path).map_err(|e| e.to_string())
            }
        } else {
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Target observation store (`src/selection/targetStore.ts`)
// ---------------------------------------------------------------------------

/// Rolling in-memory store of the most recent [`TARGET_OBSERVATION_LOOKBACK`] usage records,
/// seeded from `<usage_log_dir>` on assembly and kept live on every written record.
pub struct TargetObservationStore {
    records: Mutex<VecDeque<UsageRecord>>,
}

impl std::fmt::Debug for TargetObservationStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetObservationStore")
            .finish_non_exhaustive()
    }
}

impl TargetObservationStore {
    /// Seeds recent records from `paths.usage_log_dir`.
    #[must_use]
    pub fn seed(fs: &Arc<dyn DoorFs>, paths: &LayoutPaths) -> Self {
        let cfg_fs = DoorConfigFs(Arc::clone(fs));
        let seeded = read_recent_usage_records(
            &cfg_fs,
            Path::new(&paths.usage_log_dir),
            TARGET_OBSERVATION_LOOKBACK,
        );
        Self {
            records: Mutex::new(seeded.into()),
        }
    }

    /// Pushes one newly appended usage record onto the bounded lookback window.
    pub fn push(&self, record: &UsageRecord) {
        let Ok(mut guard) = self.records.lock() else {
            return;
        };
        if guard.len() >= TARGET_OBSERVATION_LOOKBACK {
            guard.pop_front();
        }
        guard.push_back(record.clone());
    }

    /// Computes selection [`Observation`] facts restricted to `identity_id`.
    #[must_use]
    pub fn observe(&self, identity_id: &str) -> Observation {
        let Ok(guard) = self.records.lock() else {
            return Observation::default();
        };
        let rows: Vec<ObservedRecord> = guard
            .iter()
            .filter(|rec| rec.identity.as_deref() == Some(identity_id))
            .map(|rec| {
                #[allow(clippy::cast_precision_loss)]
                let latency_ms = rec.latency_ms as f64;
                let tokens = rec.usage.as_ref().map(|u| {
                    #[allow(clippy::cast_precision_loss)]
                    (
                        u.input_tokens.unwrap_or(0) as f64,
                        u.output_tokens.unwrap_or(0) as f64,
                        u.cache_read_input_tokens.unwrap_or(0) as f64,
                    )
                });
                ObservedRecord {
                    completed: rec.outcome == RequestOutcome::Completed,
                    latency_ms,
                    tokens,
                }
            })
            .collect();
        observation_of(&rows)
    }
}

// ---------------------------------------------------------------------------
// Lstat-cached account reader (`src/usage/account.ts`)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CachedAccountEntry {
    size: u64,
    mtime_ns: i128,
    account: Option<AccountMetadata>,
}

/// Stat-cached reader for `<identities_dir>/<id>/.claude.json` `oauthAccount` metadata.
pub struct CachedAccountReader {
    fs: Arc<dyn DoorFs>,
    identities_dir: PathBuf,
    entries: Mutex<HashMap<String, CachedAccountEntry>>,
}

impl std::fmt::Debug for CachedAccountReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedAccountReader")
            .field("identities_dir", &self.identities_dir)
            .finish_non_exhaustive()
    }
}

impl CachedAccountReader {
    /// Creates a new reader bound to `paths.identities_dir`.
    #[must_use]
    pub fn new(fs: Arc<dyn DoorFs>, paths: &LayoutPaths) -> Self {
        Self {
            fs,
            identities_dir: PathBuf::from(&paths.identities_dir),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Reads and memoizes the account metadata for `identity_id`.
    ///
    /// # Errors
    ///
    /// Propagates malformed or invalid `.claude.json` errors cleanly.
    pub fn read(&self, identity_id: &str) -> Result<Option<AccountMetadata>, AccountMetadataError> {
        let file = self.identities_dir.join(identity_id).join(".claude.json");
        let stat = match std::fs::symlink_metadata(&file) {
            Ok(meta) => {
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX));
                Some((meta.len(), mtime_ns))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Ok(mut guard) = self.entries.lock() {
                    guard.remove(identity_id);
                }
                return Ok(None);
            }
            Err(_) => None,
        };

        if let Some((size, mtime_ns)) = stat
            && let Ok(guard) = self.entries.lock()
            && let Some(hit) = guard.get(identity_id)
            && hit.size == size
            && hit.mtime_ns == mtime_ns
        {
            return Ok(hit.account.clone());
        }

        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        let fresh = read_account_metadata_strict(&cfg_fs, &self.identities_dir, identity_id)?;
        if let Some((size, mtime_ns)) = stat
            && let Ok(mut guard) = self.entries.lock()
        {
            guard.insert(
                identity_id.to_owned(),
                CachedAccountEntry {
                    size,
                    mtime_ns,
                    account: fresh.clone(),
                },
            );
        }
        Ok(fresh)
    }
}

// ---------------------------------------------------------------------------
// Thread-safe usage store + live event publishing (`src/usage/store.ts`)
// ---------------------------------------------------------------------------

/// Synchronized frontdoor wrapper over [`UsageStore`] emitting `"usage"` events to [`DoorEventHub`]
/// and feeding [`TargetObservationStore`] and background [`QuotaRefresher`].
pub struct DoorUsageStore {
    fs: Arc<dyn DoorFs>,
    paths: LayoutPaths,
    pid: u32,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    accounts: Arc<CachedAccountReader>,
    observations: Arc<TargetObservationStore>,
    name_of: IdentityNameLookup,
    usage_pub: DoorEventPublisher,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    write_lock: Mutex<()>,
    refresher: OnceLock<Arc<QuotaRefresher>>,
}

impl std::fmt::Debug for DoorUsageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DoorUsageStore")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl DoorUsageStore {
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        fs: Arc<dyn DoorFs>,
        paths: LayoutPaths,
        pid: u32,
        now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
        accounts: Arc<CachedAccountReader>,
        observations: Arc<TargetObservationStore>,
        name_of: IdentityNameLookup,
        hub: &DoorEventHub,
        log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            fs,
            paths,
            pid,
            now_ms,
            accounts,
            observations,
            name_of,
            usage_pub: hub.publisher(USAGE_EVENT_SOURCE),
            log,
            write_lock: Mutex::new(()),
            refresher: OnceLock::new(),
        })
    }

    /// Binds the background [`QuotaRefresher`] notified on non-Anthropic records.
    pub fn bind_quota_refresher(&self, refresher: Arc<QuotaRefresher>) {
        let _ = self.refresher.set(refresher);
    }

    fn publish_snapshot(&self, snap: &UsageSnapshot) {
        let name = (self.name_of)(&snap.identity);
        let payload = usage_change_event_of(snap, name.as_deref());
        self.usage_pub.publish(payload);
    }

    /// Persists one usage record, publishes snapshot changes, updates target observations, and kicks
    /// background quota refresh when bound.
    pub fn record(&self, usage_record: &UsageRecord) {
        {
            let Ok(_guard) = self.write_lock.lock() else {
                return;
            };
            let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
            let now_cb = || (self.now_ms)();
            let acc_cb = |id: &str| self.accounts.read(id);
            let log_cb = |msg: &str| (self.log)(msg);
            let pub_cb = |snap: &UsageSnapshot| self.publish_snapshot(snap);
            let rec_cb = |rec: &UsageRecord| self.observations.push(rec);

            let mut store =
                UsageStore::new(&cfg_fs, &self.paths, self.pid, &now_cb, &acc_cb, &log_cb)
                    .with_publish(&pub_cb)
                    .with_on_record(&rec_cb);
            if let Err(err) = store.record(usage_record) {
                (self.log)(&format!("usage: failed recording usage event: {err}"));
            }
        }

        if let Some(ref identity) = usage_record.identity
            && usage_record.provider != ANTHROPIC_PROVIDER
            && let Some(refresher) = self.refresher.get()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let refresher = Arc::clone(refresher);
            let id = identity.clone();
            let prov = usage_record.provider.clone();
            handle.spawn(async move {
                let _ = refresher.refresh(&id, &prov, false).await;
            });
        }
    }

    /// Records a pulled third-party provider quota snapshot.
    ///
    /// # Errors
    ///
    /// Propagates lock or snapshot persistence errors.
    pub fn record_quota(
        &self,
        identity: &str,
        provider: &str,
        quota: ProviderQuota,
    ) -> Result<bool, String> {
        let Ok(_guard) = self.write_lock.lock() else {
            return Err("usage store lock poisoned".to_owned());
        };
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        let now_cb = || (self.now_ms)();
        let acc_cb = |id: &str| self.accounts.read(id);
        let log_cb = |msg: &str| (self.log)(msg);
        let pub_cb = |snap: &UsageSnapshot| self.publish_snapshot(snap);
        let store = UsageStore::new(&cfg_fs, &self.paths, self.pid, &now_cb, &acc_cb, &log_cb)
            .with_publish(&pub_cb);
        store.record_quota(identity, provider, quota)
    }

    /// Records a pulled Anthropic unified rate-limit probe result.
    ///
    /// # Errors
    ///
    /// Propagates lock or snapshot persistence errors.
    pub fn record_rate_limit(
        &self,
        identity: &str,
        provider: &str,
        rate_limit: RateLimitState,
    ) -> Result<bool, String> {
        let Ok(_guard) = self.write_lock.lock() else {
            return Err("usage store lock poisoned".to_owned());
        };
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        let now_cb = || (self.now_ms)();
        let acc_cb = |id: &str| self.accounts.read(id);
        let log_cb = |msg: &str| (self.log)(msg);
        let pub_cb = |snap: &UsageSnapshot| self.publish_snapshot(snap);
        let store = UsageStore::new(&cfg_fs, &self.paths, self.pid, &now_cb, &acc_cb, &log_cb)
            .with_publish(&pub_cb);
        store.record_rate_limit(identity, provider, rate_limit)
    }
}

// ---------------------------------------------------------------------------
// Selector state lookup (`src/frontdoor/providerRoute.ts`)
// ---------------------------------------------------------------------------

struct DoorSelectorStateLookup {
    fs: Arc<dyn DoorFs>,
    paths: LayoutPaths,
    accounts: Arc<CachedAccountReader>,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl DoorSelectorStateLookup {
    fn pool_definitions(&self) -> Result<BTreeMap<String, PoolDefinition>, String> {
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        let raw_pools =
            read_pools(&cfg_fs, &self.paths, &is_time_zone).map_err(|e| e.to_string())?;
        let mut parsed = BTreeMap::new();
        for (name, val) in raw_pools {
            if let Some(def) = PoolDefinition::from_json(&val) {
                parsed.insert(name, def);
            }
        }
        Ok(parsed)
    }
}

impl SelectorStateLookup for DoorSelectorStateLookup {
    fn profile(&self, name: &str) -> Lookup<Option<String>> {
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        match read_profile(&cfg_fs, &self.paths, name) {
            Ok(Some(v)) => {
                let route = v
                    .get("launch")
                    .and_then(|l| l.get("route"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Lookup::Found(route)
            }
            Ok(None) => Lookup::Absent,
            Err(err) => Lookup::Invalid(err.to_string()),
        }
    }

    fn identity(&self, name: &str) -> Lookup<Option<String>> {
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        match read_identity(&cfg_fs, &self.paths, name, &is_time_zone) {
            Ok(Some(v)) => {
                Lookup::Found(v.get("provider").and_then(Value::as_str).map(str::to_owned))
            }
            Ok(None) => Lookup::Absent,
            Err(err) => Lookup::Invalid(err.to_string()),
        }
    }

    fn pool(&self, name: &str) -> Lookup<()> {
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        match read_pools(&cfg_fs, &self.paths, &is_time_zone) {
            Ok(pools) => match pools.get(name) {
                Some(def) if PoolDefinition::from_json(def).is_some() => Lookup::Found(()),
                Some(_) => Lookup::Invalid(format!("Pool \"{name}\" is invalid.")),
                None => Lookup::Absent,
            },
            Err(err) => Lookup::Invalid(err.to_string()),
        }
    }

    fn pool_pick(&self, name: &str) -> Result<String, String> {
        let cfg_fs = DoorConfigFs(Arc::clone(&self.fs));
        let pools = self.pool_definitions()?;
        let now_ms = (self.now_ms)();
        let records = read_identity_records(&StdCorePorts, &self.paths.identities_dir);
        let id_of = |ident_name: &str| identity_id_in(&records, ident_name).ok().flatten();
        let ranking = rank_pool_graph(&RankPoolGraphInput {
            fs: &cfg_fs,
            paths: &self.paths,
            pools: &pools,
            pool_name: name,
            now_ms,
            sticky: None,
            resuming: false,
            resume_context_tokens: None,
            committed_context_tokens: None,
            identity_id_of: &id_of,
            provider_of: None,
        })
        .map_err(|e| e.to_string())?;
        ranking
            .ranking
            .pick
            .map(|c| c.identity)
            .ok_or_else(|| format!("Pool \"{name}\" has no available candidate right now."))
    }

    fn same_login(&self, identity: &str, session_identity_id: &str) -> Result<bool, String> {
        let records = read_identity_records(&StdCorePorts, &self.paths.identities_dir);
        let target_id = identity_id_in(&records, identity)
            .ok()
            .flatten()
            .unwrap_or_else(|| identity.to_owned());
        if target_id == session_identity_id {
            return Ok(true);
        }
        let left = self.accounts.read(&target_id).map_err(|e| e.detail)?;
        let right = self
            .accounts
            .read(session_identity_id)
            .map_err(|e| e.detail)?;
        let (Some(l), Some(r)) = (left, right) else {
            return Ok(false);
        };
        if let (Some(lu), Some(ru)) = (l.account_uuid.as_deref(), r.account_uuid.as_deref()) {
            return Ok(lu == ru);
        }
        if let (Some(le), Some(re)) = (l.email_address.as_deref(), r.email_address.as_deref()) {
            return Ok(le.eq_ignore_ascii_case(re));
        }
        Ok(false)
    }
}

// ---------------------------------------------------------------------------
// ConnectLocalSurface adapter bridging RcSelfHostSurface
// ---------------------------------------------------------------------------

struct RealConnectLocalSurface(Option<Arc<RcSelfHostSurface>>);

impl ConnectLocalSurface for RealConnectLocalSurface {
    fn owns_launch(&self, capability: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|s| s.local.owns_launch(capability))
    }

    fn owns_peer(
        &self,
        peer_port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + '_>> {
        match self.0 {
            Some(ref surface) => {
                let local = Arc::clone(&surface.local);
                Box::pin(async move { Ok(local.owns_peer(peer_port).await) })
            }
            None => Box::pin(async { Ok(false) }),
        }
    }

    fn mint_generation(&self) -> String {
        self.0
            .as_ref()
            .map_or_else(|| "none".to_owned(), |s| s.local.mint_generation())
    }

    fn serve(
        &self,
        host: &str,
        req: Request<BoxBody>,
    ) -> Pin<Box<dyn Future<Output = LocalSurfaceOutcome> + Send + '_>> {
        match self.0 {
            Some(ref surface) => {
                let local = Arc::clone(&surface.local);
                let host_owned = host.to_owned();
                Box::pin(async move {
                    match local.serve(&host_owned, req).await {
                        LocalServeOutcome::Handled(resp) => LocalSurfaceOutcome::Served(resp),
                        LocalServeOutcome::PassThrough(req) => LocalSurfaceOutcome::Pass(req),
                    }
                })
            }
            None => Box::pin(async move { LocalSurfaceOutcome::Pass(req) }),
        }
    }
}

// ---------------------------------------------------------------------------
// Supervisor health sink adapter
// ---------------------------------------------------------------------------

struct DoorHealthSinkAdapter(DoorHealthPublisher);

impl DoorHealthSink for DoorHealthSinkAdapter {
    fn generation(&self, provider_port: u16, connect_port: u16, direct_port: u16) {
        self.0.generation(provider_port, connect_port, direct_port);
    }

    fn listener_failed(&self, listener: &str, message: &str) {
        let kind = match listener {
            "connect" => DoorListenerKind::Connect,
            "direct" => DoorListenerKind::Direct,
            _ => DoorListenerKind::Provider,
        };
        self.0.listener_failed(kind, message);
    }

    fn binary_turnover(&self) {
        self.0.binary_turnover();
    }

    fn idle_shutdown(&self) {
        self.0.idle_shutdown();
    }

    fn superseded(&self, owner_pid: u32) {
        self.0.superseded(owner_pid);
    }

    fn drained(&self) {
        self.0.drained();
    }
}

// ---------------------------------------------------------------------------
// Codex ports & control status/logout helpers
// ---------------------------------------------------------------------------

/// Constructs production [`CodexRoutePorts`] backed by [`PooledHttpClient`], [`RealCodexAuthFs`],
/// and [`SiwcStore`].
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_codex_route_ports(
    fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    client: Arc<PooledHttpClient>,
    usage_store: Arc<DoorUsageStore>,
    env: &BTreeMap<String, String>,
    home_dir: &Path,
    now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
) -> Arc<CodexRoutePorts> {
    let codex_auth_fs: Arc<dyn CodexAuthFs> = Arc::new(RealCodexAuthFs);
    let upstream_fetch: Arc<dyn UpstreamFetch> =
        Arc::new(PooledUpstreamFetch::new(Arc::clone(&client)));
    let codex_home = env
        .get("CODEX_HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir.join(".codex"));
    let cli_auth = Arc::new(CodexCliAuthStore::new(
        codex_home.join("auth.json"),
        CodexCliAuthPorts {
            fs: Arc::clone(&codex_auth_fs),
            fetch: Arc::clone(&upstream_fetch),
            now_ms: Arc::clone(&now_ms),
            temp_suffix: format!("door-{}", std::process::id()),
        },
    ));
    let siwc_ports = Arc::new(SiwcPorts::with_pooled_http(Arc::clone(&client)));
    let siwc_store = Arc::new(SiwcStore::new(
        PathBuf::from(&paths.chatgpt_sign_in_file),
        Arc::clone(&codex_auth_fs),
        siwc_ports,
        format!("door-{}", std::process::id()),
    ));
    let load_fs = Arc::clone(&fs);
    let load_paths = paths.clone();
    let load_provider: Arc<dyn Fn(&str) -> CodexProviderLookup + Send + Sync> =
        Arc::new(move |name| {
            let cfg_fs = DoorConfigFs(Arc::clone(&load_fs));
            match read_provider(&cfg_fs, &load_paths, name, &parse_url) {
                Ok(Some(def)) => CodexProviderLookup::Ok(
                    agent_shim_core::codex_core::translate::resolve_codex_config(def.get("codex")),
                ),
                Ok(None) => CodexProviderLookup::Err {
                    status: 404,
                    message: format!("no provider named \"{name}\""),
                },
                Err(err) => CodexProviderLookup::Err {
                    status: 500,
                    message: err.to_string(),
                },
            }
        });
    let snap_store = Arc::clone(&usage_store);
    let write_usage_snapshot: Option<crate::codex::WriteUsageSnapshotFn> =
        Some(Arc::new(move |val| {
            let Some(identity) = val.get("identity").and_then(Value::as_str) else {
                return;
            };
            let Some(provider) = val.get("provider").and_then(Value::as_str) else {
                return;
            };
            let Some(quota_val) = val.get("quota") else {
                return;
            };
            if let Some(quota) = ProviderQuota::from_json(quota_val) {
                let _ = snap_store.record_quota(identity, provider, quota);
            }
        }));
    Arc::new(CodexRoutePorts {
        codex_cli: CodexUpstreamPorts::new(Arc::clone(&upstream_fetch), cli_auth),
        chatgpt_sign_in: CodexUpstreamPorts::new(upstream_fetch, siwc_store),
        load_provider,
        write_usage_snapshot,
        now_ms,
        log,
    })
}

/// Reads current Codex sign-in & configured provider summary for `codex/status`.
#[must_use]
pub fn collect_codex_status(
    fs: &Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    client: &Arc<PooledHttpClient>,
    now_ms: &Arc<dyn Fn() -> f64 + Send + Sync>,
) -> Value {
    let cfg_fs = DoorConfigFs(Arc::clone(fs));
    let codex_auth_fs: Arc<dyn CodexAuthFs> = Arc::new(RealCodexAuthFs);
    let siwc_store = SiwcStore::new(
        PathBuf::from(&paths.chatgpt_sign_in_file),
        codex_auth_fs,
        Arc::new(SiwcPorts::with_pooled_http(Arc::clone(client))),
        format!("status-{}", std::process::id()),
    );
    let sign_in = match siwc_store.read() {
        Ok(Some(file)) if file.grant.is_some() => {
            let grant = file.grant.as_ref().expect("grant checked");
            let fresh = grant.expires_at > (now_ms)();
            json!({
                "state": if fresh { "signed-in" } else { "expired" },
                "email": grant.email,
                "sub": grant.sub,
                "expiresAt": agent_shim_core::iso_time::iso_of(grant.expires_at),
            })
        }
        Ok(_) => json!({ "state": "none" }),
        Err(err) => json!({ "state": "unreadable", "message": err.0 }),
    };
    let providers: Vec<String> = list_providers(&cfg_fs, paths, &parse_url, &mut |_, _| {})
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.provider.get("kind").and_then(Value::as_str) == Some("codex"))
        .map(|e| e.name)
        .collect();
    json!({
        "signIn": sign_in,
        "codexProviders": providers,
    })
}

/// Revokes and clears stored Sign in with ChatGPT tokens for `codex/logout`.
pub async fn run_codex_logout(paths: LayoutPaths, client: Arc<PooledHttpClient>) -> Value {
    let codex_auth_fs: Arc<dyn CodexAuthFs> = Arc::new(RealCodexAuthFs);
    let siwc = Arc::new(SiwcPorts::with_pooled_http(client));
    let store = SiwcStore::new(
        PathBuf::from(&paths.chatgpt_sign_in_file),
        codex_auth_fs,
        Arc::clone(&siwc),
        format!("logout-{}", std::process::id()),
    );
    match run_siwc_logout(&store, &siwc).await {
        Ok(res) => json!({
            "hadGrant": res.had_grant,
            "revoked": res.revoked,
        }),
        Err(err) => json!({
            "hadGrant": false,
            "revoked": false,
            "error": err.0,
        }),
    }
}

// ---------------------------------------------------------------------------
// Blocking report, pool-pick, and session tree builders for DoorApiDeps
// ---------------------------------------------------------------------------

fn read_doctor_file(path_str: &str) -> DoctorFileInput {
    match std::fs::read_to_string(path_str) {
        Ok(raw) => DoctorFileInput {
            path: path_str.to_owned(),
            raw: Some(raw),
            unreadable: None,
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => DoctorFileInput {
            path: path_str.to_owned(),
            raw: None,
            unreadable: None,
        },
        Err(err) => DoctorFileInput {
            path: path_str.to_owned(),
            raw: None,
            unreadable: Some(err.to_string()),
        },
    }
}

fn read_versions_dir_entries(versions_dir: &Path) -> Vec<VersionsDirEntry> {
    let Ok(rd) = std::fs::read_dir(versions_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        #[cfg(unix)]
        let is_executable = {
            use std::os::unix::fs::PermissionsExt;
            (meta.permissions().mode() & 0o111) != 0
        };
        #[cfg(not(unix))]
        let is_executable = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "exe" | "cmd" | "bat"));
        out.push(VersionsDirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_file: meta.is_file(),
            is_executable,
            size_bytes: meta.len(),
        });
    }
    out
}

fn find_executable_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    let candidates = [name.to_owned()];
    #[cfg(windows)]
    let candidates = [
        format!("{name}.exe"),
        format!("{name}.cmd"),
        format!("{name}.bat"),
        name.to_owned(),
    ];
    for cand in candidates {
        let p = dir.join(&cand);
        if let Ok(meta) = std::fs::metadata(&p)
            && meta.is_file()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if (meta.permissions().mode() & 0o111) != 0 {
                    return Some(p);
                }
            }
            #[cfg(not(unix))]
            return Some(p);
        }
    }
    None
}

fn split_path_env(env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    env.get("PATH")
        .map(|s| std::env::split_paths(s).collect())
        .unwrap_or_default()
}

struct RealCommandRunPort;
impl CommandRunPort for RealCommandRunPort {
    fn run(&self, program: &str, args: &[&str]) -> CommandRunResult {
        match std::process::Command::new(program).args(args).output() {
            Ok(out) => CommandRunResult {
                status: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            },
            Err(err) => CommandRunResult {
                status: None,
                stdout: String::new(),
                stderr: err.to_string(),
            },
        }
    }
}

fn door_identity_store_inputs(
    fs: &Arc<dyn DoorFs>,
    paths: &LayoutPaths,
) -> Vec<IdentityStoreInput> {
    let cfg_fs = DoorConfigFs(Arc::clone(fs));
    let mut out = Vec::new();
    for entry in list_identities(&cfg_fs, paths, &is_time_zone).unwrap_or_default() {
        out.push(IdentityStoreInput {
            name: entry.name,
            config_dir: PathBuf::from(&paths.identities_dir).join(&entry.id),
        });
    }
    out
}

/// Runs `check` inside the front door over a target directory and optional provider filter.
///
/// # Errors
///
/// Propagates configuration, validation, or rule evaluation failures cleanly.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn collect_door_check_report(
    fs: &Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home_dir: &Path,
    accounts: &CachedAccountReader,
    target_dir: &str,
    provider_arg: Option<&str>,
    probe_url: Option<BaseUrlProbe<'_>>,
) -> Result<CheckReport, String> {
    let cfg_fs = DoorConfigFs(Arc::clone(fs));
    let claude_home = home_dir.join(".claude");
    let target_abs = PathBuf::from(target_dir);
    let target_canon = std::fs::canonicalize(&target_abs).unwrap_or(target_abs);
    let home_str = home_dir.to_string_lossy().into_owned();
    let claude_home_str = claude_home.to_string_lossy().into_owned();
    let target_str = target_canon.to_string_lossy().into_owned();

    let records = read_identity_records(&StdCorePorts, &paths.identities_dir);
    let all_rules = list_directory_rules(&cfg_fs, paths).map_err(|e| e.to_string())?;
    let matching_rule = all_rules
        .iter()
        .find(|r| r.get("path").and_then(Value::as_str) == Some(&target_str));

    let (identity_name, identity_source) = if let Some(raw_env) = env
        .get("AGENT_SHIM_IDENTITY")
        .or_else(|| env.get("CLAUDE_USE_IDENTITY"))
    {
        (Some(raw_env.clone()), "env")
    } else if let Some(pinned) =
        matching_rule.and_then(|r| r.get("identity").and_then(Value::as_str).map(str::to_owned))
    {
        (Some(pinned), "directory-pin")
    } else if let Some(active) = read_active_identity(&cfg_fs, paths).map_err(|e| e.to_string())? {
        (Some(active), "active-identity-file")
    } else {
        (None, "none")
    };

    let identity_id = identity_name
        .as_deref()
        .and_then(|name| identity_id_in(&records, name).ok().flatten());
    let identity_config = match identity_id.as_deref() {
        Some(id) => {
            read_identity_by_id(&cfg_fs, paths, id, &is_time_zone).map_err(|e| e.to_string())?
        }
        None => None,
    };

    let profiles = list_profiles(&cfg_fs, paths, &mut |_, _| {}).unwrap_or_default();
    let global_raw = read_global_config(&cfg_fs, paths, &is_time_zone)
        .ok()
        .flatten()
        .map(|o| o.value);
    let mut profile_sources: BTreeMap<String, ProfileSource> = BTreeMap::new();
    for entry in profiles {
        let name = entry.name;
        profile_sources.insert(
            name.clone(),
            ProfileSource {
                profile: entry.profile,
                entry_order: None,
                filepath: Some(name),
            },
        );
    }

    let (config_profile_name, config_profile_source) =
        if let Some(env_prof) = env.get("AGENT_SHIM_PROFILE") {
            (Some(env_prof.clone()), "env")
        } else if let Some(rule_prof) = matching_rule.and_then(|r| {
            r.get("configProfile")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }) {
            (Some(rule_prof), "directory-rule")
        } else if let Some(ref ic) = identity_config
            && let Some(def_prof) = ic
                .get("defaultConfigProfile")
                .or_else(|| ic.get("defaultProfile"))
                .and_then(Value::as_str)
        {
            (Some(def_prof.to_owned()), "identity-default")
        } else {
            let gprof = global_raw
                .as_ref()
                .and_then(|g| g.get("defaultConfigProfile"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if gprof.is_some() {
                (gprof, "global-default")
            } else {
                (None, "none")
            }
        };

    let farm_root_opt = identity_id.as_deref().map(|id| {
        PathBuf::from(&paths.identities_dir)
            .join(id)
            .to_string_lossy()
            .into_owned()
    });
    let mut settings_files = BTreeMap::new();
    for fname in ["settings.json", "settings.local.json"] {
        let shared_p = claude_home.join(fname);
        if let Ok(raw) = std::fs::read_to_string(&shared_p) {
            settings_files.insert(shared_p.to_string_lossy().into_owned(), raw);
        }
        if let Some(ref fr) = farm_root_opt {
            let p = Path::new(fr).join(fname);
            if let Ok(raw) = std::fs::read_to_string(&p) {
                settings_files.insert(p.to_string_lossy().into_owned(), raw);
            }
        }
    }

    let mut entries: Vec<(String, EntryFact)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&claude_home) {
        let mut names = Vec::new();
        for e in rd.flatten() {
            names.push(e.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        for name in names {
            entries.push((name, EntryFact::default()));
        }
    }
    let facts = EntryFacts {
        now_ms: now_epoch_ms_f64(),
        home: home_str.clone(),
        branch: None,
        branch_detached: None,
        env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        entries,
    };

    let defaults_json = default_classification_defaults();
    let overlay_json = read_doctor_file(&paths.categories_local_file)
        .raw
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let route_overrides_res =
        read_canonical_route_overrides(&cfg_fs, paths).map_err(|e| e.to_string());

    let selected_provider: Option<CheckProviderInput> = if let Some(pname) = provider_arg {
        let aliases = read_provider_aliases(&cfg_fs, paths).unwrap_or_default();
        let resolved_name = aliases
            .get(pname)
            .cloned()
            .unwrap_or_else(|| pname.to_owned());
        match read_provider(&cfg_fs, paths, &resolved_name, &parse_url) {
            Ok(Some(def)) => Some(CheckProviderInput::Valid {
                name: resolved_name,
                definition: def,
            }),
            Ok(None) => Some(CheckProviderInput::Problem {
                name: resolved_name,
                problem: format!("Provider \"{pname}\" not found."),
            }),
            Err(err) => Some(CheckProviderInput::Problem {
                name: resolved_name,
                problem: err.to_string(),
            }),
        }
    } else {
        None
    };

    let versions = read_versions_dir_entries(&claude_home.join("versions"));
    let installed_list = installed_versions(&versions);
    let cache_port =
        FileCredentialCache::new(&cfg_fs, paths, std::process::id(), &real_is_process_running);
    let cred_cache_env = CheckCredentialCacheEnv {
        port: &cache_port,
        is_macos: cfg!(target_os = "macos"),
        now_ms: now_epoch_ms_u64(),
    };
    let _ = accounts;

    let mut rule_sources = Vec::new();
    if let Some(r) = matching_rule {
        rule_sources.push(ConfigSource {
            config: r.clone(),
            entry_order: None,
            filepath: paths.directory_rules_file.clone(),
        });
    }
    let levels = vec![DirectoryLevel {
        dir: target_str,
        portable: None,
        rules: rule_sources,
        portable_local: None,
    }];
    let cascade = CascadeInput {
        global_config: global_raw.map(|cfg| ConfigSource {
            config: cfg,
            entry_order: None,
            filepath: paths.global_config_file.clone(),
        }),
        base_config_profile: config_profile_name.clone(),
        load_profile: &|name| {
            profile_sources.get(name).map(|s| ProfileSource {
                profile: s.profile.clone(),
                entry_order: s.entry_order.clone(),
                filepath: s.filepath.clone(),
            })
        },
        levels,
        cli_override: None,
    };

    run_check(&RunCheckParams {
        is_codex: false,
        home: &home_str,
        claude_home: &claude_home_str,
        env,
        config_dir_escape_hatch: env.contains_key("CLAUDE_CONFIG_DIR"),
        facts: &facts,
        cascade: &cascade,
        classification_defaults: &defaults_json,
        classification_overlay: overlay_json.as_ref(),
        identity_name: identity_name.as_deref(),
        identity_id: identity_id.as_deref(),
        identity_source,
        borrowed_logins: Vec::<CheckBorrowedLogin>::new(),
        pool_pick: None::<PoolPickReport>,
        config_profile_name: config_profile_name.as_deref(),
        config_profile_source,
        identity_config: identity_config.as_ref(),
        settings_files: &settings_files,
        command_run: Some(&RealCommandRunPort),
        farm_root: farm_root_opt.as_deref(),
        is_darwin: cfg!(target_os = "macos"),
        provider: selected_provider.as_ref(),
        installed_claude_versions: Some(&installed_list),
        credential_cache: Some(&cred_cache_env),
        probe_base_url: probe_url,
        route_overrides: Some(match route_overrides_res {
            Ok(ref v) => Ok(v),
            Err(ref s) => Err(s.as_str()),
        }),
    })
}

/// Runs `doctor` over the on-disk state root inside the front door.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn collect_door_doctor_report(
    fs: &Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home_dir: &Path,
    accounts: &CachedAccountReader,
    own_pid: u32,
) -> DoctorReport {
    let cfg_fs = DoorConfigFs(Arc::clone(fs));
    let claude_home = home_dir.join(".claude");
    let records = read_identity_records(&StdCorePorts, &paths.identities_dir);
    let listing = list_identity_directories(&cfg_fs, paths).unwrap_or_default();
    let mut doctor_identities = Vec::new();

    for id_dir in listing.names {
        let dir_path = PathBuf::from(&paths.identities_dir).join(&id_dir);
        let id_file = dir_path.join("identity.json");
        let df = read_doctor_file(&id_file.to_string_lossy());
        let name = df
            .raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| id_dir.clone());
        let account = accounts.read(&id_dir).ok().flatten();
        doctor_identities.push(DoctorIdentityInput {
            name,
            id: id_dir.clone(),
            path: df.path,
            raw: df.raw,
            unreadable: df.unreadable,
            farm_root: dir_path.to_string_lossy().into_owned(),
            credentials_file_present: dir_path.join(".credentials.json").exists(),
            account,
        });
    }

    let mut doctor_profiles = Vec::new();
    if let Ok(Some(names)) = cfg_fs.list_dir(Path::new(&paths.config_profiles_dir)) {
        for fname in names {
            if let Some(name) = fname.strip_suffix(".json") {
                let fpath = PathBuf::from(&paths.config_profiles_dir).join(&fname);
                let df = read_doctor_file(&fpath.to_string_lossy());
                doctor_profiles.push(DoctorConfigProfileInput {
                    name: name.to_owned(),
                    path: df.path,
                    raw: df.raw,
                    unreadable: df.unreadable,
                });
            }
        }
    }

    let mut doctor_providers = Vec::new();
    if let Ok(Some(names)) = cfg_fs.list_dir(Path::new(&paths.providers_dir)) {
        for fname in names {
            if let Some(name) = fname.strip_suffix(".json") {
                let fpath = PathBuf::from(&paths.providers_dir).join(&fname);
                let df = read_doctor_file(&fpath.to_string_lossy());
                doctor_providers.push(DoctorProviderInput {
                    name: name.to_owned(),
                    path: df.path,
                    raw: df.raw,
                    unreadable: df.unreadable,
                });
            }
        }
    }

    let snapshots: BTreeMap<String, UsageSnapshot> =
        list_usage_snapshots(&cfg_fs, Path::new(&paths.usage_snapshots_dir))
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.identity.clone(), s))
            .collect();

    let versions = read_versions_dir_entries(&claude_home.join("versions"));
    let installed_list = installed_versions(&versions);
    let own_exec = own_executable().unwrap_or_else(|_| PathBuf::from("agent-shim"));
    let path_dirs = split_path_env(env);
    let shim_state = read_claude_shim_state(&StdCorePorts, Path::new(&paths.claude_shim_file));
    let recorded_target = shim_state.as_ref().map(|s| PathBuf::from(&s.target_path));
    let binary_discovery = match discover_claude_binary(
        &claude_home.join("versions"),
        &versions,
        &path_dirs,
        &find_executable_in_dir,
        None,
        &|p| is_own_binary(&StdCorePorts, p, &own_exec, recorded_target.as_deref()),
    ) {
        Ok(b) => DoctorBinaryDiscovery::Ok(b),
        Err(e) => DoctorBinaryDiscovery::Err(e.to_string()),
    };

    let target_exists = shim_state
        .as_ref()
        .is_some_and(|s| Path::new(&s.target_path).exists());

    let own_exec_str = own_exec.to_string_lossy().into_owned();
    let own_dir = own_exec.parent().unwrap_or_else(|| Path::new("."));
    let agent_shadow = find_path_shadow(&path_dirs, own_dir, "agent-shim", &find_executable_in_dir);

    let fd_state = read_doctor_file(&paths.frontdoor_state_file);
    let parsed_fd =
        read_front_door_state(fs.as_ref(), Path::new(&paths.frontdoor_state_file), false)
            .ok()
            .flatten();
    #[cfg(unix)]
    let supervisors = match std::process::Command::new("ps")
        .args(["-eo", "pid=,command="])
        .output()
    {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            FrontDoorSupervisorListing::Ok {
                pids: agent_shim_core::doctor::checks::parse_front_door_supervisor_pids(&stdout),
            }
        }
        Ok(out) => {
            FrontDoorSupervisorListing::Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
        }
        Err(err) => FrontDoorSupervisorListing::Err(err.to_string()),
    };
    #[cfg(not(unix))]
    let supervisors = {
        let fd_pids: Vec<u32> = parsed_fd
            .as_ref()
            .and_then(|s| s.supervisor_pid)
            .into_iter()
            .collect();
        let liveness =
            crate::supervisor::front_door_liveness_of(&fd_pids, crate::real_port::real_run_ps);
        FrontDoorSupervisorListing::Ok {
            pids: liveness.doors.into_iter().collect(),
        }
    };
    let registry = crate::registry::LiveSessionRegistry::new(
        Arc::clone(fs),
        PathBuf::from(&paths.frontdoor_sessions_dir),
    );
    let live_sessions: Vec<DoctorFrontDoorSessionSummary> = registry
        .rescan()
        .unwrap_or_default()
        .into_iter()
        .map(|s| DoctorFrontDoorSessionSummary {
            pid: s.pid,
            started_at: s.started_at,
            supervisor_pid: s.supervisor_pid,
        })
        .collect();
    let listeners: Option<Vec<DoctorFrontDoorListenerReading>> = parsed_fd.as_ref().map(|st| {
        let alive = st.supervisor_pid == Some(own_pid)
            || st.supervisor_pid.is_some_and(real_is_process_running);
        read_front_door_listeners(st, alive, &real_front_door_listener_probes(paths.clone()))
            .into_iter()
            .map(|r| DoctorFrontDoorListenerReading {
                listener: r.listener,
                port: r.port,
                ok: r.ok,
                reason: r.reason,
                elapsed_ms: r.elapsed_ms,
            })
            .collect()
    });

    let journal_list = list_rename_journals(&cfg_fs, &paths.identity_renames_dir);
    let name_renames = read_name_rename_records(&cfg_fs, paths)
        .into_iter()
        .map(|r| (r.id, r.from))
        .collect();

    let global_df = read_doctor_file(&paths.global_config_file);
    let global_val = global_df
        .raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let models_val = global_val.as_ref().and_then(|v| v.get("models").cloned());
    let chatgpt_df = read_doctor_file(&paths.chatgpt_sign_in_file);
    let aliases_df = read_doctor_file(&paths.provider_aliases_file);
    let rules_df = read_doctor_file(&paths.directory_rules_file);
    let overrides_df = read_doctor_file(&paths.route_overrides_file);
    let cats_df = read_doctor_file(&paths.categories_local_file);
    let active_df = read_doctor_file(&paths.active_identity_file);
    let headroom_df = read_doctor_file(&paths.headroom_state_file);

    run_doctor(&RunDoctorParams {
        env,
        is_time_zone: &is_time_zone,
        parse_url: &parse_url,
        installed_claude_versions: Some(&installed_list),
        credential_cache: None,
        chatgpt_sign_in: Some(&chatgpt_df),
        identities: &doctor_identities,
        farm_links: None::<&[DoctorFarmLinksInput]>,
        usage_snapshots: Some(&snapshots),
        config_profiles: &doctor_profiles,
        providers: &doctor_providers,
        provider_aliases: Some(&aliases_df),
        probe_base_urls: None,
        catalogue_redirects: None,
        rename_journals: Some(&journal_list),
        unreachable_identities: Some(&listing.unreachable),
        identity_records: Some(&DoctorIdentityRecordsInput {
            all: records,
            displaced: Vec::new(),
            name_renames,
            stray_name_rename_files: Vec::new(),
        }),
        directory_rules: &rules_df,
        global_config: &global_df,
        models: models_val.as_ref(),
        model_targets: None,
        route_overrides: Some(&overrides_df),
        route_override_target_ports: None,
        categories_local: &cats_df,
        active_identity: &active_df,
        binary_discovery: &binary_discovery,
        claude_shim: &DoctorClaudeShimInput {
            state: shim_state,
            target_exists,
            problem: None,
        },
        path_resolution: &DoctorPathResolution {
            own_executable_path: own_exec_str,
            agent_shim: agent_shadow,
            claude: None,
        },
        root_path: &paths.root,
        run: Some(&RealCommandRunPort),
        platform: door_host_platform(),
        headroom: DoctorHeadroomInput {
            state: headroom_df,
            is_running: &real_is_process_running,
            allowlist: None,
        },
        front_door: Some(DoctorFrontDoorInput {
            state: fd_state,
            supervisors,
            live_sessions,
            draining: Vec::new(),
            listeners,
            rc_self_host_mint: None,
        }),
    })
}

/// Evaluates `usage/poolPick` for `pool_name` inside the front door.
///
/// # Errors
///
/// Propagates store read or pool graph evaluation errors.
pub fn collect_door_pool_pick(
    fs: &Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    now_ms: f64,
    pool_name: &str,
    dir: &str,
) -> Result<Option<Value>, String> {
    let cfg_fs = DoorConfigFs(Arc::clone(fs));
    let raw_pools = read_pools(&cfg_fs, paths, &is_time_zone).map_err(|e| e.to_string())?;
    if !raw_pools.contains_key(pool_name) {
        return Ok(None);
    }
    let mut pools = BTreeMap::new();
    for (k, v) in raw_pools {
        if let Some(def) = PoolDefinition::from_json(&v) {
            pools.insert(k, def);
        }
    }
    let (sticky, sticky_problem) =
        read_sticky_pick(&cfg_fs, Path::new(&paths.usage_picks_file), dir);
    let records = read_identity_records(&StdCorePorts, &paths.identities_dir);
    let id_of = |name: &str| identity_id_in(&records, name).ok().flatten();
    let graph = rank_pool_graph(&RankPoolGraphInput {
        fs: &cfg_fs,
        paths,
        pools: &pools,
        pool_name,
        now_ms,
        sticky: sticky.as_ref(),
        resuming: false,
        resume_context_tokens: None,
        committed_context_tokens: None,
        identity_id_of: &id_of,
        provider_of: None,
    })
    .map_err(|e| e.to_string())?;
    let missing_names: Vec<String> = graph.missing.into_iter().map(|m| m.identity).collect();
    let report = PoolPickReport::from_ranking(
        pool_name,
        dir,
        &graph.ranking,
        missing_names,
        sticky_problem,
    );
    Ok(Some(report.to_json()))
}

/// Collects agent-tree session summaries across configured identities.
///
/// # Errors
///
/// Propagates session lookup failures (e.g. unknown identity filter).
pub fn collect_door_session_list(
    fs: &Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    filter_identity: Option<&str>,
    include_all: bool,
) -> Result<Vec<AgentTreeSessionItem>, String> {
    let idents = door_identity_store_inputs(fs, paths);
    let list: Vec<SessionSummary> =
        collect_session_list(&StdCorePorts, &idents, filter_identity, include_all)
            .map_err(|e| e.message)?;
    Ok(list
        .into_iter()
        .map(|summary| AgentTreeSessionItem {
            identities: summary.identities.clone(),
            summary,
        })
        .collect())
}

/// Resolves and loads one agent-tree session view across configured identities.
///
/// # Errors
///
/// Propagates lookup or ambiguous session prefix errors.
pub fn collect_door_session_show(
    fs: &Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    session_query: &str,
    only_identity: Option<&str>,
) -> Result<SessionView, String> {
    let idents = door_identity_store_inputs(fs, paths);
    show_session(&StdCorePorts, &idents, session_query, only_identity, &[]).map_err(|e| e.message)
}

// ---------------------------------------------------------------------------
// Daemon assembly & runtime configuration
// ---------------------------------------------------------------------------

/// Injectable runtime hooks decoupling CLI-only commands and providing deterministic test seams.
#[derive(Clone, Default)]
pub struct FrontDoorRuntimeHooks {
    pub version: Option<String>,
    pub check_for_update: Option<CheckForUpdateFn>,
    pub resolve_launch: Option<ResolveLaunchFn>,
    pub supervised_rc_lookup: Option<RcLocalLookupFn>,
    pub launched_rc_lookup: Option<RcLocalLookupFn>,
    pub spawn_headroom_supervisor: Option<SpawnHeadroomSupervisorFn>,
    pub probe_anthropic_usage: Option<AnthropicUsageProbeFn>,
    pub open_window: Option<WindowOpenerFn>,
    pub run_job: Option<JobRunnerFn>,
    pub dns_lookup: Option<Arc<DoorLookup>>,
    pub upstream_for: Option<UpstreamForFn>,
    pub retire: Option<watch::Receiver<bool>>,
    pub tick_limit: Option<u64>,
    pub enable_keepers: bool,
    pub idle_shutdown_minutes: Option<u64>,
    pub preferred_provider_port: Option<u16>,
    pub preferred_connect_port: Option<u16>,
    pub preferred_direct_port: Option<u16>,
}

impl std::fmt::Debug for FrontDoorRuntimeHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrontDoorRuntimeHooks")
            .field("enable_keepers", &self.enable_keepers)
            .field("tick_limit", &self.tick_limit)
            .field("idle_shutdown_minutes", &self.idle_shutdown_minutes)
            .finish_non_exhaustive()
    }
}

/// Top-level configuration passed to [`assemble_front_door`] and [`run_front_door_daemon`].
#[derive(Clone, Debug)]
pub struct FrontDoorRuntimeConfig {
    pub paths: LayoutPaths,
    pub home_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub hooks: FrontDoorRuntimeHooks,
}

impl FrontDoorRuntimeConfig {
    /// Builds a production [`FrontDoorRuntimeConfig`] from the current process environment.
    #[must_use]
    pub fn from_process_env(paths: LayoutPaths) -> Self {
        let hooks = FrontDoorRuntimeHooks {
            enable_keepers: true,
            ..FrontDoorRuntimeHooks::default()
        };
        Self {
            paths,
            home_dir: real_home_dir(),
            env: current_process_env_map(),
            hooks,
        }
    }
}

/// Fully wired frontdoor daemon components ready to run [`run_front_door_supervisor`].
pub struct AssembledFrontDoor {
    pub pid: u32,
    pub control_token: String,
    pub generation: String,
    pub ports: FrontDoorSupervisorPorts,
    pub events: DoorEventHub,
    pub registry: Arc<crate::registry::LiveSessionRegistry>,
    pub usage_store: Arc<DoorUsageStore>,
    pub observations: Arc<TargetObservationStore>,
    pub rc_tracker: Arc<RcSessionTracker>,
    pub rc_stream_hub: Arc<RcStreamHub>,
    pub rc_self_host: Option<RealRcSelfHostHandle>,
    pub rc_tap_mirror: Arc<RealRcTapMirror>,
    pub retire_tx: watch::Sender<bool>,
    pub handover_tx: watch::Sender<bool>,
    pub direct_port: Arc<Mutex<u16>>,
    pub provider_port: Arc<Mutex<u16>>,
    pub idle_shutdown_minutes: u64,
    pub tick_limit: Option<u64>,
    /// The CONNECT surface once it is up, whose open tunnels a signalled door reports.
    pub connect_server: Arc<OnceLock<Arc<ConnectServerHandle>>>,
    catalogue_keeper: Arc<CatalogueKeeper>,
    quota_expiring: Arc<QuotaExpiringPublisher>,
    window_ports: Arc<WindowKeeperPorts>,
    job_ports: Arc<JobKeeperPorts>,
    headroom_keeper: Option<Arc<HeadroomKeeper>>,
    enable_keepers: bool,
    handover_door_fs: Arc<dyn DoorFs>,
    handover_paths: LayoutPaths,
}

impl std::fmt::Debug for AssembledFrontDoor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssembledFrontDoor")
            .field("pid", &self.pid)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

fn identity_name_map_of(fs: &Arc<dyn DoorFs>, paths: &LayoutPaths) -> HashMap<String, String> {
    let _ = fs;
    read_identity_records(&StdCorePorts, &paths.identities_dir)
        .into_iter()
        .filter_map(|r| Some((r.id, r.name?)))
        .collect()
}

fn resolve_default_claude_bin(home_dir: &Path, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let versions_dir = home_dir.join(".claude").join("versions");
    let entries = read_versions_dir_entries(&versions_dir);
    let path_dirs = split_path_env(env);
    let own_exec = own_executable().unwrap_or_else(|_| PathBuf::from("agent-shim"));
    discover_claude_binary(
        &versions_dir,
        &entries,
        &path_dirs,
        &find_executable_in_dir,
        env.get("AGENT_SHIM_CLAUDE_VERSION").map(String::as_str),
        &|p| is_own_binary(&StdCorePorts, p, &own_exec, None),
    )
    .ok()
    .map(|b| PathBuf::from(b.path))
}

fn default_claude_print_probe(
    fs: Arc<dyn DoorFs>,
    paths: LayoutPaths,
    env: BTreeMap<String, String>,
    home_dir: PathBuf,
) -> AnthropicUsageProbeFn {
    Arc::new(move |identity_id| {
        let fs = Arc::clone(&fs);
        let paths = paths.clone();
        let env = env.clone();
        let home_dir = home_dir.clone();
        Box::pin(async move {
            let Some(bin) = resolve_default_claude_bin(&home_dir, &env) else {
                return Err("no claude executable found for Anthropic usage probe".to_owned());
            };
            let _ = fs;
            let mut child_env = env;
            child_env.insert(
                "CLAUDE_CONFIG_DIR".to_owned(),
                PathBuf::from(&paths.identities_dir)
                    .join(&identity_id)
                    .to_string_lossy()
                    .into_owned(),
            );
            let launch = ClaudePrintLaunch {
                bin,
                cwd: home_dir,
                env: child_env,
            };
            let (_abort_tx, abort_rx) = AbortHandle::new();
            probe_usage(&launch, Duration::from_secs(30), abort_rx)
                .await
                .map_err(|e| e.to_string())
        })
    })
}

fn default_claude_print_opener(
    paths: LayoutPaths,
    env: BTreeMap<String, String>,
    home_dir: PathBuf,
) -> WindowOpenerFn {
    Arc::new(move |identity_id| {
        let paths = paths.clone();
        let env = env.clone();
        let home_dir = home_dir.clone();
        Box::pin(async move {
            let Some(bin) = resolve_default_claude_bin(&home_dir, &env) else {
                return Err("no claude executable found for window opening".to_owned());
            };
            let mut child_env = env;
            child_env.insert(
                "CLAUDE_CONFIG_DIR".to_owned(),
                PathBuf::from(&paths.identities_dir)
                    .join(&identity_id)
                    .to_string_lossy()
                    .into_owned(),
            );
            let launch = ClaudePrintLaunch {
                bin,
                cwd: home_dir,
                env: child_env,
            };
            let (_abort_tx, abort_rx) = AbortHandle::new();
            open_window(&launch, Duration::from_secs(60), abort_rx)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    })
}

fn default_claude_print_job_runner(
    paths: LayoutPaths,
    env: BTreeMap<String, String>,
    home_dir: PathBuf,
) -> JobRunnerFn {
    Arc::new(move |identity_id, _job_name, def| {
        let paths = paths.clone();
        let env = env.clone();
        let home_dir = home_dir.clone();
        Box::pin(async move {
            let Some(bin) = resolve_default_claude_bin(&home_dir, &env) else {
                return Err("no claude executable found to run job".to_owned());
            };
            let mut child_env = env;
            child_env.insert(
                "CLAUDE_CONFIG_DIR".to_owned(),
                PathBuf::from(&paths.identities_dir)
                    .join(&identity_id)
                    .to_string_lossy()
                    .into_owned(),
            );
            let launch = ClaudePrintLaunch {
                bin,
                cwd: if def.cwd.is_empty() {
                    home_dir
                } else {
                    PathBuf::from(&def.cwd)
                },
                env: child_env,
            };
            let opts = agent_shim_claude_print::operations::RunJobOptions {
                prompt: def.prompt,
                model: def.model,
                allowed_tools: def.allowed_tools,
                timeout: Duration::from_secs(300),
            };
            let (_abort_tx, abort_rx) = AbortHandle::new();
            run_job(&launch, &opts, abort_rx)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    })
}

/// Assembles all frontdoor subsystems, surfaces, keepers, and supervisor ports without yet starting
/// the supervisor accept loop.
///
/// # Errors
///
/// Returns a descriptive error string if CA generation/loading, DNS setup, or control-token
/// preparation fails.
#[allow(clippy::too_many_lines)]
pub fn assemble_front_door(config: FrontDoorRuntimeConfig) -> Result<AssembledFrontDoor, String> {
    let pid = std::process::id();
    let paths = config.paths;
    let home_dir = config.home_dir;
    let clean_env = scrub_supervisor_env(&config.env);
    let hooks = config.hooks;

    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    // The directory holds only files that are owner-only themselves, and keeps the default mode.
    fs.mkdirp(Path::new(&paths.frontdoor_dir))
        .map_err(|e| format!("failed to prepare frontdoor dir: {e}"))?;
    fs.mkdir_private(Path::new(&paths.frontdoor_sessions_dir))
        .map_err(|e| format!("failed to prepare sessions dir: {e}"))?;

    let ca_store = FsCaStore {
        ca_dir: PathBuf::from(&paths.frontdoor_ca_dir),
        ca_cert_file: PathBuf::from(&paths.frontdoor_ca_cert_file),
        ca_key_file: PathBuf::from(&paths.frontdoor_ca_key_file),
    };
    let ca = ensure_ca(&ca_store, || generate_ca(now_unix_secs()))
        .map_err(|e| format!("failed to prepare frontdoor CA: {e}"))?;
    let leaf_cache = Arc::new(LeafCache::new(ca));

    let lookup = match hooks.dns_lookup {
        Some(custom) => custom,
        None => {
            let dns_cfg = DnsConfig::system().unwrap_or_default();
            Arc::new(DoorLookup::with_config(dns_cfg))
        }
    };
    let dialer = Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        lookup,
    ));
    let http_client = Arc::new(PooledHttpClient::new(Arc::clone(&dialer)));
    let upstream_fetch: Arc<dyn UpstreamFetch> =
        Arc::new(PooledUpstreamFetch::new(Arc::clone(&http_client)));

    let control_token = random_uuid_v4();
    let generation = random_uuid_v4();
    let codex_home = PathBuf::from(&paths.frontdoor_dir)
        .join(CODEX_HOME_NAME)
        .to_string_lossy()
        .into_owned();
    let hop_secret = random_uuid_v4();
    let direct_port_cell = Arc::new(Mutex::new(hooks.preferred_direct_port.unwrap_or(0)));
    let provider_port_cell = Arc::new(Mutex::new(hooks.preferred_provider_port.unwrap_or(0)));
    let now_f64: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(now_epoch_ms_f64);
    let now_u64: Arc<dyn Fn() -> u64 + Send + Sync> = Arc::new(now_epoch_ms_u64);
    let log_paths = paths.clone();
    // What the door's parts write names the door; the supervisor's own lines say which door they are about themselves.
    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |line| {
        append_door_log(&log_paths, &format!("frontdoor {pid}: {line}"));
    });
    let supervisor_log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new({
        let paths = paths.clone();
        move |line| append_door_log(&paths, line)
    });

    let registry = Arc::new(crate::registry::LiveSessionRegistry::new(
        Arc::clone(&fs),
        PathBuf::from(&paths.frontdoor_sessions_dir),
    ));
    let events = DoorEventHub::new();
    let launch_pub = Arc::new(LaunchEventPublisher::new(&events, Arc::clone(&now_f64)));
    let door_health = Arc::new(DoorHealthSinkAdapter(DoorHealthPublisher::new(
        &events,
        Arc::clone(&now_f64),
        pid,
    )));

    let fanout = rc_fanout_on_door_hub(&RcEventFanout::new(), &events);
    let rc_live_usage = Arc::new(RcLiveUsage::new(&events, Arc::clone(&now_f64)));
    let session_events = RcSessionEventLog::new(generation.clone(), 500)?;

    let accounts = Arc::new(CachedAccountReader::new(Arc::clone(&fs), &paths));
    let observations = Arc::new(TargetObservationStore::seed(&fs, &paths));

    let name_lookup: IdentityNameLookup = {
        let f = Arc::clone(&fs);
        let p = paths.clone();
        Arc::new(move |id| identity_name_map_of(&f, &p).remove(id))
    };

    let usage_store = DoorUsageStore::new(
        Arc::clone(&fs),
        paths.clone(),
        pid,
        Arc::clone(&now_f64),
        Arc::clone(&accounts),
        Arc::clone(&observations),
        Arc::clone(&name_lookup),
        &events,
        Arc::clone(&log),
    );

    let initial_snapshots = list_usage_snapshots(
        &DoorConfigFs(Arc::clone(&fs)),
        Path::new(&paths.usage_snapshots_dir),
    )
    .unwrap_or_default();
    let quota_expiring = Arc::new(QuotaExpiringPublisher::new(
        &events,
        &initial_snapshots,
        Arc::clone(&now_f64),
        Arc::clone(&name_lookup),
    ));

    let async_creds = Arc::new(RealAsyncCredentialPort::new(false));
    let shared_cred_resolver = Arc::new(SharedCredentialResolver::new());
    let quota_refresher = Arc::new(QuotaRefresher::new(QuotaRefresherDeps {
        lookup: create_provider_lookup(
            Arc::clone(&fs),
            paths.clone(),
            clean_env.clone(),
            Arc::clone(&async_creds) as Arc<dyn crate::provider_route::AsyncCredentialPort>,
            Arc::clone(&shared_cred_resolver),
        ),
        http: Arc::new(UpstreamQuotaHttp(Arc::clone(&upstream_fetch))),
        read_quota: {
            let f = Arc::clone(&fs);
            let p = paths.clone();
            Arc::new(move |identity, provider| {
                let cfg_fs = DoorConfigFs(Arc::clone(&f));
                let snap =
                    read_usage_snapshot(&cfg_fs, Path::new(&p.usage_snapshots_dir), identity)
                        .map_err(|e| e.detail)?;
                Ok(snap.and_then(|s| s.providers.get(provider).and_then(|st| st.quota.clone())))
            })
        },
        record: {
            let us = Arc::clone(&usage_store);
            Arc::new(move |identity, provider, quota| {
                us.record_quota(identity, provider, quota.clone())
            })
        },
        now_ms: Arc::clone(&now_f64),
        log: Arc::new({
            let l = Arc::clone(&log);
            move |msg| l(msg)
        }),
    }));
    usage_store.bind_quota_refresher(Arc::clone(&quota_refresher));

    // Self-hosted RC & tap mirror setup
    let tap_mirror = create_real_rc_tap_mirror(
        paths.clone(),
        Arc::clone(&fs),
        RcDialTarget::default_anthropic(),
        Arc::clone(&http_client),
        Some(Arc::clone(&log)),
    );

    let launch_version_of_reg = {
        let reg = Arc::clone(&registry);
        Arc::new(move |launch: &FrontDoorLaunch| reg.claude_version_of(*launch))
    };

    let rc_self_host = rc_self_host_from_env(&clean_env).then(|| {
        create_real_rc_self_host_surface(RealRcSelfHostConfig {
            paths: paths.clone(),
            door_pid: pid,
            fs: Arc::clone(&fs),
            client: Arc::clone(&http_client),
            env: clean_env.clone(),
            upstream_target: RcDialTarget::default_anthropic(),
            launch_version_of: launch_version_of_reg,
            log: Some(Arc::clone(&log)),
        })
    });

    let rc_cred_store: Arc<dyn RcCredentialStore> = Arc::new(FsRcCredentialStore::new(
        Arc::clone(&fs),
        PathBuf::from(&paths.frontdoor_rc_credentials_dir),
    ));
    let mut tracker_cfg = RcTrackerConfig {
        store: Some(Arc::clone(&rc_cred_store)),
        ..RcTrackerConfig::default()
    };
    let tracker_events = session_events.clone();
    tracker_cfg.hooks.on_transition = Some(Arc::new(move |t| {
        tracker_events.append(t.clone());
    }));
    tracker_cfg = tap_mirror.tapping(tracker_cfg);
    let rc_tracker = RcSessionTracker::new(tracker_cfg);

    let dial_factory_target = Arc::new({
        let p_cell = Arc::clone(&provider_port_cell);
        let self_host_on = rc_self_host.is_some();
        move || {
            if self_host_on {
                let p = *p_cell.lock().unwrap();
                (p > 0).then(|| RcDialTarget::new("127.0.0.1", p, true))
            } else {
                None
            }
        }
    });
    let late_dial: Arc<dyn RcEventDial> = Arc::new(LateRcEventDial::new(
        {
            let target_fn = Arc::clone(&dial_factory_target);
            Arc::new(move || target_fn())
        },
        Arc::new({
            let client = Arc::clone(&http_client);
            move |target| {
                Arc::new(RealRcEventDial::new(target, Arc::clone(&client), 15_000))
                    as Arc<dyn RcEventDial>
            }
        }),
    ));
    let late_stream_dial: Arc<dyn RcStreamDial> = Arc::new(LateRcStreamDial::new(
        Arc::new(move || dial_factory_target()),
        Arc::new({
            let client = Arc::clone(&http_client);
            move |target| {
                Arc::new(RealRcStreamDial::new(target, Arc::clone(&client), 30_000))
                    as Arc<dyn RcStreamDial>
            }
        }),
    ));
    tap_mirror.bind(
        Arc::clone(&rc_tracker) as Arc<dyn crate::rc_writes::RcWriteStatePort>,
        Arc::clone(&late_dial),
    );

    let rc_stream_hub = RcStreamHub::new(RcStreamHubConfig {
        dial: late_stream_dial,
        fanout: fanout.clone(),
        tracker: Arc::clone(&rc_tracker),
        store: Some(rc_cred_store),
        backoff_ms: vec![1_000, 2_000, 5_000, 10_000],
        presence_interval_ms: RC_PRESENCE_INTERVAL_MS,
        client_id: format!("door-{pid}"),
        on_receipt_error: Some(Arc::clone(&log)),
    });

    let self_host_handle_ref = rc_self_host.as_ref().map(|h| Arc::clone(&h.surface));
    let reg_reader = Arc::new(RcSessionRegistryReader::new(
        Arc::new(RealRcSessionRegistryFs),
        Arc::new({
            let p = paths.clone();
            move || rc_registry_identities_of(&p)
        }),
        Arc::new(real_is_process_running),
    ));

    let self_host_version_fn: RcSessionStringResolver = Arc::new({
        let sh = self_host_handle_ref.clone();
        move |sid| sh.as_ref().and_then(|s| s.launch_version_of(sid))
    });
    let is_observed: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new({
        let t = Arc::clone(&rc_tracker);
        move |sid| t.status_of(Some(sid)).into_iter().next().is_some()
    });
    let rc_commands = RcSessionCommands::new(RcSessionCommandDeps {
        supervised_of: hooks
            .supervised_rc_lookup
            .clone()
            .unwrap_or_else(|| Arc::new(|_| Box::pin(async { HashMap::new() }))),
        launched_of: hooks
            .launched_rc_lookup
            .clone()
            .unwrap_or_else(|| Arc::new(|_| Box::pin(async { HashMap::new() }))),
        self_host_version_of: self_host_version_fn,
        is_observed,
        self_host: RcSelfHostCommandDeps {
            fanout: fanout.clone(),
            state: Arc::clone(&rc_tracker) as Arc<dyn crate::rc_writes::RcWriteStatePort>,
            dial: Arc::clone(&late_dial),
            default_wait_ms: 15_000,
        },
    });
    let rc_runtime: Arc<dyn RcRuntimePort> = Arc::new(LiveRcRuntime {
        tracker: Arc::clone(&rc_tracker),
        dial: Arc::clone(&late_dial),
        registry: Some(reg_reader),
        identity_name_of: Arc::clone(&name_lookup),
        live_usage: Arc::clone(&rc_live_usage),
        commands: rc_commands,
    });

    // Headroom decision & routing reader
    let routing_reader =
        RoutingSettingReader::new(Arc::clone(&fs), PathBuf::from(&paths.headroom_routing_file));
    let headroom_decision = Arc::new(HeadroomDecision::new(Arc::new(move || {
        routing_reader
            .read()
            .unwrap_or_else(|_| empty_routing_setting())
    })));
    let trust_ports: Arc<dyn crate::headroom_routing::HeadroomSocketTrustPorts> =
        Arc::new(RealHeadroomSocketTrust);
    let paths_hr = paths.clone();
    let fs_hr = Arc::clone(&fs);
    let trust_hr = Arc::clone(&trust_ports);
    let headroom_socket = Arc::new(move || {
        let state = read_headroom_state(fs_hr.as_ref(), Path::new(&paths_hr.headroom_state_file))?;
        let sock = state.socket_path?;
        Some(verify_headroom_socket(Path::new(&sock), trust_hr.as_ref()))
    });

    // Codex + HTTP provider route resolution
    let mut codex_env = clean_env.clone();
    codex_env.insert("CODEX_HOME".to_owned(), codex_home.clone());
    let codex_ports = build_codex_route_ports(
        Arc::clone(&fs),
        &paths,
        Arc::clone(&http_client),
        Arc::clone(&usage_store),
        &codex_env,
        &home_dir,
        Arc::clone(&now_f64),
        Arc::clone(&log),
    );

    let main_loop_record = Arc::new(MainLoopRouteRecord::new(
        Arc::new({
            let reg = Arc::clone(&registry);
            move |launch| reg.holds_launch(launch)
        }),
        Arc::new(FsMainLoopRouteStore::new(
            Arc::clone(&fs),
            PathBuf::from(&paths.frontdoor_sessions_dir),
        )),
        Arc::clone(&log),
    ));

    let cat_owner = CatalogueOwner {
        pid,
        generation: generation.clone(),
    };
    let (read_cat_cache, read_cat_settings, cred_fp_reader) = keeper_catalogue_readers(
        Arc::clone(&fs),
        paths.clone(),
        cat_owner.clone(),
        codex_env.clone(),
        home_dir.to_string_lossy().into_owned(),
    );
    let cat_fetch_impl = Arc::new(crate::keepers::UpstreamCatalogueFetch(Arc::clone(
        &upstream_fetch,
    )));
    let cat_status_pub = catalogue_status_publisher(
        Arc::clone(&fs),
        paths.clone(),
        cat_owner.clone(),
        Arc::clone(&now_f64),
    );
    let catalogue_keeper = Arc::new(CatalogueKeeper::new(CatalogueKeeperDeps {
        supervisor_pid: pid,
        providers: Arc::new({
            let f = Arc::clone(&fs);
            let p = paths.clone();
            move || {
                let cfg_fs = DoorConfigFs(Arc::clone(&f));
                let items = list_providers(&cfg_fs, &p, &parse_url, &mut |_, _| {})
                    .map_err(|e| e.to_string())?;
                Ok(items.into_iter().map(|e| (e.name, e.provider)).collect())
            }
        }),
        read_cache: read_cat_cache,
        read_settings: read_cat_settings,
        refresh: Arc::new({
            let f = Arc::clone(&fs);
            let p = paths.clone();
            let o = cat_owner;
            let cf = Arc::clone(&cat_fetch_impl) as Arc<dyn crate::keepers::CatalogueFetch>;
            let cp =
                Arc::clone(&async_creds) as Arc<dyn crate::provider_route::AsyncCredentialPort>;
            let sr = Arc::clone(&shared_cred_resolver);
            let ce = codex_env;
            let n = Arc::clone(&now_f64);
            let codex_auth: Arc<dyn crate::codex::CodexAuthStore> =
                Arc::new(CodexCliAuthStore::new(
                    PathBuf::from(&codex_home).join("auth.json"),
                    CodexCliAuthPorts {
                        fs: Arc::new(RealCodexAuthFs),
                        fetch: Arc::clone(&upstream_fetch),
                        now_ms: Arc::clone(&now_f64),
                        temp_suffix: format!("cat-{pid}"),
                    },
                ));
            move |name| {
                let deps = RefreshCatalogueDeps {
                    paths: p.clone(),
                    fs: Arc::clone(&f),
                    owner: Some(o.clone()),
                    fetch: Arc::clone(&cf),
                    cred_port: Arc::clone(&cp),
                    resolver: Arc::clone(&sr),
                    env: ce.clone(),
                    codex_auth: Some(Arc::clone(&codex_auth)),
                    codex_version: None,
                    now_ms: Arc::clone(&n),
                    write_binding: None,
                };
                Box::pin(async move {
                    refresh_provider_catalogue(&name, &deps)
                        .await
                        .map(|_| ())
                        .map_err(Into::into)
                })
            }
        }),
        credential_fingerprint: Some(cred_fp_reader),
        now_ms: Arc::clone(&now_f64),
        log: Arc::new({
            let l = Arc::clone(&log);
            move |msg| l(msg)
        }),
        publish_status: Some(cat_status_pub),
    }));

    let catalogue_models = Arc::new(CachingCatalogueModels::new(
        Arc::clone(&fs),
        PathBuf::from(&paths.catalogue_dir),
    ));

    let models_for: ModelsForFn = {
        let reg = Arc::clone(&registry);
        Arc::new(move |session_id| session_id.and_then(|sid| reg.models_of(sid)))
    };
    let usage_snapshot_of: UsageSnapshotOfFn = {
        let f = Arc::clone(&fs);
        let p = paths.clone();
        Arc::new(move |identity_id| {
            identity_id.and_then(|id| {
                let cfg_fs = DoorConfigFs(Arc::clone(&f));
                read_usage_snapshot(&cfg_fs, Path::new(&p.usage_snapshots_dir), id)
                    .ok()
                    .flatten()
            })
        })
    };
    let observations_fn: ObservationOfFn = {
        let obs = Arc::clone(&observations);
        Arc::new(move |identity_id| Some(obs.observe(identity_id)))
    };
    let selector_state: Arc<dyn SelectorStateLookup> = Arc::new(DoorSelectorStateLookup {
        fs: Arc::clone(&fs),
        paths: paths.clone(),
        accounts: Arc::clone(&accounts),
        now_ms: Arc::clone(&now_f64),
    });
    let sel_for_jobs = Arc::clone(&selector_state);

    let route_overrides_fn: Arc<dyn Fn() -> RouteOverridesRead + Send + Sync> = {
        let f = Arc::clone(&fs);
        let p = paths.clone();
        Arc::new(move || {
            let cfg_fs = DoorConfigFs(Arc::clone(&f));
            match read_canonical_route_overrides(&cfg_fs, &p) {
                Ok(v) => RouteOverridesRead::Table(v),
                Err(err) => RouteOverridesRead::Fault(err.to_string()),
            }
        })
    };

    let inner_resolve = create_provider_route_resolver(Arc::new(ProviderRouteResolverDeps {
        fs: Arc::clone(&fs),
        paths: paths.clone(),
        http_client: Arc::clone(&http_client),
        upstream_fetch: Arc::clone(&upstream_fetch),
        credentials: Arc::clone(&async_creds)
            as Arc<dyn crate::provider_route::AsyncCredentialPort>,
        codex_ports,
        env: clean_env.clone(),
        direct_port: Arc::new({
            let dp = Arc::clone(&direct_port_cell);
            move || *dp.lock().unwrap()
        }),
        now_ms: Arc::clone(&now_f64),
        log: Arc::clone(&log),
        main_loop_routes: main_loop_record,
        models_for: Some(models_for),
        targets: None,
        usage_snapshot_of: Some(usage_snapshot_of),
        observations: Some(observations_fn),
        account_moves: None,
        rc_self_host_route: self_host_handle_ref.as_ref().map(|s| Arc::clone(&s.route)),
        catalogue_fetch: Some(catalogue_fetch_from_upstream(Arc::clone(&upstream_fetch))),
        catalogue_models: Some(catalogue_models),
        observe_anthropic_passthrough: None,
        identity_name_of: Some(Arc::clone(&name_lookup)),
        route_overrides: Some(route_overrides_fn),
        selector_state: Some(selector_state),
        messages_body_limit_bytes: None,
    }));

    let resolve_route = refusing_local_state_faults(
        rc_observing_resolver(
            inner_resolve,
            Arc::clone(&rc_tracker),
            Some(Arc::clone(&rc_stream_hub)),
        ),
        Arc::clone(&log),
    );

    let custody = Arc::new(CredentialCustody::new());
    let usage_observer = create_usage_middleware(UsageMiddlewareDeps {
        record: Arc::new({
            let us = Arc::clone(&usage_store);
            move |rec, _ev| us.record(&rec)
        }),
        now: Arc::clone(&now_u64),
        log: Arc::clone(&log),
    });

    // Lending rewriters for CONNECT + web search
    let lending_identities: IdentitiesFn = Arc::new({
        let f = Arc::clone(&fs);
        let p = paths.clone();
        move || {
            let cfg_fs = DoorConfigFs(Arc::clone(&f));
            list_identities(&cfg_fs, &p, &is_time_zone)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|e| {
                    let v = e.identity?;
                    let grants = grants_from_value(&v);
                    Some(LendingIdentity {
                        id: e.id,
                        name: e.name,
                        grants,
                        tool_logins: parse_tool_logins(&v),
                    })
                })
                .collect()
        }
    });
    let lender_login_port: Arc<dyn LenderLoginPort + Send + Sync> =
        Arc::new(DoorLenderLoginPort::new(Arc::clone(&fs)));
    let bearer_of: crate::lending::BearerOfFn = Arc::new({
        let lp = Arc::clone(&lender_login_port);
        let dir = paths.identities_dir.clone();
        let now_fn = Arc::clone(&now_u64);
        move |id| {
            let lp = Arc::clone(&lp);
            let dir = dir.clone();
            let now = now_fn();
            Box::pin(async move {
                let login = tokio::task::spawn_blocking(move || {
                    agent_shim_core::credentials::lending::read_lender_login(lp.as_ref(), &dir, &id)
                })
                .await
                .ok()
                .flatten()?;
                agent_shim_core::credentials::lending::lender_login_usable(&login, now, 60_000)
                    .then_some(login.token)
            })
        }
    });
    let identity_of_token: crate::lending::IdentityOfTokenFn = Arc::new({
        let reg = Arc::clone(&registry);
        move |tok| reg.identity_of(tok)
    });
    let lending_name_of: crate::lending::IdentityNameFn = Arc::new({
        let nl = Arc::clone(&name_lookup);
        move |id| nl(id).unwrap_or_else(|| id.to_owned())
    });
    let conn_owners: SharedConnectorOwners = Arc::new(Mutex::new(ConnectorOwnersMemo::default()));
    let conn_http_get = connector_http_get_from_fetch(Arc::clone(&upstream_fetch));

    let artifact_rewriter = artifact_authorization_rewriter(Arc::new(ArtifactLendingDeps {
        identity_of_token: Arc::clone(&identity_of_token),
        lenders: Arc::new({
            let li = Arc::clone(&lending_identities);
            move |borrower| {
                li().into_iter()
                    .filter(|i| {
                        i.id != borrower
                            && i.grants.iter().any(|g| {
                                g.to == borrower && g.features.iter().any(|f| f == "artifacts")
                            })
                    })
                    .map(|i| ArtifactLender {
                        id: i.id,
                        name: i.name,
                    })
                    .collect()
            }
        }),
        bearer_of: Arc::clone(&bearer_of),
        http: Arc::new(FetchArtifactHttp::new(
            Arc::clone(&upstream_fetch),
            ANTHROPIC_ORIGIN,
        )),
        name_of: Arc::clone(&lending_name_of),
        on_lent: None,
        log: Some(Arc::new({
            let l = Arc::clone(&log);
            move |msg| l(msg)
        })),
    }));

    let connector_proxy_rewriter =
        connector_proxy_authorization_rewriter(Arc::new(ConnectorProxyAuthDeps {
            identity_of_token: Arc::clone(&identity_of_token),
            identities: Arc::clone(&lending_identities),
            identities_dir: paths.identities_dir.clone(),
            login_port: Arc::clone(&lender_login_port),
            now_ms: Arc::clone(&now_u64),
            owners: Arc::clone(&conn_owners),
            lender_connector_ids: create_lender_connector_id_lookup(
                Arc::clone(&conn_http_get),
                ANTHROPIC_ORIGIN.to_owned(),
                Arc::clone(&bearer_of),
                Arc::clone(&now_f64),
            ),
        }));

    let tool_surface_rewriter =
        tool_surface_authorization_rewriter(Arc::new(ToolSurfaceAuthDeps {
            identity_of_token: Arc::clone(&identity_of_token),
            identities: Arc::clone(&lending_identities),
            identities_dir: paths.identities_dir.clone(),
            login_port: Arc::clone(&lender_login_port),
            now_ms: Arc::clone(&now_u64),
            on_lent: None,
        }));

    let merge_connector_list = wired_merge_connector_list(Arc::new(ConnectorListMergeDeps {
        http_get: conn_http_get,
        api_base: ANTHROPIC_ORIGIN.to_owned(),
        connector_lenders: Arc::new({
            let li = Arc::clone(&lending_identities);
            move |borrower| {
                li().into_iter()
                    .filter(|i| {
                        i.id != borrower
                            && i.grants.iter().any(|g| {
                                g.to == borrower && g.features.iter().any(|f| f == "connectors")
                            })
                    })
                    .map(|i| (i.id, i.name))
                    .collect()
            }
        }),
        lender_bearer: bearer_of,
        name_of: lending_name_of,
        owners: conn_owners,
        log: Some(Arc::new({
            let l = Arc::clone(&log);
            move |msg| l(msg)
        })),
    }));

    let lend_web_search = wired_lend_web_search(
        lending_identities,
        paths.identities_dir.clone(),
        lender_login_port,
        Arc::clone(&now_u64),
        None,
    );

    let (client_pipeline, direct_pipeline) = create_door_pipelines(DoorPipelineDeps {
        resolve_route,
        registry: Arc::clone(&registry),
        headroom_socket,
        hop_secret,
        headroom_decision,
        custody,
        response_observers: vec![usage_observer],
        canonical_provider: Arc::new({
            let f = Arc::clone(&fs);
            let p = paths.clone();
            move |name| {
                let cfg_fs = DoorConfigFs(Arc::clone(&f));
                let aliases = read_provider_aliases(&cfg_fs, &p).unwrap_or_default();
                canonical_provider_name(
                    name,
                    &|n| {
                        read_provider(&cfg_fs, &p, n, &parse_url)
                            .ok()
                            .flatten()
                            .is_some()
                    },
                    &|| aliases.clone(),
                )
            }
        }),
        now: Arc::clone(&now_u64),
        log: Arc::clone(&log),
        merge_connector_list: Some(merge_connector_list),
        lend_web_search: Some(lend_web_search),
    });

    let (retire_tx, default_retire_rx) = watch::channel(false);
    let retire_rx = hooks.retire.unwrap_or(default_retire_rx);
    let (handover_tx, handover_rx) = watch::channel(false);

    let door_api_surface = create_door_api_surface(Arc::new(DoorApiDeps {
        version: hooks
            .version
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned()),
        expected_token: control_token.clone(),
        paths: paths.clone(),
        fs: Arc::clone(&fs),
        door_pid: pid,
        now_ms: Arc::clone(&now_f64),
        is_running: Arc::new(real_is_process_running),
        socket_trust: trust_ports,
        keychain: Arc::new(RealDoorKeychainPort),
        rc: Arc::clone(&rc_runtime),
        fanout,
        session_events,
        events: events.clone(),
        restart_door: {
            let h_tx = handover_tx.clone();
            let r_tx = retire_tx.clone();
            Arc::new(move || {
                #[cfg(unix)]
                {
                    let _ = h_tx.send(true);
                    let _ = &r_tx;
                }
                #[cfg(not(unix))]
                {
                    let _ = r_tx.send(true);
                    let _ = &h_tx;
                }
            })
        },
        refresh_catalogues: {
            let ck = Arc::clone(&catalogue_keeper);
            Arc::new(move || {
                let _ = ck.tick();
            })
        },
        check_for_update: hooks.check_for_update.unwrap_or_else(|| {
            Arc::new(|| {
                Box::pin(async {
                    Err(UpdateCheckError::Internal(
                        "self-update check is invoked through `agent-shim update`".to_owned(),
                    ))
                })
            })
        }),
        check_report: {
            let f = Arc::clone(&fs);
            let p = paths.clone();
            let e = clean_env.clone();
            let hd = home_dir.clone();
            let acc = Arc::clone(&accounts);
            Arc::new(move |dir, prov| {
                let f = Arc::clone(&f);
                let p = p.clone();
                let e = e.clone();
                let hd = hd.clone();
                let acc = Arc::clone(&acc);
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        collect_door_check_report(
                            &f,
                            &p,
                            &e,
                            &hd,
                            &acc,
                            &dir,
                            prov.as_deref(),
                            None,
                        )
                    })
                    .await
                    .map_err(|err| err.to_string())?
                })
            })
        },
        doctor_report: {
            let f = Arc::clone(&fs);
            let p = paths.clone();
            let e = clean_env.clone();
            let hd = home_dir.clone();
            let acc = Arc::clone(&accounts);
            Arc::new(move || {
                let f = Arc::clone(&f);
                let p = p.clone();
                let e = e.clone();
                let hd = hd.clone();
                let acc = Arc::clone(&acc);
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        Ok(collect_door_doctor_report(&f, &p, &e, &hd, &acc, pid))
                    })
                    .await
                    .map_err(|err| err.to_string())?
                })
            })
        },
        codex_status: {
            let f = Arc::clone(&fs);
            let p = paths.clone();
            let hc = Arc::clone(&http_client);
            let n = Arc::clone(&now_f64);
            Arc::new(move || collect_codex_status(&f, &p, &hc, &n))
        },
        codex_logout: {
            let p = paths.clone();
            let hc = Arc::clone(&http_client);
            Arc::new(move || {
                let p = p.clone();
                let hc = Arc::clone(&hc);
                Box::pin(async move { run_codex_logout(p, hc).await })
            })
        },
        resolve_launch: hooks.resolve_launch.unwrap_or_else(|| {
            Arc::new(|_dir, _argv, _env| {
                Box::pin(async {
                    Err(DoorApiError::internal_error(
                        "launch resolution hook is unavailable in standalone door assembly",
                    ))
                })
            })
        }),
        pool_pick: {
            let f = Arc::clone(&fs);
            let p = paths.clone();
            let n = Arc::clone(&now_f64);
            Arc::new(move |pool, dir| collect_door_pool_pick(&f, &p, n(), pool, dir))
        },
        session_list: {
            let f = Arc::clone(&fs);
            let p = paths.clone();
            Arc::new(move |id, all| collect_door_session_list(&f, &p, id, all.unwrap_or(false)))
        },
        session_show: {
            let f = Arc::clone(&fs);
            let p = paths.clone();
            Arc::new(move |session, id| collect_door_session_show(&f, &p, session, id))
        },
        usage_snapshots_override: None,
        frontdoor_status_override: None,
    }));

    let rc_control_surface = create_rc_control_surface(Arc::new(RcControlDeps {
        expected_token: control_token.clone(),
        rc: rc_runtime,
    }));
    let rc_client_page = create_rc_client_page(control_token.clone());

    let client_http_handler: HttpServerHandler = build_frontdoor_http_handler(
        vec![door_api_surface, rc_control_surface, rc_client_page],
        Arc::new({
            let p = Arc::clone(&client_pipeline);
            move |req, _peer, cancel| {
                let pipeline = Arc::clone(&p);
                let method = req.method().clone();
                let url = req.uri().to_string();
                let headers = req.headers().clone();
                let body = req.into_body();
                Box::pin(
                    async move { serve_routed(method, url, headers, body, cancel, pipeline).await },
                )
            }
        }),
    );

    let direct_http_handler: HttpServerHandler = Arc::new({
        let p = direct_pipeline;
        move |req, _peer, cancel| {
            let pipeline = Arc::clone(&p);
            let method = req.method().clone();
            let url = req.uri().to_string();
            let headers = req.headers().clone();
            let body = req.into_body();
            Box::pin(
                async move { serve_routed(method, url, headers, body, cancel, pipeline).await },
            )
        }
    });

    let capture = capture_from_env(&clean_env, Path::new(&paths.logs_dir));
    let connect_serve_routed: ServeRoutedFn = Arc::new({
        let p = client_pipeline;
        move |req| {
            let pipeline = Arc::clone(&p);
            let method = req.method().clone();
            let url = req.uri().to_string();
            let headers = req.headers().clone();
            let body = req.into_body();
            let (_tx, cancel) = watch::channel(false);
            Box::pin(
                async move { serve_routed(method, url, headers, body, cancel, pipeline).await },
            )
        }
    });
    let rewrite_forwarded: RewriteForwardedFn = compose_rewrite_forwarded(vec![
        artifact_rewriter,
        connector_proxy_rewriter,
        tool_surface_rewriter,
    ]);
    let upstream_for: UpstreamForFn = hooks
        .upstream_for
        .unwrap_or_else(|| Arc::new(|host| HttpTarget::https(host, 443)));
    let transparent_on = clean_env
        .get(FRONTDOOR_TRANSPARENT_ENV)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let local_surface: Arc<dyn ConnectLocalSurface> =
        Arc::new(RealConnectLocalSurface(self_host_handle_ref));

    let provider_cert = leaf_cache
        .get_or_mint_names("127.0.0.1", &["127.0.0.1", "localhost"])
        .map_err(|e| format!("failed minting provider loopback leaf cert: {e}"))?;

    let start_provider_listener: StartListenerFn = Arc::new({
        let cert = provider_cert;
        let handler = client_http_handler;
        let pp = Arc::clone(&provider_port_cell);
        let pref = hooks.preferred_provider_port;
        move |source| {
            let effective_source = match (source, pref) {
                (ListenSource::PreferredPort(None), Some(p)) if p > 0 => {
                    ListenSource::PreferredPort(Some(p))
                }
                (other, _) => other,
            };
            let cert = cert.clone();
            let handler = Arc::clone(&handler);
            let pp = Arc::clone(&pp);
            Box::pin(async move {
                let handle = start_http_server(effective_source, Some(&cert), handler)
                    .await
                    .map_err(|e| e.to_string())?;
                *pp.lock().unwrap() = handle.port();
                Ok(Arc::new(handle) as Arc<dyn FrontDoorListenerHandle>)
            })
        }
    });

    let start_direct_listener: StartListenerFn = Arc::new({
        let handler = direct_http_handler;
        let dp = Arc::clone(&direct_port_cell);
        let pref = hooks.preferred_direct_port;
        move |source| {
            let effective_source = match (source, pref) {
                (ListenSource::PreferredPort(None), Some(p)) if p > 0 => {
                    ListenSource::PreferredPort(Some(p))
                }
                (other, _) => other,
            };
            let handler = Arc::clone(&handler);
            let dp = Arc::clone(&dp);
            Box::pin(async move {
                let handle = start_http_server(effective_source, None, handler)
                    .await
                    .map_err(|e| e.to_string())?;
                *dp.lock().unwrap() = handle.port();
                Ok(Arc::new(handle) as Arc<dyn FrontDoorListenerHandle>)
            })
        }
    });

    let connect_server: Arc<OnceLock<Arc<ConnectServerHandle>>> = Arc::new(OnceLock::new());
    let start_connect_listener: StartListenerFn = Arc::new({
        let serving = Arc::clone(&connect_server);
        let leaf_cache = leaf_cache;
        let dialer = dialer;
        let http_client = http_client;
        let upstream_for = upstream_for;
        let reg = Arc::clone(&registry);
        let serve_routed = connect_serve_routed;
        let rewrite_forwarded = rewrite_forwarded;
        let local_surface = local_surface;
        let capture = capture;
        let log = Arc::clone(&log);
        let pref = hooks.preferred_connect_port;
        move |source| {
            let effective_source = match (source, pref) {
                (ListenSource::PreferredPort(None), Some(p)) if p > 0 => {
                    ListenSource::PreferredPort(Some(p))
                }
                (other, _) => other,
            };
            let cfg = ConnectServerConfig {
                intercept_hosts: CONNECT_INTERCEPT_HOSTS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                routed_host: CONNECT_INTERCEPT_HOST.to_owned(),
                tap_hosts: CONNECT_TAP_HOSTS.iter().map(|s| (*s).to_owned()).collect(),
                leaf_cache: Arc::clone(&leaf_cache),
                dialer: Arc::clone(&dialer),
                http_client: Arc::clone(&http_client),
                upstream_for: Arc::clone(&upstream_for),
                is_live_capability: Arc::new({
                    let r = Arc::clone(&reg);
                    move |tok| r.admits(tok)
                }),
                serve_routed: Arc::clone(&serve_routed),
                rewrite_forwarded_authorization: Some(Arc::clone(&rewrite_forwarded)),
                local_surface: Some(Arc::clone(&local_surface)),
                capture: capture.clone(),
                transparent_source: transparent_on.then_some(ListenSource::PreferredPort(None)),
                transparent_capability: Some(random_uuid_v4()),
                limits: ConnectLimits::production(),
                log: Some(Arc::clone(&log)),
            };
            let serving = Arc::clone(&serving);
            Box::pin(async move {
                let handle = Arc::new(
                    start_connect_server(cfg, effective_source)
                        .await
                        .map_err(|e| e.to_string())?,
                );
                let _ = serving.set(Arc::clone(&handle));
                Ok(handle as Arc<dyn FrontDoorListenerHandle>)
            })
        }
    });

    // Write control token file cleanly right before serving
    fs.write_file_private(
        Path::new(&paths.frontdoor_control_token_file),
        &format!("{control_token}\n"),
    )
    .map_err(|e| format!("failed to write control token: {e}"))?;

    let probe_fn = hooks.probe_anthropic_usage.unwrap_or_else(|| {
        default_claude_print_probe(
            Arc::clone(&fs),
            paths.clone(),
            clean_env.clone(),
            home_dir.clone(),
        )
    });
    let _anthropic_refresher =
        Arc::new(AnthropicUsageRefresher::new(AnthropicUsageRefresherDeps {
            probe: probe_fn,
            record: Arc::new({
                let us = Arc::clone(&usage_store);
                move |identity, rl| {
                    us.record_rate_limit(identity, ANTHROPIC_PROVIDER, rl.clone())
                        .map(|_| ())
                }
            }),
            now_ms: Arc::clone(&now_f64),
            log: Arc::new({
                let l = Arc::clone(&log);
                move |msg| l(msg)
            }),
            concurrency: 2,
        }));
    let _ag_quota = Arc::new(CachedAntigravityQuotaSource::new(
        Arc::new(|_now| Box::pin(async { None })),
        Arc::clone(&now_f64),
        None,
    ));

    let opener_fn = hooks.open_window.unwrap_or_else(|| {
        default_claude_print_opener(paths.clone(), clean_env.clone(), home_dir.clone())
    });
    let window_ports = Arc::new(WindowKeeperPorts {
        fs: Arc::clone(&fs),
        stamps_file: PathBuf::from(&paths.usage_anchors_file),
        now_ms: Arc::clone(&now_f64),
        time_zone: "UTC".to_owned(),
        anchored: Arc::new({
            let f = Arc::clone(&fs);
            let p = paths.clone();
            move || {
                let cfg_fs = DoorConfigFs(Arc::clone(&f));
                list_identities(&cfg_fs, &p, &is_time_zone)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|e| {
                        let v = e.identity?;
                        let specs = v.get("anchors")?.as_array()?;
                        let mut anchors = Vec::new();
                        for spec in specs {
                            if let Some(s) = spec.as_str()
                                && let Ok(parsed) = parse_anchor(s)
                            {
                                anchors.push(parsed);
                            }
                        }
                        (!anchors.is_empty()).then_some(AnchoredIdentity {
                            id: e.id,
                            identity: e.name,
                            anchors,
                        })
                    })
                    .collect()
            }
        }),
        snapshot: Arc::new({
            let f = Arc::clone(&fs);
            let p = paths.clone();
            move |id| {
                let cfg_fs = DoorConfigFs(Arc::clone(&f));
                read_usage_snapshot(&cfg_fs, Path::new(&p.usage_snapshots_dir), id)
                    .ok()
                    .flatten()
            }
        }),
        open: opener_fn,
        log: Arc::new({
            let l = Arc::clone(&log);
            move |msg| l(msg)
        }),
    });

    let job_runner = hooks.run_job.unwrap_or_else(|| {
        default_claude_print_job_runner(paths.clone(), clean_env.clone(), home_dir)
    });
    let job_ports = Arc::new(JobKeeperPorts {
        fs: Arc::clone(&fs),
        stamps_file: PathBuf::from(&paths.usage_jobs_file),
        now_ms: Arc::clone(&now_f64),
        time_zone: "UTC".to_owned(),
        jobs: Arc::new({
            let f = Arc::clone(&fs);
            let p = paths.clone();
            move || {
                let cfg_fs = DoorConfigFs(Arc::clone(&f));
                list_jobs(&cfg_fs, &p, &is_time_zone)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|e| {
                        let parsed = crate::keepers::parse_job_def(&e.job)?;
                        Some(NamedJob {
                            name: e.name,
                            job: parsed,
                        })
                    })
                    .collect()
            }
        }),
        resolve_identity: Arc::new({
            let p = paths.clone();
            let sel = Arc::clone(&sel_for_jobs);
            move |target| {
                let records = read_identity_records(&StdCorePorts, &p.identities_dir);
                match target {
                    JobTargetDef::Identity(name) => {
                        Ok(identity_id_in(&records, name).ok().flatten())
                    }
                    JobTargetDef::Pool(pool) => Ok(sel
                        .pool_pick(pool)
                        .ok()
                        .and_then(|picked| identity_id_in(&records, &picked).ok().flatten())),
                }
            }
        }),
        snapshot: Arc::new({
            let f = Arc::clone(&fs);
            let p = paths.clone();
            move |id| {
                let cfg_fs = DoorConfigFs(Arc::clone(&f));
                read_usage_snapshot(&cfg_fs, Path::new(&p.usage_snapshots_dir), id)
                    .ok()
                    .flatten()
            }
        }),
        run: job_runner,
        running: Arc::new(Mutex::new(BTreeSet::new())),
        log: Arc::new({
            let l = Arc::clone(&log);
            move |msg| l(msg)
        }),
    });

    let headroom_keeper = hooks.spawn_headroom_supervisor.map(|spawner| {
        Arc::new(HeadroomKeeper::new(HeadroomKeeperPorts {
            paths: paths.clone(),
            own_pid: pid,
            fs: Arc::clone(&fs),
            now_ms: Arc::clone(&now_f64),
            spawn_supervisor: spawner,
            running_among: Arc::new(|pids: Vec<u32>| {
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        real_running_among(&pids).into_iter().collect()
                    })
                    .await
                    .unwrap_or_default()
                })
            }),
            log: Arc::new({
                let l = Arc::clone(&log);
                move |msg| l(msg)
            }),
        }))
    });

    let generation_num = parse_u32_env(&config.env, DOOR_RESPAWN_GENERATION_ENV).unwrap_or(0);
    let respawn_paths = paths.clone();
    let respawn_log = Arc::clone(&log);
    let respawn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        start_replacement_door(&respawn_paths, pid, generation_num, &|line| {
            respawn_log(line)
        });
    });
    let respawn_chain = Some(RespawnChain {
        generation: generation_num,
        start_next: Arc::new({
            let respawn = Arc::clone(&respawn);
            move || {
                let respawn = Arc::clone(&respawn);
                Box::pin(async move { respawn() })
            }
        }),
    });

    #[cfg(unix)]
    let handover_hooks = {
        let h_paths = paths.clone();
        Some(HandoverHooks {
            requested: handover_rx,
            run: Arc::new(move |sockets| {
                let h_paths = h_paths.clone();
                Box::pin(async move {
                    let Ok(provider_fd) = sockets.provider.clone_listening_fd().await else {
                        return crate::handover::HandoverOutcome::Failed {
                            reason: "could not duplicate provider listening fd".to_owned(),
                        };
                    };
                    let Ok(connect_fd) = sockets.connect.clone_listening_fd().await else {
                        return crate::handover::HandoverOutcome::Failed {
                            reason: "could not duplicate connect listening fd".to_owned(),
                        };
                    };
                    let Ok(direct_fd) = sockets.direct.clone_listening_fd().await else {
                        return crate::handover::HandoverOutcome::Failed {
                            reason: "could not duplicate direct listening fd".to_owned(),
                        };
                    };
                    let exe = own_executable().unwrap_or_else(|_| PathBuf::from("agent-shim"));
                    let fds = HandoverFds {
                        provider: Some(provider_fd),
                        connect: Some(connect_fd),
                        direct: Some(direct_fd),
                    };
                    crate::handover::real_hand_over_listeners(
                        &PathBuf::from(&h_paths.frontdoor_dir),
                        Path::new(&h_paths.frontdoor_log_path),
                        Path::new(&h_paths.root),
                        &exe,
                        &[crate::supervisor::FRONT_DOOR_SUPERVISOR_ARGUMENT.to_owned()],
                        fds,
                        Duration::from_millis(FRONTDOOR_START_TIMEOUT_MS),
                    )
                    .await
                })
            }),
        })
    };
    #[cfg(not(unix))]
    let handover_hooks: Option<HandoverHooks> = {
        let _ = handover_rx;
        None
    };

    let predecessor = predecessor_from_env()?;

    let watchdog_log = Arc::clone(&log);
    let watchdog_state = PathBuf::from(&paths.frontdoor_state_file);
    let start_watchdog: Option<Arc<dyn Fn() -> DoorWatchdog + Send + Sync>> = Some(Arc::new(
        move || {
            let log = Arc::clone(&watchdog_log);
            let record = Arc::clone(&log);
            let state = watchdog_state.clone();
            let respawn = Arc::clone(&respawn);
            DoorWatchdog::start(WatchdogConfig {
                log,
                on_stall: Arc::new(move |report| {
                    let message = format!(
                        "the front door's event loop did not run for {}ms, {}ms of it with a processor to run on; its watchdog ended the process so the next launch starts a fresh door on the same ports",
                        report.wall_silence_ms, report.scheduled_silence_ms
                    );
                    record_stall(&state, pid, &message);
                    record(&message);
                    record(&format!(
                        "machine load at the stall: {}",
                        load_averages(report.load)
                    ));
                    respawn();
                    send_kill_signal(pid);
                }),
                ..WatchdogConfig::default()
            })
        },
    ));

    let close_hub_ref = Arc::clone(&rc_stream_hub);
    let stop_bg_notify = Arc::new(Notify::new());
    let stop_bg_signal = Arc::clone(&stop_bg_notify);

    let supervisor_ports = FrontDoorSupervisorPorts {
        fs: Arc::clone(&fs),
        paths: paths.clone(),
        registry: Arc::clone(&registry),
        own_pid: pid,
        codex_home,
        catalogue_generation: generation.clone(),
        on_serving: Arc::new(declare_this_process_the_front_door),
        now: Arc::clone(&now_u64),
        sleep: Arc::new(|dur| Box::pin(tokio::time::sleep(dur))),
        is_running: Arc::new(real_is_process_running),
        running_among: Arc::new(|pids: Vec<u32>| {
            Box::pin(async move {
                tokio::task::spawn_blocking(move || real_running_among(&pids))
                    .await
                    .unwrap_or_default()
            })
        }),
        start_provider_listener,
        start_connect_listener,
        start_direct_listener,
        close_rc_stream_hub: Arc::new(move || {
            let hub = Arc::clone(&close_hub_ref);
            Box::pin(async move {
                hub.close();
            })
        }),
        start_watchdog,
        retire: Some(retire_rx),
        handover: handover_hooks,
        predecessor,
        respawn_chain,
        stop_background_work: Some(Arc::new(move || {
            stop_bg_signal.notify_waiters();
        })),
        observe_launch_registry: Arc::new(move |sessions, pruned| {
            launch_pub.observe(sessions, pruned);
        }),
        door_health,
        stat_own_executable: Arc::new(stat_own_executable),
        check_quota_expiry: Arc::new({
            let qe = Arc::clone(&quota_expiring);
            move || qe.check()
        }),
        log: supervisor_log,
    };

    Ok(AssembledFrontDoor {
        pid,
        control_token,
        generation,
        ports: supervisor_ports,
        events,
        registry,
        usage_store,
        observations,
        rc_tracker,
        rc_stream_hub,
        rc_self_host,
        rc_tap_mirror: tap_mirror,
        retire_tx,
        handover_tx,
        direct_port: direct_port_cell,
        provider_port: provider_port_cell,
        idle_shutdown_minutes: hooks
            .idle_shutdown_minutes
            .unwrap_or(DEFAULT_IDLE_SHUTDOWN_MINUTES),
        tick_limit: hooks.tick_limit,
        connect_server,
        catalogue_keeper,
        quota_expiring,
        window_ports,
        job_ports,
        headroom_keeper,
        enable_keepers: hooks.enable_keepers,
        handover_door_fs: fs,
        handover_paths: paths,
    })
}

fn spawn_keeper_loops(assembled: &AssembledFrontDoor) -> Vec<tokio::task::JoinHandle<()>> {
    if !assembled.enable_keepers {
        return Vec::new();
    }
    let mut handles = Vec::new();
    let cat = Arc::clone(&assembled.catalogue_keeper);
    let mut stop_rx = assembled.ports.retire.clone();
    handles.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(CATALOGUE_TICK_INTERVAL);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let _ = cat.tick();
                }
                _ = async {
                    if let Some(ref mut rx) = stop_rx {
                        let _ = rx.changed().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => break,
            }
        }
    }));

    let win = Arc::clone(&assembled.window_ports);
    let mut stop_win = assembled.ports.retire.clone();
    handles.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(WINDOW_KEEPER_INTERVAL);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let _ = run_window_keeper(&win).await;
                }
                _ = async {
                    if let Some(ref mut rx) = stop_win {
                        let _ = rx.changed().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => break,
            }
        }
    }));

    let jobs = Arc::clone(&assembled.job_ports);
    let mut stop_jobs = assembled.ports.retire.clone();
    handles.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(JOB_KEEPER_INTERVAL);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let _ = run_jobs(&jobs);
                }
                _ = async {
                    if let Some(ref mut rx) = stop_jobs {
                        let _ = rx.changed().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => break,
            }
        }
    }));

    if let Some(ref hr) = assembled.headroom_keeper {
        let keeper = Arc::clone(hr);
        let mut stop_hr = assembled.ports.retire.clone();
        handles.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(HEADROOM_KEEPER_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let _ = keeper.tick().await;
                    }
                    _ = async {
                        if let Some(ref mut rx) = stop_hr {
                            let _ = rx.changed().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => break,
                }
            }
        }));
    }

    let qe = Arc::clone(&assembled.quota_expiring);
    let mut stop_qe = assembled.ports.retire.clone();
    handles.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(QUOTA_EXPIRY_INTERVAL);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => qe.check(),
                _ = async {
                    if let Some(ref mut rx) = stop_qe {
                        let _ = rx.changed().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => break,
            }
        }
    }));

    handles
}

/// How often a door waiting for the one it replaces looks for it.
const AWAIT_PID_POLL_MS: u64 = 50;

/// The signals a door answers, registered as soon as it starts.
struct DoorSignals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    handover: tokio::signal::unix::Signal,
}

impl DoorSignals {
    #[cfg(unix)]
    fn register() -> Result<Self, String> {
        use tokio::signal::unix::{SignalKind, signal};
        let listen =
            |kind| signal(kind).map_err(|error| format!("cannot listen for signals: {error}"));
        Ok(Self {
            term: listen(SignalKind::terminate())?,
            interrupt: listen(SignalKind::interrupt())?,
            handover: listen(SignalKind::user_defined2())?,
        })
    }

    #[cfg(not(unix))]
    fn register() -> Result<Self, String> {
        Ok(Self {})
    }
}

/// Retires the door on its first `SIGTERM` or `SIGINT`, ignores a repeated `SIGTERM`, exits at once on a repeated `SIGINT` and hands the listeners over on `SIGUSR2`, logging every one first (`retireOnSignals`, `handOverOnSignal`).
#[cfg(unix)]
fn listen_for_signals(assembled: &AssembledFrontDoor, started: Instant, signals: DoorSignals) {
    let pid = assembled.pid;
    let paths = assembled.handover_paths.clone();
    let sessions_dir = PathBuf::from(&paths.frontdoor_sessions_dir);
    let fs = Arc::clone(&assembled.handover_door_fs);
    let tunnels = Arc::clone(&assembled.connect_server);
    let retire = assembled.retire_tx.clone();
    let handover = assembled.handover_tx.clone();
    let DoorSignals {
        mut term,
        mut interrupt,
        handover: mut usr2,
    } = signals;
    tokio::spawn(async move {
        let mut retiring = false;
        let mut handing_over = false;
        loop {
            let signal = tokio::select! {
                _ = term.recv() => "SIGTERM",
                _ = interrupt.recv() => "SIGINT",
                _ = usr2.recv() => "SIGUSR2",
            };
            let open = match tunnels.get() {
                Some(server) => server.open_tunnels().await,
                None => 0,
            };
            let facts = DoorExitFacts {
                tunnels: open,
                live_sessions: list_front_door_sessions(fs.as_ref(), &sessions_dir)
                    .into_iter()
                    .filter(|session| session.pid != pid && real_is_process_running(session.pid))
                    .count(),
                protocol: FRONT_DOOR_PROTOCOL,
                uptime_seconds: started.elapsed().as_secs_f64().round() as u64,
            };
            let log = |line: String| append_door_log(&paths, &line);
            match signal {
                "SIGUSR2" if handing_over => log(already_handing_over_line(pid)),
                "SIGUSR2" => {
                    handing_over = true;
                    log(handover_line(pid, facts));
                    let _ = handover.send(true);
                }
                "SIGTERM" if retiring => log(already_retiring_line(pid)),
                _ if retiring => {
                    log(exit_now_line(pid, facts));
                    log(format!("frontdoor {pid}: exiting with code 0"));
                    std::process::exit(0);
                }
                _ => {
                    retiring = true;
                    log(retire_line(pid, signal, facts));
                    let _ = retire.send(true);
                }
            }
        }
    });
}

#[cfg(not(unix))]
fn listen_for_signals(assembled: &AssembledFrontDoor, _started: Instant, _signals: DoorSignals) {
    let retire = assembled.retire_tx.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = retire.send(true);
    });
}

/// Records a stall in the state file's `lastError`, which whoever looks next reads; the process ends whether or not this can be written.
fn record_stall(state: &Path, pid: u32, message: &str) {
    let existing = std::fs::read_to_string(state).ok().and_then(|text| {
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text).ok()
    });
    let Some(mut next) = existing else {
        return;
    };
    next.insert("lastError".to_owned(), message.into());
    let temporary = format!("{}.{pid}.watchdog", state.display());
    let text = format!(
        "{}\n",
        agent_shim_core::config_store::json_pretty(&serde_json::Value::Object(next))
    );
    if RealDoorFs
        .write_file_private(Path::new(&temporary), &text)
        .is_ok()
    {
        let _ = std::fs::rename(&temporary, state);
    }
}

/// The machine's load as the stall's log line states it.
fn load_averages(reading: MachineLoadReading) -> String {
    let all = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|raw| {
            let mut words = raw.split_whitespace().map(str::parse::<f64>);
            Some([
                words.next()?.ok()?,
                words.next()?.ok()?,
                words.next()?.ok()?,
            ])
        });
    let [one, five, fifteen] = all.unwrap_or([reading.load_average; 3]);
    format!(
        "{one:.1} (1m), {five:.1} (5m), {fifteen:.1} (15m) across {} cpus",
        reading.cpus
    )
}

/// Executes the full front-door supervisor process lifecycle: awaits any predecessor PID, applies
/// watchdog respawn delay, installs async OS signals (`SIGTERM`/`SIGINT`, and `SIGUSR2` on Unix),
/// launches background keeper tasks, and runs [`run_front_door_supervisor`] to completion.
///
/// # Errors
///
/// Propagates assembly failures or handover/listener startup failures.
pub async fn run_front_door_daemon(config: FrontDoorRuntimeConfig) -> Result<i32, String> {
    let started = Instant::now();
    // Captured before anything can replace the binary on disk.
    own_executable()?;
    // Registered before any wait, so a signal that arrives during one is acted on rather than ending the process unrecorded.
    let signals = DoorSignals::register()?;
    let own_pid = std::process::id();
    let paths = config.paths.clone();
    let log = |line: &str| append_door_log(&paths, &format!("frontdoor {own_pid}: {line}"));
    if let Some(await_pid) = parse_u32_env(&config.env, DOOR_AWAIT_PID_ENV)
        && await_pid > 0
    {
        let waited = Instant::now();
        while real_is_process_running(await_pid) {
            tokio::time::sleep(Duration::from_millis(AWAIT_PID_POLL_MS)).await;
        }
        log(&format!(
            "stalled door {await_pid} released the sticky ports after {}ms",
            waited.elapsed().as_millis()
        ));
    }
    if let Some(delay) = parse_u64_env(&config.env, DOOR_RESPAWN_DELAY_ENV)
        && delay > 0
    {
        log(&format!(
            "waiting {delay}ms before binding, since the stall has recurred through every immediate replacement"
        ));
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }

    declare_this_process_the_front_door();
    let assembled = assemble_front_door(config)?;
    listen_for_signals(&assembled, started, signals);

    let exit_paths = assembled.handover_paths.clone();
    let keeper_tasks = spawn_keeper_loops(&assembled);
    let _keep_sh = &assembled.rc_self_host;
    let _keep_fs = (&assembled.handover_door_fs, &assembled.handover_paths);

    let exit_code = run_front_door_supervisor(
        assembled.idle_shutdown_minutes,
        assembled.ports,
        RunFrontDoorSupervisorOptions {
            tick_limit: assembled.tick_limit,
        },
    )
    .await;

    let _ = assembled.retire_tx.send(true);
    for handle in keeper_tasks {
        handle.abort();
    }
    if let Some(ref sh) = assembled.rc_self_host {
        sh.stop_mirrors().await;
        sh.surface.close();
    }
    assembled.rc_tap_mirror.stop_all().await;

    // Written before the process ends for any reason, because the log is the only record that outlives it.
    append_door_log(
        &exit_paths,
        &format!("frontdoor {own_pid}: exiting with code {exit_code}"),
    );
    Ok(exit_code)
}
