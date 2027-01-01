//! Production OS ports, safe sync-to-async network probes, listener readings, Keychain hooks, and real `FrontDoorPort` coordination.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agent_shim_core::doctor::checks::FrontDoorListenerKind;
use agent_shim_core::elapsed_window::within;
use agent_shim_core::launcher_core::catalogue::{
    CATALOGUE_REFRESH_DEADLINE_MS, CATALOGUE_RETRY_MS, catalogue_matches_settings,
    catalogue_settings_fingerprint, is_catalogue_stale, parse_catalogue_cache,
    parse_catalogue_settings,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::spawn_fault;
use agent_shim_core::stores::providers::list_providers;
use agent_shim_host::parse_url;
use agent_shim_net::probe::{
    ListenerVerdict, PROBE_TIMEOUT, probe_front_door, probe_listener_accept,
    request_catalogue_refresh,
};
use agent_shim_net::trust::{TrustBundleFs, resolve_trust_bundle};
use serde_json::Value;

use crate::capture::{append_door_log, is_declared_front_door, is_front_door_supervisor_pid};
use crate::control_api::{
    BoxFuture, ConfigKeychainError, DoorKeychainPort, FrontDoorListenerReading,
};
use crate::ensure::{
    EnsureFrontDoorParams, EnsureFrontDoorPorts, FRONTDOOR_LAUNCHER_POLL_MS, FrontDoorStartError,
    RestartFrontDoorResult, SpawnSupervisorFn, StartFrontDoorResult, ensure_front_door,
    restart_front_door, start_front_door,
};
use crate::handover::{HANDOVER_SOCKET_ENV, NODE_CHANNEL_ENV};
use crate::keepers::{
    CatalogueOwner, FingerprintError, OnUnreadable, StoredCatalogue, TolerantReader,
    read_catalogue_failure, read_catalogue_status, saved_catalogue_fingerprint,
};
use crate::provider_route::DoorConfigFs;
use crate::replacement::RequestedReplacementReason;
use crate::state::{
    DoorFs, FrontDoorSessionDetails, FrontDoorState, RealDoorFs, read_front_door_codex_record,
    read_front_door_state, read_start_lock, remove_front_door_session,
};
#[cfg(unix)]
use crate::supervisor::front_door_liveness_of;
use crate::supervisor::{FRONT_DOOR_SUPERVISOR_ARGUMENT, PsRun};
use crate::watchdog::{
    DOOR_AWAIT_PID_ENV, DOOR_RESPAWN_DELAY_ENV, DOOR_RESPAWN_GENERATION_ENV,
    DOOR_RESPAWN_MAX_GENERATIONS, respawn_delay_ms,
};

// ---------------------------------------------------------------------------
// Safe sync-to-async bridge (works cleanly inside or outside Tokio runtimes)
// ---------------------------------------------------------------------------

/// Executes an async future synchronously without panicking when called on either a current-thread
/// Tokio worker or outside any runtime.
pub fn run_async_sync<F, Fut, T>(make_fut: F) -> T
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        let joined = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build helper tokio runtime");
            rt.block_on(make_fut())
        })
        .join();
        match joined {
            Ok(val) => val,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build sync tokio runtime");
        rt.block_on(make_fut())
    }
}

/// Safe synchronous CA-pinned HTTPS `/healthz` probe.
#[must_use]
pub fn probe_front_door_safe_sync(port: u16, ca_pem: &str, timeout: Duration) -> ListenerVerdict {
    let ca_owned = ca_pem.to_owned();
    run_async_sync(move || async move { probe_front_door(port, &ca_owned, timeout).await })
}

/// Safe synchronous loopback TCP accept probe.
#[must_use]
pub fn probe_listener_accept_safe_sync(port: u16, timeout: Duration) -> ListenerVerdict {
    run_async_sync(move || async move { probe_listener_accept(port, timeout).await })
}

/// Safe synchronous CA-pinned authenticated catalogue refresh trigger.
#[must_use]
pub fn request_catalogue_refresh_safe_sync(
    port: u16,
    ca_pem: &str,
    token: &str,
    timeout: Duration,
) -> ListenerVerdict {
    let ca_owned = ca_pem.to_owned();
    let tok_owned = token.to_owned();
    run_async_sync(move || async move {
        request_catalogue_refresh(port, &ca_owned, &tok_owned, timeout).await
    })
}

// ---------------------------------------------------------------------------
// Listener readings
// ---------------------------------------------------------------------------

/// Callback probing a single loopback listener port.
pub type ProbeListenerFn = Arc<dyn Fn(u16) -> ListenerVerdict + Send + Sync>;

/// Injected listener probes and monotonic clock used by [`read_front_door_listeners`].
#[derive(Clone)]
pub struct FrontDoorListenerProbes {
    pub authenticate_provider: ProbeListenerFn,
    pub connect: ProbeListenerFn,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl std::fmt::Debug for FrontDoorListenerProbes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrontDoorListenerProbes")
            .finish_non_exhaustive()
    }
}

/// Probes the serving door's provider and CONNECT listeners when `supervisor_alive` is `true` and
/// their ports are recorded (`readFrontDoorListeners`).
#[must_use]
pub fn read_front_door_listeners(
    state: &FrontDoorState,
    supervisor_alive: bool,
    probes: &FrontDoorListenerProbes,
) -> Vec<FrontDoorListenerReading> {
    if !supervisor_alive {
        return Vec::new();
    }
    let mut readings = Vec::new();
    let mut probe_one =
        |listener: FrontDoorListenerKind, port: Option<u16>, probe: &ProbeListenerFn| {
            let Some(port) = port else {
                return;
            };
            let started = (probes.now_ms)();
            let verdict = probe(port);
            let elapsed_ms = ((probes.now_ms)() - started).max(0.0);
            readings.push(FrontDoorListenerReading {
                listener,
                port,
                ok: verdict.is_ok(),
                elapsed_ms,
                reason: verdict.reason().map(str::to_owned),
            });
        };
    probe_one(
        FrontDoorListenerKind::Provider,
        state.port,
        &probes.authenticate_provider,
    );
    probe_one(
        FrontDoorListenerKind::Connect,
        state.connect_port,
        &probes.connect,
    );
    readings
}

fn monotonic_ms() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// Production listener probes authenticating against `paths.frontdoor_ca_cert_file`.
#[must_use]
pub fn real_front_door_listener_probes(paths: LayoutPaths) -> FrontDoorListenerProbes {
    let ca_file = paths.frontdoor_ca_cert_file;
    FrontDoorListenerProbes {
        authenticate_provider: Arc::new(move |port| match std::fs::read_to_string(&ca_file) {
            Ok(ca_pem) => probe_front_door_safe_sync(port, &ca_pem, PROBE_TIMEOUT),
            Err(err) => ListenerVerdict::Failed {
                reason: format!("could not read CA certificate {ca_file}: {err}"),
            },
        }),
        connect: Arc::new(|port| probe_listener_accept_safe_sync(port, PROBE_TIMEOUT)),
        now_ms: Arc::new(monotonic_ms),
    }
}

// ---------------------------------------------------------------------------
// Keychain probe
// ---------------------------------------------------------------------------

/// Production [`DoorKeychainPort`] using `agent_shim_host::keychain` on macOS and no-ops off macOS.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealDoorKeychainPort;

impl DoorKeychainPort for RealDoorKeychainPort {
    fn is_darwin(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn cache_holds<'a>(&'a self, owner: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        let owner_owned = owner.to_owned();
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                tokio::task::spawn_blocking(move || {
                    use agent_shim_host::keychain::{
                        KEYCHAIN_CACHE_SERVICE, RealSecurityRunner, lookup_attributes,
                    };
                    lookup_attributes(
                        &RealSecurityRunner,
                        KEYCHAIN_CACHE_SERVICE,
                        Some(&owner_owned),
                    )
                    .map(|attrs| attrs.is_some())
                    .map_err(|err| err.message)
                })
                .await
                .map_err(|err| err.to_string())?
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = owner_owned;
                Ok(false)
            }
        })
    }

    fn require_no_login_conflict<'a>(
        &'a self,
        identity_dir: &'a str,
        name: &'a str,
        keep_keychain_login: bool,
    ) -> BoxFuture<'a, Result<(), ConfigKeychainError>> {
        let dir = identity_dir.to_owned();
        let name_owned = name.to_owned();
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                tokio::task::spawn_blocking(move || {
                    use agent_shim_host::keychain::{
                        KeychainErrorKind, RealSecurityRunner, require_no_leftover_keychain_login,
                    };
                    require_no_leftover_keychain_login(
                        &RealSecurityRunner,
                        true,
                        &dir,
                        &name_owned,
                        keep_keychain_login,
                    )
                    .map_err(|err| match err.kind {
                        KeychainErrorKind::Lookup => ConfigKeychainError::Lookup(err.message),
                        KeychainErrorKind::Login => ConfigKeychainError::Conflict(err.message),
                        KeychainErrorKind::CacheDelete => {
                            ConfigKeychainError::CacheDelete(err.message)
                        }
                    })
                })
                .await
                .map_err(|err| ConfigKeychainError::Lookup(err.to_string()))?
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (dir, name_owned, keep_keychain_login);
                Ok(())
            }
        })
    }

    fn delete_cache<'a>(
        &'a self,
        owner: &'a str,
        _identity_name: &'a str,
    ) -> BoxFuture<'a, Result<(), ConfigKeychainError>> {
        let owner_owned = owner.to_owned();
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                tokio::task::spawn_blocking(move || {
                    use agent_shim_host::keychain::{
                        KEYCHAIN_CACHE_SERVICE, RealSecurityRunner, delete_generic_password,
                    };
                    delete_generic_password(
                        &RealSecurityRunner,
                        KEYCHAIN_CACHE_SERVICE,
                        Some(&owner_owned),
                    )
                    .map_err(|err| ConfigKeychainError::CacheDelete(err.message))
                })
                .await
                .map_err(|err| ConfigKeychainError::CacheDelete(err.to_string()))?
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = owner_owned;
                Ok(())
            }
        })
    }
}

// ---------------------------------------------------------------------------
// OS process liveness, ps inspection, signaling & detached spawn
// ---------------------------------------------------------------------------

/// Zombie-aware OS process liveness check, short-circuiting immediately for the declared own door. Off Linux it reads the process table, so a caller on the door's event loop runs it on a blocking thread.
#[must_use]
pub fn real_is_process_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if is_declared_front_door(pid) {
        return true;
    }
    #[cfg(unix)]
    {
        agent_shim_os::process::is_running(pid)
    }
    #[cfg(windows)]
    {
        agent_shim_win::process::is_pid_alive(pid)
    }
}

/// Whether `pid` still exists, counting one that exited and was not waited for: the cheaper check, for where only a reused or absent pid matters.
#[must_use]
pub fn real_is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if is_declared_front_door(pid) {
        return true;
    }
    #[cfg(unix)]
    {
        agent_shim_os::process::is_pid_alive(pid)
    }
    #[cfg(windows)]
    {
        agent_shim_win::process::is_pid_alive(pid)
    }
}

/// Batch zombie-aware PID liveness query.
#[must_use]
pub fn real_running_among(pids: &[u32]) -> HashSet<u32> {
    if pids.is_empty() {
        return HashSet::new();
    }
    #[cfg(unix)]
    let mut alive: HashSet<u32> = agent_shim_os::process::running_among(pids)
        .into_iter()
        .collect();
    #[cfg(windows)]
    let mut alive: HashSet<u32> = agent_shim_win::process::running_among(pids)
        .into_iter()
        .collect();

    for &pid in pids {
        if is_declared_front_door(pid) {
            alive.insert(pid);
        }
    }
    alive
}

/// Runs `ps -o pid=,stat=,command= -p <pids>` on Unix to identify front-door supervisors cleanly.
#[must_use]
pub fn real_run_ps(pids: &[u32]) -> PsRun {
    #[cfg(unix)]
    {
        if pids.is_empty() {
            return PsRun {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                error: None,
            };
        }
        let joined: Vec<String> = pids.iter().map(u32::to_string).collect();
        let pid_arg = joined.join(",");
        match Command::new("ps")
            .args(["-o", "pid=,stat=,command=", "-p", &pid_arg])
            .output()
        {
            Ok(out) => PsRun {
                status: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                error: None,
            },
            Err(err) => PsRun {
                status: None,
                stdout: String::new(),
                stderr: String::new(),
                error: Some(err.to_string()),
            },
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pids;
        PsRun {
            status: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            error: None,
        }
    }
}

/// Verifies whether `pid` is a running `__frontdoor-supervisor` process.
#[must_use]
pub fn real_is_front_door_supervisor(pid: u32) -> bool {
    is_front_door_supervisor_pid(pid, |p| {
        #[cfg(unix)]
        {
            front_door_liveness_of(&[p], real_run_ps).doors.contains(&p)
        }
        #[cfg(not(unix))]
        {
            real_is_process_running(p)
        }
    })
}

/// Sends `SIGTERM` on Unix (or terminates on Windows) to `pid`.
pub fn send_term_signal(pid: u32) {
    #[cfg(unix)]
    {
        let _ = agent_shim_os::process::terminate_pid(pid);
    }
    #[cfg(not(unix))]
    {
        send_kill_signal(pid);
    }
}

/// Sends `SIGKILL` on Unix (or forcefully terminates via `taskkill` on Windows) to `pid`.
pub fn send_kill_signal(pid: u32) {
    #[cfg(unix)]
    {
        let _ = agent_shim_os::process::force_kill_pid(pid);
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Sends `SIGUSR2` on Unix to trigger a zero-downtime listening-socket handover.
#[cfg(unix)]
pub fn send_handover_signal(pid: u32) {
    let _ = agent_shim_os::process::send_usr2(pid);
}

fn open_append_log(log_path: &Path) -> Result<(Stdio, Stdio), String> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to prepare log directory {}: {err}",
                parent.display()
            )
        })?;
    }
    let stdout_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|err| format!("failed to open daemon log {}: {err}", log_path.display()))?;
    let stderr_file = stdout_file
        .try_clone()
        .map_err(|err| format!("failed to clone daemon log fd: {err}"))?;
    Ok((Stdio::from(stdout_file), Stdio::from(stderr_file)))
}

/// What a child of the door is given: the door's own environment without what started the door, over the same state root.
pub(crate) fn detached_child_env(paths: &LayoutPaths) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            k != OsStr::new("AGENT_SHIM_HOME")
                && k != OsStr::new(DOOR_AWAIT_PID_ENV)
                && k != OsStr::new(DOOR_RESPAWN_GENERATION_ENV)
                && k != OsStr::new(DOOR_RESPAWN_DELAY_ENV)
                && k != OsStr::new(HANDOVER_SOCKET_ENV)
                // A door a launcher starts is no one's successor, whatever channel the launcher itself was started over.
                && k != OsStr::new(NODE_CHANNEL_ENV)
        })
        .collect();
    env.push((
        OsString::from("AGENT_SHIM_HOME"),
        OsString::from(&paths.root),
    ));
    env
}

/// The path this process's executable was at when first asked, which stays the installed path after an update renames a new binary over it, where asking again would name a deleted file.
///
/// # Errors
///
/// Returns why the executable cannot be named.
pub fn own_executable() -> Result<PathBuf, String> {
    static OWN: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    OWN.get_or_init(|| {
        std::env::current_exe().map_err(|err| format!("could not resolve own executable: {err}"))
    })
    .clone()
}

/// Spawns [`own_executable`] detached from this terminal session with `AGENT_SHIM_HOME`
/// pinned to `paths.root`, internal respawn/handover env vars cleared, and stdio redirected to
/// `log_path`. Returns the spawned child PID.
///
/// # Errors
///
/// Returns a human-readable error if the executable cannot be determined, log redirection fails,
/// or process spawning fails.
pub fn spawn_detached_self(
    paths: &LayoutPaths,
    args: &[&str],
    log_path: &Path,
) -> Result<u32, String> {
    spawn_detached_door(paths, args, log_path, &[])
}

/// [`spawn_detached_self`] with `extra` variables set on the child.
fn spawn_detached_door(
    paths: &LayoutPaths,
    args: &[&str],
    log_path: &Path,
    extra: &[(&str, String)],
) -> Result<u32, String> {
    let exe = own_executable()?;
    let _ = std::fs::create_dir_all(&paths.frontdoor_dir);
    let (stdout, stderr) = open_append_log(log_path)?;
    let mut envs = detached_child_env(paths);
    envs.extend(
        extra
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value))),
    );
    let arg_os: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let subcommand = args.first().copied().unwrap_or_default();

    #[cfg(unix)]
    let child = agent_shim_os::process::spawn_detached(agent_shim_os::process::SpawnDetachedSpec {
        program: exe.as_os_str(),
        args: &arg_os,
        cwd: None,
        env_clear: true,
        envs: &envs,
        stdin: Stdio::null(),
        stdout,
        stderr,
    })
    .map_err(|err| spawn_fault::detached_failure(subcommand, &err))?;

    #[cfg(windows)]
    let child = {
        let borrowed_envs: Vec<(&OsStr, &OsStr)> = envs
            .iter()
            .map(|(k, v)| (k.as_os_str(), v.as_os_str()))
            .collect();
        agent_shim_win::process::spawn_detached(agent_shim_win::process::SpawnDetachedSpec {
            program: exe.as_os_str(),
            args: &arg_os,
            cwd: None,
            env_clear: true,
            envs: &borrowed_envs,
            stdin: Stdio::null(),
            stdout,
            stderr,
        })
        .map_err(|err| spawn_fault::detached_failure(subcommand, &err))?
    };

    Ok(child.id())
}

/// The pid holding the start lock when that holder is alive, which means a door is already being started. Any other lock is litter and is cleared, as the launcher's ensure clears it.
///
/// # Errors
///
/// Returns the filesystem error when the lock cannot be cleared, since no replacement could take it.
fn live_lock_holder(lock: &Path) -> io::Result<Option<u32>> {
    let holder = read_start_lock(&RealDoorFs, lock)
        .map(|held| held.pid)
        .filter(|pid| real_is_process_running(*pid));
    if holder.is_none() {
        RealDoorFs.remove_recursive(lock)?;
    }
    Ok(holder)
}

/// Starts the door that replaces this one in the watchdog's respawn chain (`spawnReplacement`): it waits for `own_pid` to be gone before it binds, is of the generation after `generation`, and takes the start lock so a launch that finds this door's pid dead waits for it. Every outcome goes to `log`.
pub fn start_replacement_door(
    paths: &LayoutPaths,
    own_pid: u32,
    generation: u32,
    log: &dyn Fn(&str),
) {
    let next = generation.saturating_add(1);
    let cooldown = respawn_delay_ms(next);
    let lock = Path::new(&paths.frontdoor_lock_file);
    match live_lock_holder(lock) {
        Ok(None) => {}
        Ok(Some(holder)) => {
            log(&format!(
                "not starting a replacement: process {holder} holds the start lock, so a door is already being started and a second one would race it for the sticky ports"
            ));
            return;
        }
        Err(error) => {
            log(&format!(
                "could not start a replacement door: the start lock of a door that is not starting could not be cleared: {error}"
            ));
            return;
        }
    }
    let spawned = spawn_detached_door(
        paths,
        &[FRONT_DOOR_SUPERVISOR_ARGUMENT],
        Path::new(&paths.frontdoor_log_path),
        &[
            (DOOR_AWAIT_PID_ENV, own_pid.to_string()),
            (DOOR_RESPAWN_GENERATION_ENV, next.to_string()),
            (DOOR_RESPAWN_DELAY_ENV, cooldown.to_string()),
        ],
    );
    let child = match spawned {
        Ok(child) => child,
        Err(error) => {
            log(&format!("could not start a replacement door: {error}"));
            return;
        }
    };
    let claim = format!(
        "{}\n",
        serde_json::json!({ "pid": child, "at": epoch_ms_u64() })
    );
    match RealDoorFs.write_file_exclusive(lock, &claim) {
        Ok(true) => {
            let waits = if cooldown > 0 {
                format!(
                    " and a {cooldown}ms cooldown has passed, since the chain has gone through {DOOR_RESPAWN_MAX_GENERATIONS} consecutive replacements"
                )
            } else {
                String::new()
            };
            log(&format!(
                "started replacement door {child} of generation {next}, which binds once this process is gone{waits}"
            ));
        }
        Ok(false) => {
            // A launcher took the lock between the check and the spawn, so its door is the one that is starting.
            send_kill_signal(child);
            log(&format!(
                "withdrew replacement door {child}: a launcher took the start lock first and its door is the one starting"
            ));
        }
        Err(error) => log(&format!("could not start a replacement door: {error}")),
    }
}

/// Default [`SpawnSupervisorFn`] spawning `__frontdoor-supervisor` via [`spawn_detached_self`].
#[must_use]
pub fn default_spawn_supervisor() -> SpawnSupervisorFn {
    Arc::new(|paths| {
        spawn_detached_self(
            paths,
            &[FRONT_DOOR_SUPERVISOR_ARGUMENT],
            Path::new(&paths.frontdoor_log_path),
        )
    })
}

// ---------------------------------------------------------------------------
// Real FrontDoorPort operations
// ---------------------------------------------------------------------------

/// Atomic owner-only [`TrustBundleFs`] backed by [`RealDoorFs`].
#[derive(Clone, Copy, Debug, Default)]
pub struct FsTrustBundleFs;

impl TrustBundleFs for FsTrustBundleFs {
    fn read_file_utf8(&self, file: &Path) -> io::Result<String> {
        std::fs::read_to_string(file)
    }

    fn exists(&self, file: &Path) -> bool {
        file.exists()
    }

    fn mkdirp(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)
    }

    fn write_file_atomic(&self, file: &Path, contents: &str) -> io::Result<()> {
        RealDoorFs.write_file_private(file, contents)
    }
}

/// Ensured front-door endpoints paired with resolved additive CA trust bundle (`NODE_EXTRA_CA_CERTS`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RealEnsuredFrontDoor {
    pub port: u16,
    pub connect_port: u16,
    pub supervisor_pid: u32,
    pub trust_bundle_path: String,
    pub trust_warning: Option<String>,
    pub session_token: String,
}

fn epoch_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn epoch_ms_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_secs_f64() * 1000.0).floor())
}

/// Builds production [`EnsureFrontDoorPorts`].
#[must_use]
pub fn real_ensure_ports(
    paths: LayoutPaths,
    spawn_supervisor: SpawnSupervisorFn,
) -> EnsureFrontDoorPorts {
    let ca_file = paths.frontdoor_ca_cert_file.clone();
    let log_paths = paths;
    #[cfg(unix)]
    let request_handover: Option<Arc<dyn Fn(u32) + Send + Sync>> =
        Some(Arc::new(send_handover_signal));
    #[cfg(not(unix))]
    let request_handover: Option<Arc<dyn Fn(u32) + Send + Sync>> = None;

    EnsureFrontDoorPorts {
        fs: Arc::new(RealDoorFs),
        is_running: Arc::new(real_is_process_running),
        now: Arc::new(epoch_ms_u64),
        sleep: Arc::new(|ms| std::thread::sleep(Duration::from_millis(ms))),
        spawn_supervisor,
        verify_listener: Arc::new(move |port| match std::fs::read_to_string(&ca_file) {
            Ok(ca_pem) => probe_front_door_safe_sync(port, &ca_pem, PROBE_TIMEOUT),
            Err(err) => ListenerVerdict::Failed {
                reason: format!("could not read CA certificate {ca_file}: {err}"),
            },
        }),
        stop_supervisor: Arc::new(send_term_signal),
        request_handover,
        record_replacement: Arc::new(move |line| append_door_log(&log_paths, line)),
        kill_supervisor: Arc::new(send_kill_signal),
        is_front_door_supervisor: Arc::new(real_is_front_door_supervisor),
    }
}

/// Ensures the front-door daemon is serving, registers the current launcher PID, and resolves the
/// child trust bundle (`NODE_EXTRA_CA_CERTS`).
///
/// # Errors
///
/// Propagates [`FrontDoorStartError`] on startup failure or if the CA trust bundle cannot be built.
pub fn real_ensure_front_door(
    paths: &LayoutPaths,
    spawn_supervisor: SpawnSupervisorFn,
    inherited_extra_ca_certs: Option<&str>,
    session: Option<FrontDoorSessionDetails>,
) -> Result<RealEnsuredFrontDoor, FrontDoorStartError> {
    let up = ensure_front_door(&EnsureFrontDoorParams {
        paths: paths.clone(),
        launcher_pid: std::process::id(),
        ports: real_ensure_ports(paths.clone(), spawn_supervisor),
        replace: None,
        session,
    })?;
    let trust = resolve_trust_bundle(
        Path::new(&paths.frontdoor_ca_cert_file),
        Path::new(&paths.frontdoor_ca_bundles_dir),
        "NODE_EXTRA_CA_CERTS",
        inherited_extra_ca_certs,
        &FsTrustBundleFs,
    )
    .map_err(|err| FrontDoorStartError(format!("could not resolve CA trust bundle: {err}")))?;
    Ok(RealEnsuredFrontDoor {
        port: up.port,
        connect_port: up.connect_port,
        supervisor_pid: up.supervisor_pid,
        trust_bundle_path: trust.path.to_string_lossy().into_owned(),
        trust_warning: trust.warning,
        session_token: up.token,
    })
}

/// Starts the front-door daemon without registering a persistent launcher session.
///
/// # Errors
///
/// Propagates [`FrontDoorStartError`] if starting the front door fails.
pub fn real_start_front_door(
    paths: &LayoutPaths,
    spawn_supervisor: SpawnSupervisorFn,
) -> Result<StartFrontDoorResult, FrontDoorStartError> {
    start_front_door(
        paths,
        std::process::id(),
        real_ensure_ports(paths.clone(), spawn_supervisor),
    )
}

/// Replaces a serving front door via `SIGUSR2` handover or graceful drain and restart.
///
/// # Errors
///
/// Propagates [`FrontDoorStartError`] if replacing the front door fails.
pub fn real_restart_front_door(
    paths: &LayoutPaths,
    spawn_supervisor: SpawnSupervisorFn,
    reason: RequestedReplacementReason,
) -> Result<RestartFrontDoorResult, FrontDoorStartError> {
    restart_front_door(
        paths,
        std::process::id(),
        reason,
        real_ensure_ports(paths.clone(), spawn_supervisor),
    )
}

/// Removes the frontdoor session registry record for `pid`.
pub fn release_front_door_session(paths: &LayoutPaths, pid: u32) {
    remove_front_door_session(&RealDoorFs, Path::new(&paths.frontdoor_sessions_dir), pid);
}

fn provider_kind(provider: &Value) -> &str {
    provider
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http")
}

/// What a wait for the door's model lists needs besides files: two clocks, a sleep, and the request that asks the door at a port, trusting a certificate and sending a control token, to refresh.
pub struct CatalogueWaitPorts<'a> {
    pub now_ms: &'a dyn Fn() -> f64,
    pub monotonic_ms: &'a dyn Fn() -> f64,
    pub sleep: &'a dyn Fn(Duration),
    pub request_refresh: &'a dyn Fn(u16, &str, &str) -> ListenerVerdict,
}

/// Waits for stale/missing provider model catalogues to be refreshed by `supervisor_pid`. Returns any joined warning message.
#[must_use]
pub fn wait_for_catalogues(
    paths: &LayoutPaths,
    supervisor_pid: u32,
    env: &BTreeMap<String, String>,
    home_dir: &Path,
) -> Option<String> {
    let ports = CatalogueWaitPorts {
        now_ms: &epoch_ms_f64,
        monotonic_ms: &monotonic_ms,
        sleep: &std::thread::sleep,
        request_refresh: &|port, cert, token| {
            request_catalogue_refresh_safe_sync(port, cert, token, PROBE_TIMEOUT)
        },
    };
    wait_for_catalogues_with(paths, supervisor_pid, env, home_dir, &ports)
}

/// [`wait_for_catalogues`] over `ports`.
#[must_use]
pub fn wait_for_catalogues_with(
    paths: &LayoutPaths,
    supervisor_pid: u32,
    env: &BTreeMap<String, String>,
    home_dir: &Path,
    ports: &CatalogueWaitPorts<'_>,
) -> Option<String> {
    let deadline = (ports.monotonic_ms)() + CATALOGUE_REFRESH_DEADLINE_MS as f64;
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    let stored = StoredCatalogue::new(
        paths.clone(),
        TolerantReader::new(Arc::clone(&fs), OnUnreadable::Skip),
    );
    let cfg_fs = DoorConfigFs(Arc::clone(&fs));
    let home_str = home_dir.to_string_lossy().into_owned();
    let mut requested = false;
    let mut warnings = BTreeSet::<String>::new();

    loop {
        if is_declared_front_door(supervisor_pid) {
            break;
        }
        let entries =
            list_providers(&cfg_fs, paths, &parse_url, &mut |_, _| {}).unwrap_or_default();
        let owner = read_front_door_codex_record(
            fs.as_ref(),
            Path::new(&paths.frontdoor_dir),
            supervisor_pid,
            false,
        )
        .ok()
        .flatten();
        let cat_owner = owner.as_ref().map(|o| CatalogueOwner {
            pid: supervisor_pid,
            generation: o.generation.clone(),
        });

        let now_ms = (ports.now_ms)();
        let mut need_wait = false;

        for entry in entries {
            let name = &entry.name;
            let provider = &entry.provider;
            let kind = provider_kind(provider);
            let published = cat_owner
                .as_ref()
                .and_then(|co| read_catalogue_status(Arc::clone(&fs), paths, co, name));

            let failed_under_current_settings = || -> bool {
                if kind != "http" {
                    return true;
                }
                let Some(ref co) = cat_owner else {
                    return true;
                };
                if provider.get("catalogue").is_none_or(Value::is_null) {
                    return false;
                }
                let recorded = read_catalogue_failure(Arc::clone(&fs), paths, co, name)
                    .and_then(|f| f.settings);
                recorded.is_none_or(|r| r == catalogue_settings_fingerprint(provider))
            };

            if kind != "codex"
                && let Some(ref pub_st) = published
                && pub_st.status == crate::keepers::CatalogueRunStatus::Failed
                && let Some(rec_at) = pub_st.recorded_at
                && within(rec_at, now_ms, CATALOGUE_RETRY_MS)
                && failed_under_current_settings()
            {
                warnings.insert(format!("Catalogue refresh failed for {name}"));
                continue;
            }

            if kind == "codex" {
                let (Some(codex_owner), Some(co)) = (owner.as_ref(), cat_owner.as_ref()) else {
                    need_wait = true;
                    continue;
                };
                let cache = stored
                    .cache_text(name, Some(co))
                    .ok()
                    .flatten()
                    .and_then(|raw| parse_catalogue_cache(Some(&raw)));
                let mut codex_env = env.clone();
                codex_env.insert("CODEX_HOME".to_owned(), codex_owner.codex_home.clone());
                let strict_reader = TolerantReader::new(Arc::clone(&fs), OnUnreadable::RaiseAll);
                let fp = match saved_catalogue_fingerprint(
                    provider,
                    paths,
                    &codex_env,
                    &home_str,
                    &strict_reader,
                ) {
                    Ok(v) => v,
                    Err(FingerprintError::Unreadable(error)) => {
                        warnings.insert(format!(
                            "Cannot read the catalogue credentials for {name} ({})",
                            error.fault
                        ));
                        continue;
                    }
                    Err(FingerprintError::Invalid(message)) => {
                        warnings.insert(format!(
                            "Cannot read catalogue credentials for {name}: {message}"
                        ));
                        continue;
                    }
                };
                if let Some(ref status) = published
                    && status.status == crate::keepers::CatalogueRunStatus::Failed
                    && status.fingerprint == fp
                    && let Some(rec_at) = status.recorded_at
                    && within(rec_at, now_ms, CATALOGUE_RETRY_MS)
                {
                    warnings.insert(format!("Catalogue refresh failed for {name}"));
                    continue;
                }
                let missing_or_stale = match (cache, fp) {
                    (Some(c), Some(ref fp_str)) => {
                        is_catalogue_stale(&c, now_ms)
                            || c.supervisor_pid != Some(supervisor_pid)
                            || c.credential_fingerprint.as_deref() != Some(fp_str.as_str())
                    }
                    _ => true,
                };
                if missing_or_stale {
                    need_wait = true;
                }
                continue;
            }

            if kind != "http" || provider.get("catalogue").is_none_or(Value::is_null) {
                continue;
            }
            let cache = stored
                .cache_text(name, None)
                .ok()
                .flatten()
                .and_then(|raw| parse_catalogue_cache(Some(&raw)));
            let digest = stored
                .digest_text(name)
                .ok()
                .flatten()
                .and_then(|raw| parse_catalogue_settings(Some(&raw)));
            let stale_or_mismatch = match cache {
                None => true,
                Some(ref c) => {
                    is_catalogue_stale(c, now_ms)
                        || !catalogue_matches_settings(digest.as_ref(), c.fetched_at, provider)
                }
            };
            if stale_or_mismatch {
                need_wait = true;
            }
        }

        if !need_wait {
            break;
        }
        if (ports.monotonic_ms)() >= deadline {
            warnings.insert("Timed out waiting for provider catalogues".to_owned());
            return Some(warnings.into_iter().collect::<Vec<_>>().join("; "));
        }
        if !requested {
            let door =
                read_front_door_state(fs.as_ref(), Path::new(&paths.frontdoor_state_file), false)
                    .ok()
                    .flatten();
            let token = fs
                .read_file_utf8(Path::new(&paths.frontdoor_control_token_file))
                .ok()
                .flatten()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let (Some(door_st), Some(tok)) = (door, token) else {
                return Some(
                    "The serving front door's catalogue control material is unavailable".to_owned(),
                );
            };
            if door_st.supervisor_pid != Some(supervisor_pid) {
                return Some(
                    "The serving front door's catalogue control material is unavailable".to_owned(),
                );
            }
            let Some(port) = door_st.port else {
                return Some(
                    "The serving front door's catalogue control material is unavailable".to_owned(),
                );
            };
            let Some(cert) = fs
                .read_file_utf8(Path::new(&paths.frontdoor_ca_cert_file))
                .ok()
                .flatten()
            else {
                return Some(
                    "The serving front door's catalogue certificate is unavailable".to_owned(),
                );
            };
            let verdict = (ports.request_refresh)(port, &cert, &tok);
            if let ListenerVerdict::Failed { reason } = verdict {
                return Some(format!(
                    "The front door refused a catalogue refresh: {reason}"
                ));
            }
            requested = true;
        }

        (ports.sleep)(Duration::from_millis(FRONTDOOR_LAUNCHER_POLL_MS));
        let cur_pid =
            read_front_door_state(fs.as_ref(), Path::new(&paths.frontdoor_state_file), false)
                .ok()
                .flatten()
                .and_then(|s| s.supervisor_pid);
        if cur_pid != Some(supervisor_pid) {
            return Some("The front door changed while waiting for provider catalogues".to_owned());
        }
        warnings.clear();
    }

    if warnings.is_empty() {
        None
    } else {
        Some(warnings.into_iter().collect::<Vec<_>>().join("; "))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::net::TcpListener;

    use super::*;
    use crate::capture::{
        declare_this_process_the_front_door, reset_front_door_declaration_for_tests,
    };
    use crate::state::write_front_door_state;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempHome {
        root: PathBuf,
        paths: LayoutPaths,
    }

    impl TempHome {
        fn new(prefix: &str) -> Self {
            let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "agent-shim-realport-{prefix}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&root);
            let paths = LayoutPaths::build(&root.to_string_lossy());
            Self { root, paths }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn listener_readings_skip_dead_door_and_time_live_probes() {
        let state = FrontDoorState {
            port: Some(18000),
            connect_port: Some(18001),
            ..FrontDoorState::default()
        };
        let tick = AtomicU64::new(0);
        let probes = FrontDoorListenerProbes {
            authenticate_provider: Arc::new(|p| {
                if p == 18000 {
                    ListenerVerdict::Ok
                } else {
                    ListenerVerdict::Failed {
                        reason: "wrong port".to_owned(),
                    }
                }
            }),
            connect: Arc::new(|_| ListenerVerdict::Failed {
                reason: "timed out".to_owned(),
            }),
            now_ms: Arc::new(move || (tick.fetch_add(1, Ordering::SeqCst) * 15) as f64),
        };
        assert!(read_front_door_listeners(&state, false, &probes).is_empty());

        let readings = read_front_door_listeners(&state, true, &probes);
        assert_eq!(readings.len(), 2);
        assert_eq!(readings[0].listener, FrontDoorListenerKind::Provider);
        assert!(readings[0].ok);
        assert_eq!(readings[0].reason, None);
        assert_eq!(readings[1].listener, FrontDoorListenerKind::Connect);
        assert!(!readings[1].ok);
        assert_eq!(readings[1].reason.as_deref(), Some("timed out"));
        assert_eq!(
            crate::control_api::format_front_door_listeners(&readings),
            [
                "provider listener: accepting on 127.0.0.1:18000 (probe took 15 ms)",
                "connect surface: NOT accepting on 127.0.0.1:18001 (timed out)",
            ]
        );

        // A listener the state records no port for is not probed.
        let connect_only = FrontDoorState {
            port: None,
            ..state
        };
        let readings = read_front_door_listeners(&connect_only, true, &probes);
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[0].listener, FrontDoorListenerKind::Connect);
    }

    #[tokio::test]
    async fn safe_sync_bridge_works_inside_single_threaded_tokio_runtime() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let verdict = probe_listener_accept_safe_sync(port, Duration::from_secs(2));
        assert_eq!(verdict, ListenerVerdict::Ok);
    }

    #[test]
    fn real_process_helpers_and_ensure_wrappers_work() {
        let own = std::process::id();
        assert!(real_is_process_running(own));
        assert!(!real_is_process_running(0));
        assert!(real_running_among(&[0, own]).contains(&own));

        reset_front_door_declaration_for_tests();
        declare_this_process_the_front_door();
        assert!(real_is_front_door_supervisor(own));
        reset_front_door_declaration_for_tests();

        let home = TempHome::new("ensure");
        let fs = Arc::new(RealDoorFs);
        let ca = agent_shim_net::x509::generate_ca(agent_shim_net::x509::now_unix_secs()).unwrap();
        fs.mkdir_private(Path::new(&home.paths.frontdoor_ca_dir))
            .unwrap();
        std::fs::write(&home.paths.frontdoor_ca_cert_file, &ca.cert_pem).unwrap();

        let err = real_restart_front_door(
            &home.paths,
            Arc::new(|_| Err("no spawn".to_owned())),
            RequestedReplacementReason::RestartCommand,
        )
        .unwrap();
        assert_eq!(err, RestartFrontDoorResult::NotRunning);

        write_front_door_state(
            fs.as_ref(),
            Path::new(&home.paths.frontdoor_state_file),
            &FrontDoorState {
                protocol: Some(crate::state::FRONT_DOOR_PROTOCOL),
                supervisor_pid: Some(own),
                ..FrontDoorState::default()
            },
        )
        .unwrap();
        let st =
            real_start_front_door(&home.paths, Arc::new(|_| Err("no spawn".to_owned()))).unwrap();
        assert_eq!(st, StartFrontDoorResult::AlreadyRunning { pid: own });

        let wait_warn = wait_for_catalogues(&home.paths, own, &BTreeMap::new(), &home.root);
        // None when declared front door short-circuits; with reset declaration and no HTTP providers it also returns None.
        assert_eq!(wait_warn, None);
    }
}
