//! Front-door supervisor lifecycle, process-table liveness parsing, binary-turnover detection, graceful draining, `SIGUSR2` handover coordination, and fault-tolerant tick loop.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_net::http_client::ListenSource;

use crate::handover::{HandoverListenerName, HandoverOutcome, Predecessor};
use crate::listeners::FrontDoorListenerHandle;
use crate::state::{
    DoorFs, FRONT_DOOR_PROTOCOL, FrontDoorDirectRecord, FrontDoorSessionSummary, FrontDoorState,
    catalogue_generation_dir, mark_front_door_draining, prune_abandoned_catalogue_generations,
    prune_dead_front_door_sessions, read_front_door_state, remove_front_door_codex_home,
    remove_front_door_direct_record, unmark_front_door_draining, write_front_door_codex_home,
    write_front_door_direct_record, write_front_door_state,
};
use crate::watchdog::DoorWatchdog;

/// Hidden CLI argument identifying a front-door supervisor process (`__frontdoor-supervisor`).
pub const FRONT_DOOR_SUPERVISOR_ARGUMENT: &str = "__frontdoor-supervisor";

/// Poll interval between idle checks in [`await_pid_exit`] (`AWAIT_PID_POLL_MS = 50`).
const AWAIT_PID_POLL_MS: u64 = 50;

/// Returned by a tick-bounded [`run_front_door_supervisor`] run that reached `tick_limit` while
/// still serving. Never an OS process exit code (`FRONTDOOR_SUPERVISOR_STILL_RUNNING = -1`).
pub const FRONTDOOR_SUPERVISOR_STILL_RUNNING: i32 = -1;

/// Supervisor idle-clock tick cadence (`FRONTDOOR_POLL_MS = 1_000`).
pub const FRONTDOOR_POLL_MS: u64 = 1_000;

const MS_PER_MINUTE: u64 = 60_000;

/// File identity of the installed executable (`dev`, `ino`, `size`, `mtime_ms`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnExecutableStat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ms: i64,
}

/// Resolves the installed entry watched by the supervisor's binary-turnover check.
#[must_use]
pub fn watched_install_entry(
    resolved_own_executable: &Path,
    sibling_exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let raw = resolved_own_executable.to_string_lossy();
    let (dir_prefix, base) = match raw.rfind(['/', '\\']) {
        Some(idx) => (&raw[..=idx], &raw[idx + 1..]),
        None => ("", raw.as_ref()),
    };
    let (stem, ext) = match base.rfind('.') {
        Some(dot) if dot > 0 => (&base[..dot], &base[dot..]),
        _ => (base, ""),
    };
    if stem == "agent-shim" {
        return resolved_own_executable.to_path_buf();
    }
    let sibling = PathBuf::from(format!("{dir_prefix}agent-shim{ext}"));
    if sibling_exists(&sibling) {
        sibling
    } else {
        resolved_own_executable.to_path_buf()
    }
}

/// Stats `path` (following symlinks) to capture an [`OwnExecutableStat`], or `None` if absent.
#[must_use]
pub fn stat_executable_identity(path: &Path) -> Option<OwnExecutableStat> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        let mtime_ms = meta
            .mtime()
            .saturating_mul(1_000)
            .saturating_add(meta.mtime_nsec() / 1_000_000);
        Some(OwnExecutableStat {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_ms,
        })
    }
    #[cfg(windows)]
    {
        let id = agent_shim_win::fs::file_identity(path).ok()?;
        let meta = std::fs::metadata(path).ok()?;
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| {
                i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
            });
        Some(OwnExecutableStat {
            dev: u64::from(id.volume_serial),
            ino: id.file_index,
            size: meta.len(),
            mtime_ms,
        })
    }
}

/// Deduplicated logger for background loops.
pub struct FaultLog {
    name: String,
    log: Arc<dyn Fn(&str) + Send + Sync>,
    last_fault: Option<String>,
}

impl std::fmt::Debug for FaultLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultLog")
            .field("name", &self.name)
            .field("last_fault", &self.last_fault)
            .finish_non_exhaustive()
    }
}

impl FaultLog {
    #[must_use]
    pub fn new(name: impl Into<String>, log: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        Self {
            name: name.into(),
            log,
            last_fault: None,
        }
    }

    pub fn failed(&mut self, fault: &str) {
        if self.last_fault.as_deref() != Some(fault) {
            self.last_fault = Some(fault.to_owned());
            (self.log)(&format!("{} failed: {fault}", self.name));
        }
    }

    pub fn succeeded(&mut self) {
        if self.last_fault.take().is_some() {
            (self.log)(&format!("{} ticked again", self.name));
        }
    }
}

/// Publishes supervisor lifecycle transitions to the door's event backbone (`DoorHealthPublisher`).
pub trait DoorHealthSink: Send + Sync {
    fn generation(&self, provider_port: u16, connect_port: u16, direct_port: u16);
    fn listener_failed(&self, listener: &str, message: &str);
    fn binary_turnover(&self);
    fn idle_shutdown(&self);
    fn superseded(&self, owner_pid: u32);
    fn drained(&self);
}

/// No-op [`DoorHealthSink`] for headless hosts or isolated tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopDoorHealthSink;

impl DoorHealthSink for NoopDoorHealthSink {
    fn generation(&self, _provider_port: u16, _connect_port: u16, _direct_port: u16) {}
    fn listener_failed(&self, _listener: &str, _message: &str) {}
    fn binary_turnover(&self) {}
    fn idle_shutdown(&self) {}
    fn superseded(&self, _owner_pid: u32) {}
    fn drained(&self) {}
}

/// Result of listing running `__frontdoor-supervisor` processes for a UID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontDoorSupervisorListing {
    Ok { pids: Vec<u32> },
    Err { message: String },
}

/// Captures one `ps` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PsRun {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
}

/// Result of verifying PIDs against `ps` (`FrontDoorLiveness`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrontDoorLiveness {
    pub doors: BTreeSet<u32>,
    pub unknown: BTreeMap<u32, String>,
}

/// Parses ascending PIDs from `ps -o pid=,command=` lines whose whole-token arguments contain
/// [`FRONT_DOOR_SUPERVISOR_ARGUMENT`].
#[must_use]
pub fn parse_front_door_supervisor_pids(ps_output: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in ps_output.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid_text) = parts.next() else {
            continue;
        };
        if let Ok(pid) = pid_text.parse::<u32>()
            && pid > 0
            && parts.any(|arg| arg == FRONT_DOOR_SUPERVISOR_ARGUMENT)
        {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

/// Lists `__frontdoor-supervisor` PIDs owned by `uid` via `ps -U <uid> -o pid=,command=`.
pub fn list_front_door_supervisors(
    run_ps: impl FnOnce(&str, &[&str]) -> PsRun,
    uid: u32,
) -> FrontDoorSupervisorListing {
    let uid_str = uid.to_string();
    let result = run_ps("ps", &["-U", &uid_str, "-o", "pid=,command="]);
    if let Some(err) = result.error {
        return FrontDoorSupervisorListing::Err { message: err };
    }
    match result.status {
        None => FrontDoorSupervisorListing::Err {
            message: "ps could not be run".to_owned(),
        },
        Some(0) => FrontDoorSupervisorListing::Ok {
            pids: parse_front_door_supervisor_pids(&result.stdout),
        },
        Some(status) => {
            let stderr = result.stderr.trim();
            let suffix = if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            };
            FrontDoorSupervisorListing::Err {
                message: format!("ps exited {status}{suffix}"),
            }
        }
    }
}

fn parse_pid_too_large(line: &str) -> Option<u32> {
    let rest = line.trim().strip_prefix("ps: process id too large: ")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

fn refused_every_pid_as_too_large(run: &PsRun, asked: &[u32]) -> bool {
    if run.status != Some(1) || !run.stdout.trim().is_empty() || asked.is_empty() {
        return false;
    }
    let lines: Vec<&str> = run
        .stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    let mut too_large = HashSet::new();
    for line in &lines {
        let Some(pid) = parse_pid_too_large(line) else {
            return false;
        };
        too_large.insert(pid);
    }
    asked.iter().all(|pid| too_large.contains(pid))
}

fn ps_failure(run: &PsRun) -> Option<String> {
    if let Some(ref err) = run.error {
        return Some(err.clone());
    }
    let Some(status) = run.status else {
        return Some("ps was terminated before it answered".to_owned());
    };
    let none_exist = status == 1 && run.stdout.trim().is_empty() && run.stderr.trim().is_empty();
    if status != 0 && !none_exist {
        let stderr = run.stderr.trim();
        let suffix = if stderr.is_empty() {
            String::new()
        } else {
            format!(": {stderr}")
        };
        return Some(format!("ps exited {status}{suffix}"));
    }
    None
}

/// Evaluates `ps -o pid=,stat=,command= -p <pids>` output for `asked`, matching
/// `frontDoorLivenessFromPs`.
#[must_use]
pub fn front_door_liveness_from_ps(run: &PsRun, asked: &[u32]) -> FrontDoorLiveness {
    if refused_every_pid_as_too_large(run, asked) {
        return FrontDoorLiveness::default();
    }
    if let Some(failure) = ps_failure(run) {
        let unknown = asked.iter().map(|&pid| (pid, failure.clone())).collect();
        return FrontDoorLiveness {
            doors: BTreeSet::new(),
            unknown,
        };
    }
    let asked_set: HashSet<u32> = asked.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut doors = BTreeSet::new();
    for line in run.stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid) = parts.next().and_then(|t| t.parse::<u32>().ok()) else {
            continue;
        };
        let stat = parts.next();
        if !asked_set.contains(&pid) || !seen.insert(pid) {
            continue;
        }
        if let Some(st) = stat
            && !st.starts_with('Z')
            && parts.any(|arg| arg == FRONT_DOOR_SUPERVISOR_ARGUMENT)
        {
            doors.insert(pid);
        }
    }
    FrontDoorLiveness {
        doors,
        unknown: BTreeMap::new(),
    }
}

/// Batch checks `pids` via `run_ps`, falling back to per-PID queries if a batch query leaves
/// entries unknown (e.g. macOS `ps` refusing the whole batch over one out-of-range PID).
pub fn front_door_liveness_of(
    pids: &[u32],
    mut run_ps: impl FnMut(&[u32]) -> PsRun,
) -> FrontDoorLiveness {
    if pids.is_empty() {
        return FrontDoorLiveness::default();
    }
    let batch = front_door_liveness_from_ps(&run_ps(pids), pids);
    if batch.unknown.is_empty() || pids.len() == 1 {
        return batch;
    }
    let mut merged = FrontDoorLiveness::default();
    for &pid in pids {
        let single = front_door_liveness_from_ps(&run_ps(&[pid]), &[pid]);
        merged.doors.extend(single.doors);
        merged.unknown.extend(single.unknown);
    }
    merged
}

/// The three listening surfaces passed to a `SIGUSR2` handover runner while still accepting.
#[derive(Clone)]
pub struct HandoverSockets {
    pub provider: Arc<dyn FrontDoorListenerHandle>,
    pub connect: Arc<dyn FrontDoorListenerHandle>,
    pub direct: Arc<dyn FrontDoorListenerHandle>,
}

impl std::fmt::Debug for HandoverSockets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandoverSockets")
            .field("provider_port", &self.provider.port())
            .field("connect_port", &self.connect.port())
            .field("direct_port", &self.direct.port())
            .finish()
    }
}

/// Callback executing a planned socket handover to a newly spawned successor door.
pub type HandoverRunner = Arc<
    dyn Fn(HandoverSockets) -> Pin<Box<dyn Future<Output = HandoverOutcome> + Send>> + Send + Sync,
>;

/// Watch-channel signal and handover runner injected into [`FrontDoorSupervisorPorts`].
#[derive(Clone)]
pub struct HandoverHooks {
    pub requested: watch::Receiver<bool>,
    pub run: HandoverRunner,
}

impl std::fmt::Debug for HandoverHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandoverHooks")
            .field("requested", &*self.requested.borrow())
            .finish_non_exhaustive()
    }
}

/// Watchdog respawn chain metadata attached to generations >= 1.
#[derive(Clone)]
pub struct RespawnChain {
    pub generation: u32,
    pub start_next: Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>,
}

impl std::fmt::Debug for RespawnChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RespawnChain")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Async sleep callback used by the supervisor tick loop.
pub type AsyncSleepFn =
    Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
/// Batch zombie-aware PID liveness query callback.
pub type RunningAmongFn =
    Arc<dyn Fn(Vec<u32>) -> Pin<Box<dyn Future<Output = HashSet<u32>> + Send>> + Send + Sync>;
/// Async listener starter callback (provider, CONNECT, or direct surface).
pub type StartListenerFn = Arc<
    dyn Fn(
            ListenSource,
        )
            -> Pin<Box<dyn Future<Output = Result<Arc<dyn FrontDoorListenerHandle>, String>> + Send>>
        + Send
        + Sync,
>;
/// Registry observation callback emitting launch lifecycle events.
pub type ObserveLaunchRegistryFn = Arc<dyn Fn(&[FrontDoorSessionSummary], &[u32]) + Send + Sync>;

/// Effect dependencies injected into [`run_front_door_supervisor`].
pub struct FrontDoorSupervisorPorts {
    pub fs: Arc<dyn DoorFs>,
    pub paths: LayoutPaths,
    pub registry: Arc<crate::registry::LiveSessionRegistry>,
    pub own_pid: u32,
    pub codex_home: String,
    pub catalogue_generation: String,
    pub on_serving: Arc<dyn Fn() + Send + Sync>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub sleep: AsyncSleepFn,
    pub is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    pub running_among: RunningAmongFn,
    pub start_provider_listener: StartListenerFn,
    pub start_connect_listener: StartListenerFn,
    pub start_direct_listener: StartListenerFn,
    pub close_rc_stream_hub:
        Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>,
    pub start_watchdog: Option<Arc<dyn Fn() -> DoorWatchdog + Send + Sync>>,
    pub retire: Option<watch::Receiver<bool>>,
    pub handover: Option<HandoverHooks>,
    pub predecessor: Option<Arc<dyn Predecessor>>,
    pub respawn_chain: Option<RespawnChain>,
    pub stop_background_work: Option<Arc<dyn Fn() + Send + Sync>>,
    pub observe_launch_registry: ObserveLaunchRegistryFn,
    pub door_health: Arc<dyn DoorHealthSink>,
    pub stat_own_executable: Arc<dyn Fn() -> Option<OwnExecutableStat> + Send + Sync>,
    pub check_quota_expiry: Arc<dyn Fn() + Send + Sync>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl std::fmt::Debug for FrontDoorSupervisorPorts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrontDoorSupervisorPorts")
            .field("own_pid", &self.own_pid)
            .field("codex_home", &self.codex_home)
            .field("catalogue_generation", &self.catalogue_generation)
            .finish_non_exhaustive()
    }
}

/// Options bounding [`run_front_door_supervisor`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunFrontDoorSupervisorOptions {
    /// Bounds loop iterations so tests can inspect steady state (`FRONTDOOR_SUPERVISOR_STILL_RUNNING`).
    pub tick_limit: Option<u64>,
}

/// Waits until `pid` is no longer running (zombie-aware) and returns how many milliseconds elapsed.
pub async fn await_pid_exit(
    pid: u32,
    is_running: impl Fn(u32) -> bool,
    now: impl Fn() -> u64,
    sleep: impl Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>,
) -> u64 {
    let started_at = now();
    while is_running(pid) {
        sleep(Duration::from_millis(AWAIT_PID_POLL_MS)).await;
    }
    now().saturating_sub(started_at)
}

fn sticky_state(
    last_port: Option<u16>,
    last_connect_port: Option<u16>,
    last_direct_port: Option<u16>,
) -> FrontDoorState {
    FrontDoorState {
        last_port,
        last_connect_port,
        last_direct_port,
        ..FrontDoorState::default()
    }
}

async fn superseding_owner(
    fs: &dyn DoorFs,
    state_file: &Path,
    own_pid: u32,
    running_among: &(
         dyn Fn(Vec<u32>) -> Pin<Box<dyn Future<Output = HashSet<u32>> + Send>> + Send + Sync
     ),
) -> Option<u32> {
    let owner = read_front_door_state(fs, state_file, false)
        .ok()
        .flatten()?
        .supervisor_pid?;
    if owner == own_pid {
        return None;
    }
    let running = running_among(vec![owner]).await;
    running.contains(&owner).then_some(owner)
}

async fn wait_for_true(rx: &mut Option<watch::Receiver<bool>>) {
    let Some(rx) = rx.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
            return;
        }
    }
}

async fn pause_tick(
    retire: &mut Option<watch::Receiver<bool>>,
    handover: &mut Option<watch::Receiver<bool>>,
    superseded: bool,
    sleep: &(dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync),
) {
    let mut disabled_handover = None;
    let handover_slot = if superseded {
        &mut disabled_handover
    } else {
        handover
    };
    tokio::select! {
        biased;
        () = wait_for_true(retire) => {}
        () = wait_for_true(handover_slot) => {}
        () = sleep(Duration::from_millis(FRONTDOOR_POLL_MS)) => {}
    }
}

fn is_signalled_true(rx: Option<&watch::Receiver<bool>>) -> bool {
    rx.is_some_and(|r| *r.borrow())
}

fn remove_own_generation_dir(
    fs: &dyn DoorFs,
    catalogue_dir: &Path,
    own_pid: u32,
    generation: &str,
) {
    if let Ok(dir) = catalogue_generation_dir(catalogue_dir, own_pid, generation) {
        let _ = fs.remove_recursive(&dir);
    }
}

/// Runs the front-door supervisor loop.
#[allow(clippy::too_many_lines)]
pub async fn run_front_door_supervisor(
    idle_shutdown_minutes: u64,
    ports: FrontDoorSupervisorPorts,
    options: RunFrontDoorSupervisorOptions,
) -> i32 {
    let quiet_log = Arc::clone(&ports.log);
    let log = |line: &str| {
        quiet_log(line);
    };

    let fs = &ports.fs;
    let frontdoor_dir = PathBuf::from(&ports.paths.frontdoor_dir);
    let state_file = PathBuf::from(&ports.paths.frontdoor_state_file);
    let lock_file = PathBuf::from(&ports.paths.frontdoor_lock_file);
    let sessions_dir = PathBuf::from(&ports.paths.frontdoor_sessions_dir);
    let direct_dir = PathBuf::from(&ports.paths.frontdoor_direct_records_dir);
    let draining_dir = PathBuf::from(&ports.paths.frontdoor_draining_dir);
    let catalogue_dir = PathBuf::from(&ports.paths.catalogue_dir);

    let serving_binary = (ports.stat_own_executable)();
    let previous = read_front_door_state(fs.as_ref(), &state_file, false)
        .ok()
        .flatten();
    let mut last_port = previous.as_ref().and_then(|s| s.last_port);
    let mut last_connect_port = previous.as_ref().and_then(|s| s.last_connect_port);
    let mut last_direct_port = previous.as_ref().and_then(|s| s.last_direct_port);

    let predecessor = ports.predecessor.as_ref();

    let fail = |message: String,
                last_p: Option<u16>,
                last_cp: Option<u16>,
                last_dp: Option<u16>| {
        let ports_close_hub = Arc::clone(&ports.close_rc_stream_hub);
        let fs_ref = Arc::clone(fs);
        let state_path = state_file.clone();
        let lock_path = lock_file.clone();
        let log_fn = Arc::clone(&ports.log);
        let own_pid = ports.own_pid;
        let is_predecessor_none = ports.predecessor.is_none();
        let respawn_chain = ports.respawn_chain.clone();
        async move {
            ports_close_hub().await;
            if is_predecessor_none {
                let mut st = sticky_state(last_p, last_cp, last_dp);
                st.last_error = Some(message.clone());
                let _ = write_front_door_state(fs_ref.as_ref(), &state_path, &st);
                let _ = fs_ref.remove_recursive(&lock_path);
            }
            log_fn(&format!("agent-shim frontdoor supervisor: {message}"));
            if is_predecessor_none
                && let Some(chain) = respawn_chain
                && chain.generation > 0
            {
                log_fn(&format!(
                    "agent-shim frontdoor supervisor {own_pid}: this door is generation {} of the watchdog's respawn chain and nothing waits on it, so it starts generation {} rather than leaving no door",
                    chain.generation,
                    chain.generation + 1
                ));
                (chain.start_next)().await;
            }
            1
        }
    };

    if predecessor.is_none() {
        let mut claim = sticky_state(last_port, last_connect_port, last_direct_port);
        claim.supervisor_pid = Some(ports.own_pid);
        if let Err(err) = write_front_door_state(fs.as_ref(), &state_file, &claim) {
            let message = format!("could not record that this door is starting: {err}");
            return fail(message, last_port, last_connect_port, last_direct_port).await;
        }
    }

    let previous_sticky = last_port;
    let provider_src = match predecessor {
        Some(pred) => pred.take(HandoverListenerName::Provider).await,
        None => Ok(ListenSource::PreferredPort(last_port)),
    };
    let http = match provider_src {
        Ok(src) => match (ports.start_provider_listener)(src).await {
            Ok(h) => h,
            Err(err) => {
                ports.door_health.listener_failed("provider", &err);
                return fail(
                    format!("could not start the provider listener: {err}"),
                    last_port,
                    last_connect_port,
                    last_direct_port,
                )
                .await;
            }
        },
        Err(err) => {
            ports.door_health.listener_failed("provider", &err);
            return fail(
                format!("could not start the provider listener: {err}"),
                last_port,
                last_connect_port,
                last_direct_port,
            )
            .await;
        }
    };
    if let Some(prev) = previous_sticky
        && http.port() != prev
    {
        log(&format!(
            "agent-shim frontdoor supervisor: sticky port {prev} was occupied; moving to {} (sessions launched against the old port are stale until they relaunch)",
            http.port()
        ));
    }
    last_port = Some(http.port());

    let previous_sticky_connect = last_connect_port;
    let connect_src = match predecessor {
        Some(pred) => pred.take(HandoverListenerName::Connect).await,
        None => Ok(ListenSource::PreferredPort(last_connect_port)),
    };
    let connect = match connect_src {
        Ok(src) => match (ports.start_connect_listener)(src).await {
            Ok(c) => c,
            Err(err) => {
                http.close().await;
                ports.door_health.listener_failed("connect", &err);
                return fail(
                    format!("could not start the CONNECT surface: {err}"),
                    last_port,
                    last_connect_port,
                    last_direct_port,
                )
                .await;
            }
        },
        Err(err) => {
            http.close().await;
            ports.door_health.listener_failed("connect", &err);
            return fail(
                format!("could not start the CONNECT surface: {err}"),
                last_port,
                last_connect_port,
                last_direct_port,
            )
            .await;
        }
    };
    if let Some(prev) = previous_sticky_connect
        && connect.port() != prev
    {
        log(&format!(
            "agent-shim frontdoor supervisor: sticky CONNECT port {prev} was occupied; moving to {} (OAuth sessions launched against the old port are stale until they relaunch)",
            connect.port()
        ));
    }
    last_connect_port = Some(connect.port());

    let previous_sticky_direct = last_direct_port;
    let direct_src = match predecessor {
        Some(pred) => pred.take(HandoverListenerName::Direct).await,
        None => Ok(ListenSource::PreferredPort(last_direct_port)),
    };
    let direct = match direct_src {
        Ok(src) => match (ports.start_direct_listener)(src).await {
            Ok(d) => d,
            Err(err) => {
                connect.close().await;
                http.close().await;
                ports.door_health.listener_failed("direct", &err);
                return fail(
                    format!("could not start the direct listener: {err}"),
                    last_port,
                    last_connect_port,
                    last_direct_port,
                )
                .await;
            }
        },
        Err(err) => {
            connect.close().await;
            http.close().await;
            ports.door_health.listener_failed("direct", &err);
            return fail(
                format!("could not start the direct listener: {err}"),
                last_port,
                last_connect_port,
                last_direct_port,
            )
            .await;
        }
    };
    if let Some(prev) = previous_sticky_direct
        && direct.port() != prev
    {
        log(&format!(
            "agent-shim frontdoor supervisor: sticky direct port {prev} was occupied; moving to {} (headroom admits the new address once its supervisor rewrites the allowlist file)",
            direct.port()
        ));
    }
    last_direct_port = Some(direct.port());

    let serving_state = FrontDoorState {
        protocol: Some(FRONT_DOOR_PROTOCOL),
        supervisor_pid: Some(ports.own_pid),
        port: Some(http.port()),
        last_port,
        connect_port: Some(connect.port()),
        last_connect_port,
        direct_port: Some(direct.port()),
        last_direct_port,
        last_error: None,
    };
    let record = FrontDoorDirectRecord {
        pid: ports.own_pid,
        direct_port: direct.port(),
    };
    let recorded = write_front_door_direct_record(fs.as_ref(), &direct_dir, record)
        .and_then(|()| {
            write_front_door_codex_home(
                fs.as_ref(),
                &frontdoor_dir,
                ports.own_pid,
                &ports.codex_home,
                &ports.catalogue_generation,
            )
        })
        .and_then(|()| write_front_door_state(fs.as_ref(), &state_file, &serving_state));
    if let Err(err) = recorded {
        // A door no launch can find would hold its ports until it idled out.
        direct.close().await;
        connect.close().await;
        http.close().await;
        remove_front_door_direct_record(fs.as_ref(), &direct_dir, ports.own_pid);
        remove_front_door_codex_home(fs.as_ref(), &frontdoor_dir, ports.own_pid);
        let message = format!("could not record what the front door serves on: {err}");
        return fail(message, last_port, last_connect_port, last_direct_port).await;
    }

    let own_gen = &ports.catalogue_generation;
    prune_abandoned_catalogue_generations(
        fs.as_ref(),
        &catalogue_dir,
        ports.own_pid,
        own_gen,
        |pids| (ports.running_among)(pids),
    )
    .await;

    (ports.on_serving)();
    ports
        .door_health
        .generation(http.port(), connect.port(), direct.port());

    match predecessor {
        None => {
            let _ = fs.remove_recursive(&lock_file);
        }
        Some(pred) => {
            pred.serving().await;
        }
    }

    let handover_suffix = if predecessor.is_none() {
        ""
    } else {
        ", taken over from the door it replaced"
    };
    log(&format!(
        "agent-shim frontdoor supervisor {}: front door on 127.0.0.1:{}, CONNECT surface on 127.0.0.1:{}{}",
        ports.own_pid,
        http.port(),
        connect.port(),
        handover_suffix
    ));

    let watchdog = ports.start_watchdog.as_ref().map(|start| start());

    let retire_by_drain = |wd: &Option<DoorWatchdog>| {
        let log_fn = Arc::clone(&ports.log);
        let own_pid = ports.own_pid;
        let stop_bg = ports.stop_background_work.clone();
        let d_ref = Arc::clone(&direct);
        let c_ref = Arc::clone(&connect);
        let h_ref = Arc::clone(&http);
        let fs_ref = Arc::clone(fs);
        let state_path = state_file.clone();
        let running_among = Arc::clone(&ports.running_among);
        let draining_path = draining_dir.clone();
        let direct_path = direct_dir.clone();
        let fd_path = frontdoor_dir.clone();
        let cat_path = catalogue_dir.clone();
        let gen_id = ports.catalogue_generation.clone();
        let close_hub = Arc::clone(&ports.close_rc_stream_hub);
        if let Some(w) = wd {
            w.stop();
        }
        if let Some(ref stop) = stop_bg {
            stop();
        }
        async move {
            log_fn(&format!(
                "agent-shim frontdoor supervisor {own_pid}: releasing the front door's addresses and finishing the connections it carries"
            ));
            let drain_d = tokio::spawn(async move { d_ref.drain().await });
            let drain_c = tokio::spawn(async move { c_ref.drain().await });
            let drain_h = tokio::spawn(async move { h_ref.drain().await });
            // Ensure each listener closes its bound socket before relinquishing state.json ownership.
            tokio::task::yield_now().await;
            if superseding_owner(fs_ref.as_ref(), &state_path, own_pid, &*running_among)
                .await
                .is_none()
            {
                let _ = write_front_door_state(
                    fs_ref.as_ref(),
                    &state_path,
                    &sticky_state(last_port, last_connect_port, last_direct_port),
                );
            }
            let _ = mark_front_door_draining(fs_ref.as_ref(), &draining_path, own_pid);
            close_hub().await;
            let _ = tokio::join!(drain_d, drain_c, drain_h);
            unmark_front_door_draining(fs_ref.as_ref(), &draining_path, own_pid);
            remove_front_door_direct_record(fs_ref.as_ref(), &direct_path, own_pid);
            remove_front_door_codex_home(fs_ref.as_ref(), &fd_path, own_pid);
            remove_own_generation_dir(fs_ref.as_ref(), &cat_path, own_pid, &gen_id);
            log_fn(&format!(
                "agent-shim frontdoor supervisor {own_pid}: the connections this door carried have ended; exiting"
            ));
            0
        }
    };

    let close_serving = |wd: &Option<DoorWatchdog>| {
        if let Some(w) = wd {
            w.stop();
        }
        let d_ref = Arc::clone(&direct);
        let c_ref = Arc::clone(&connect);
        let h_ref = Arc::clone(&http);
        let close_hub = Arc::clone(&ports.close_rc_stream_hub);
        let fs_ref = Arc::clone(fs);
        let direct_path = direct_dir.clone();
        let fd_path = frontdoor_dir.clone();
        let cat_path = catalogue_dir.clone();
        let own_pid = ports.own_pid;
        let gen_id = ports.catalogue_generation.clone();
        async move {
            d_ref.close().await;
            c_ref.close().await;
            h_ref.close().await;
            close_hub().await;
            remove_front_door_direct_record(fs_ref.as_ref(), &direct_path, own_pid);
            remove_front_door_codex_home(fs_ref.as_ref(), &fd_path, own_pid);
            remove_own_generation_dir(fs_ref.as_ref(), &cat_path, own_pid, &gen_id);
        }
    };

    let mut idle_since: Option<u64> = None;
    let mut ticks: u64 = 0;
    let mut superseded_by: Option<u32> = None;
    let mut served: Option<Vec<FrontDoorSessionSummary>> = None;

    let binary_replaced = || -> bool {
        let current = (ports.stat_own_executable)();
        matches!((current, serving_binary), (Some(c), Some(s)) if c != s)
    };

    let mut retire_rx = ports.retire;
    let (mut handover_rx, handover_run) = match ports.handover {
        Some(h) => (Some(h.requested), Some(h.run)),
        None => (None, None),
    };

    let mut tick_faults = FaultLog::new(
        format!("agent-shim frontdoor supervisor {} tick", ports.own_pid),
        Arc::clone(&ports.log),
    );

    loop {
        if is_signalled_true(retire_rx.as_ref()) {
            log(&format!(
                "agent-shim frontdoor supervisor {}: asked to exit",
                ports.own_pid
            ));
            return retire_by_drain(&watchdog).await;
        }

        if is_signalled_true(handover_rx.as_ref())
            && superseded_by.is_none()
            && let Some(ref run) = handover_run
        {
            log(&format!(
                "agent-shim frontdoor supervisor {}: asked to hand the front door's listeners to a successor; accepting on them until it serves",
                ports.own_pid
            ));
            let outcome = run(HandoverSockets {
                provider: Arc::clone(&http),
                connect: Arc::clone(&connect),
                direct: Arc::clone(&direct),
            })
            .await;
            match outcome {
                HandoverOutcome::Ok { successor_pid } => {
                    log(&format!(
                        "agent-shim frontdoor supervisor {}: successor {successor_pid} serves the front door's listeners",
                        ports.own_pid
                    ));
                    ports.door_health.superseded(successor_pid);
                }
                HandoverOutcome::Failed { reason } => {
                    log(&format!(
                        "agent-shim frontdoor supervisor {}: the handover failed ({reason}); retiring by drain so a successor is started on the released addresses",
                        ports.own_pid
                    ));
                }
            }
            return retire_by_drain(&watchdog).await;
        }

        if let Some(limit) = options.tick_limit
            && ticks >= limit
        {
            if let Some(ref wd) = watchdog {
                wd.stop();
            }
            return FRONTDOOR_SUPERVISOR_STILL_RUNNING;
        }

        ticks += 1;

        let tick_result = async {
            let listed = ports.registry.rescan()?;
            let pids: Vec<u32> = listed.iter().map(|s| s.pid).collect();
            let running = (ports.running_among)(pids).await;
            let pruned =
                prune_dead_front_door_sessions(fs.as_ref(), &sessions_dir, &listed, &|pid| {
                    running.contains(&pid)
                });
            ports.registry.forget(&pruned);
            (ports.observe_launch_registry)(&listed, &pruned);
            (ports.check_quota_expiry)();
            Ok::<_, std::io::Error>((listed, pruned))
        }
        .await;

        let (listed, pruned) = match tick_result {
            Ok(v) => {
                tick_faults.succeeded();
                v
            }
            Err(err) => {
                tick_faults.failed(&err.to_string());
                pause_tick(
                    &mut retire_rx,
                    &mut handover_rx,
                    superseded_by.is_some(),
                    &*ports.sleep,
                )
                .await;
                continue;
            }
        };

        let pruned_set: HashSet<u32> = pruned.into_iter().collect();
        let live: Vec<FrontDoorSessionSummary> = listed
            .into_iter()
            .filter(|s| !pruned_set.contains(&s.pid))
            .collect();

        if let Some(owner) = superseded_by {
            let initial = served.take().unwrap_or_else(|| {
                live.iter()
                    .copied()
                    .filter(|s| {
                        s.pid != ports.own_pid
                            && s.pid != owner
                            && (s.supervisor_pid.is_none()
                                || s.supervisor_pid == Some(ports.own_pid))
                    })
                    .collect()
            });
            let remaining: Vec<FrontDoorSessionSummary> = initial
                .into_iter()
                .filter(|own| {
                    live.iter()
                        .any(|s| s.pid == own.pid && s.started_at == own.started_at)
                })
                .collect();
            if remaining.is_empty() {
                log(
                    "agent-shim frontdoor supervisor: the sessions this superseded door served have ended; closing the front door and exiting",
                );
                ports.door_health.drained();
                close_serving(&watchdog).await;
                return 0;
            }
            served = Some(remaining);
            pause_tick(&mut retire_rx, &mut handover_rx, true, &*ports.sleep).await;
            continue;
        }

        superseded_by = superseding_owner(
            fs.as_ref(),
            &state_file,
            ports.own_pid,
            &*ports.running_among,
        )
        .await;
        if let Some(owner) = superseded_by {
            log(&format!(
                "agent-shim frontdoor supervisor {}: supervisor {owner} now owns the front door; taking no new sessions and exiting once the sessions this door serves have ended",
                ports.own_pid
            ));
            ports.door_health.superseded(owner);
            pause_tick(&mut retire_rx, &mut handover_rx, true, &*ports.sleep).await;
            continue;
        }

        if live.is_empty() {
            if ticks > 1 && binary_replaced() {
                log(
                    "agent-shim frontdoor supervisor: the installed binary changed and no sessions are live; turning the door over for the next launch",
                );
                ports.door_health.binary_turnover();
                close_serving(&watchdog).await;
                if superseding_owner(
                    fs.as_ref(),
                    &state_file,
                    ports.own_pid,
                    &*ports.running_among,
                )
                .await
                .is_none()
                {
                    let _ = write_front_door_state(
                        fs.as_ref(),
                        &state_file,
                        &sticky_state(last_port, last_connect_port, last_direct_port),
                    );
                }
                return 0;
            }
            let now_ms = (ports.now)();
            let start = *idle_since.get_or_insert(now_ms);
            if now_ms.saturating_sub(start) >= idle_shutdown_minutes.saturating_mul(MS_PER_MINUTE) {
                log(&format!(
                    "agent-shim frontdoor supervisor: no sessions for {idle_shutdown_minutes} minute(s); closing the front door and exiting"
                ));
                ports.door_health.idle_shutdown();
                close_serving(&watchdog).await;
                if superseding_owner(
                    fs.as_ref(),
                    &state_file,
                    ports.own_pid,
                    &*ports.running_among,
                )
                .await
                .is_none()
                {
                    let _ = write_front_door_state(
                        fs.as_ref(),
                        &state_file,
                        &sticky_state(last_port, last_connect_port, last_direct_port),
                    );
                }
                return 0;
            }
        } else {
            idle_since = None;
        }

        pause_tick(&mut retire_rx, &mut handover_rx, false, &*ports.sleep).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::LiveSessionRegistry;
    use crate::state::{FileFingerprint, FrontDoorSession, RealDoorFs, write_front_door_session};
    use std::io;
    #[cfg(unix)]
    use std::os::fd::OwnedFd;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempHome {
        root: PathBuf,
        paths: LayoutPaths,
    }

    impl TempHome {
        fn new(tag: &str) -> Self {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "agent-shim-supervisor-test-{tag}-{}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let paths = LayoutPaths::build(&root.to_string_lossy());
            Self { root, paths }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[derive(Debug)]
    struct FakeListener {
        port: u16,
        closed: AtomicBool,
        drained: AtomicBool,
        log: Arc<Mutex<Vec<String>>>,
        label: String,
    }

    impl FakeListener {
        fn new(label: &str, port: u16, log: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
            Arc::new(Self {
                port,
                closed: AtomicBool::new(false),
                drained: AtomicBool::new(false),
                log,
                label: label.to_owned(),
            })
        }
    }

    impl FrontDoorListenerHandle for FakeListener {
        fn port(&self) -> u16 {
            self.port
        }

        #[cfg(unix)]
        fn clone_listening_fd(
            &self,
        ) -> Pin<Box<dyn Future<Output = io::Result<OwnedFd>> + Send + '_>> {
            Box::pin(async { Err(io::Error::new(io::ErrorKind::Unsupported, "fake listener")) })
        }

        fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            self.drained.store(true, Ordering::SeqCst);
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:drain", self.label));
            Box::pin(async {})
        }

        fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            self.closed.store(true, Ordering::SeqCst);
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:close", self.label));
            Box::pin(async {})
        }
    }

    struct BlockingDrainListener {
        port: u16,
        label: String,
        events: Arc<Mutex<Vec<String>>>,
        release: Arc<tokio::sync::Notify>,
    }

    impl FrontDoorListenerHandle for BlockingDrainListener {
        fn port(&self) -> u16 {
            self.port
        }
        #[cfg(unix)]
        fn clone_listening_fd(
            &self,
        ) -> Pin<Box<dyn Future<Output = io::Result<OwnedFd>> + Send + '_>> {
            Box::pin(async { Err(io::Error::new(io::ErrorKind::Unsupported, "fake listener")) })
        }
        fn drain(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("{}:drain_start", self.label));
                self.release.notified().await;
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("{}:drain_end", self.label));
            })
        }
        fn close(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    #[derive(Default)]
    struct TestClock {
        now_ms: AtomicU64,
    }

    struct FaultyFs {
        inner: RealDoorFs,
        fail_sessions_readdir: std::sync::atomic::AtomicUsize,
    }

    impl DoorFs for FaultyFs {
        fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
            self.inner.read_file_utf8(path)
        }
        fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
            self.inner.write_file_private(path, content)
        }
        fn write_file_exclusive(&self, path: &Path, content: &str) -> io::Result<bool> {
            self.inner.write_file_exclusive(path, content)
        }
        fn mkdirp(&self, dir: &Path) -> io::Result<()> {
            self.inner.mkdirp(dir)
        }
        fn mkdir_private(&self, dir: &Path) -> io::Result<()> {
            self.inner.mkdir_private(dir)
        }
        fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
            if dir.file_name().and_then(|n| n.to_str()) == Some("sessions")
                && self
                    .fail_sessions_readdir
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                    .is_ok()
            {
                return Err(io::Error::from_raw_os_error(libc_emfile_like()));
            }
            self.inner.readdir(dir)
        }
        fn remove_recursive(&self, path: &Path) -> io::Result<()> {
            self.inner.remove_recursive(path)
        }
        fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>> {
            self.inner.lstat_fingerprint(path)
        }
        fn is_dir(&self, path: &Path) -> bool {
            self.inner.is_dir(path)
        }
    }

    const fn libc_emfile_like() -> i32 {
        #[cfg(unix)]
        {
            24
        }
        #[cfg(not(unix))]
        {
            4
        }
    }

    #[derive(Default)]
    struct RecordingHealth(Mutex<Vec<String>>);
    impl DoorHealthSink for RecordingHealth {
        fn generation(&self, p: u16, c: u16, d: u16) {
            self.0
                .lock()
                .unwrap()
                .push(format!("generation:{p},{c},{d}"));
        }
        fn listener_failed(&self, listener: &str, message: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("listenerFailed:{listener}:{message}"));
        }
        fn binary_turnover(&self) {
            self.0.lock().unwrap().push("binaryTurnover".to_owned());
        }
        fn idle_shutdown(&self) {
            self.0.lock().unwrap().push("idleShutdown".to_owned());
        }
        fn superseded(&self, owner_pid: u32) {
            self.0
                .lock()
                .unwrap()
                .push(format!("superseded:{owner_pid}"));
        }
        fn drained(&self) {
            self.0.lock().unwrap().push("drained".to_owned());
        }
    }

    #[test]
    fn watched_install_entry_and_ps_parsers_match_ts() {
        assert_eq!(
            watched_install_entry(Path::new("/usr/local/bin/agent-shim"), |_| true),
            PathBuf::from("/usr/local/bin/agent-shim")
        );
        assert_eq!(
            watched_install_entry(Path::new("/usr/local/bin/claude"), |p| {
                p == Path::new("/usr/local/bin/agent-shim")
            }),
            PathBuf::from("/usr/local/bin/agent-shim")
        );
        assert_eq!(
            watched_install_entry(Path::new("/opt/app/dist/cli.mjs"), |_| false),
            PathBuf::from("/opt/app/dist/cli.mjs")
        );
        assert_eq!(
            watched_install_entry(Path::new("C:\\bin\\claude.exe"), |p| {
                p == Path::new("C:\\bin\\agent-shim.exe")
            }),
            PathBuf::from("C:\\bin\\agent-shim.exe")
        );

        let ps_out = "  42 node /a/b __frontdoor-supervisor\n  99 grep __frontdoor-supervisor-suffix\n  12 agent-shim __frontdoor-supervisor --home x\n";
        assert_eq!(parse_front_door_supervisor_pids(ps_out), vec![12, 42]);

        let live = front_door_liveness_from_ps(
            &PsRun {
                status: Some(0),
                stdout: "10 S+ agent-shim __frontdoor-supervisor\n11 Z agent-shim __frontdoor-supervisor\n12 S cat\n"
                    .to_owned(),
                stderr: String::new(),
                error: None,
            },
            &[10, 11, 12, 13],
        );
        assert_eq!(live.doors, BTreeSet::from([10]));
        assert!(live.unknown.is_empty());

        // macOS PID-too-large batch fallback
        let liveness = front_door_liveness_of(&[10, 99_999_999], |pids| {
            if pids.len() > 1 {
                PsRun {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "ps: process id too large: 99999999\n".to_owned(),
                    error: None,
                }
            } else if pids[0] == 10 {
                PsRun {
                    status: Some(0),
                    stdout: "10 S agent-shim __frontdoor-supervisor\n".to_owned(),
                    stderr: String::new(),
                    error: None,
                }
            } else {
                PsRun {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "ps: process id too large: 99999999\n".to_owned(),
                    error: None,
                }
            }
        });
        assert_eq!(liveness.doors, BTreeSet::from([10]));
        assert!(liveness.unknown.is_empty());
    }

    fn base_ports(
        home: &TempHome,
        fs: Arc<dyn DoorFs>,
        clock: Arc<TestClock>,
        logs: Arc<Mutex<Vec<String>>>,
        listener_events: Arc<Mutex<Vec<String>>>,
        health: Arc<RecordingHealth>,
    ) -> FrontDoorSupervisorPorts {
        let sessions_dir = PathBuf::from(&home.paths.frontdoor_sessions_dir);
        let registry = Arc::new(LiveSessionRegistry::new(Arc::clone(&fs), sessions_dir));
        let le_p = Arc::clone(&listener_events);
        let le_c = Arc::clone(&listener_events);
        let le_d = Arc::clone(&listener_events);
        FrontDoorSupervisorPorts {
            fs,
            paths: home.paths.clone(),
            registry,
            own_pid: 500,
            codex_home: home.root.join("codex").to_string_lossy().into_owned(),
            catalogue_generation: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_owned(),
            on_serving: Arc::new(|| {}),
            now: Arc::new(move || clock.now_ms.load(Ordering::Relaxed)),
            sleep: Arc::new(|_| Box::pin(tokio::task::yield_now())),
            is_running: Arc::new(|_| true),
            running_among: Arc::new(|pids| Box::pin(async move { pids.into_iter().collect() })),
            start_provider_listener: Arc::new(move |_| {
                let le = Arc::clone(&le_p);
                Box::pin(async move {
                    Ok(FakeListener::new("provider", 18001, le)
                        as Arc<dyn FrontDoorListenerHandle>)
                })
            }),
            start_connect_listener: Arc::new(move |_| {
                let le = Arc::clone(&le_c);
                Box::pin(async move {
                    Ok(FakeListener::new("connect", 18002, le) as Arc<dyn FrontDoorListenerHandle>)
                })
            }),
            start_direct_listener: Arc::new(move |_| {
                let le = Arc::clone(&le_d);
                Box::pin(async move {
                    Ok(FakeListener::new("direct", 18003, le) as Arc<dyn FrontDoorListenerHandle>)
                })
            }),
            close_rc_stream_hub: Arc::new(|| Box::pin(async {})),
            start_watchdog: None,
            retire: None,
            handover: None,
            predecessor: None,
            respawn_chain: None,
            stop_background_work: None,
            observe_launch_registry: Arc::new(|_, _| {}),
            door_health: health,
            stat_own_executable: Arc::new(|| {
                Some(OwnExecutableStat {
                    dev: 1,
                    ino: 100,
                    size: 1000,
                    mtime_ms: 10,
                })
            }),
            check_quota_expiry: Arc::new(|| {}),
            log: Arc::new(move |line| logs.lock().unwrap().push(line.to_owned())),
        }
    }

    #[tokio::test]
    async fn binary_turnover_skips_first_tick_and_retires_on_second() {
        let home = TempHome::new("turnover");
        let fs = Arc::new(RealDoorFs);
        let clock = Arc::new(TestClock {
            now_ms: AtomicU64::new(10_000),
        });
        let logs = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let health = Arc::new(RecordingHealth::default());
        let calls = Arc::new(AtomicU64::new(0));
        let mut ports = base_ports(
            &home,
            fs.clone(),
            Arc::clone(&clock),
            Arc::clone(&logs),
            Arc::clone(&events),
            Arc::clone(&health),
        );
        // Changed binary visible from start+1 onwards (1st call captures servingBinary).
        ports.stat_own_executable = Arc::new(move || {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            Some(OwnExecutableStat {
                dev: 1,
                ino: if n == 0 { 100 } else { 101 },
                size: 1000,
                mtime_ms: 10,
            })
        });
        let code =
            run_front_door_supervisor(10, ports, RunFrontDoorSupervisorOptions::default()).await;
        assert_eq!(code, 0);
        assert!(
            health
                .0
                .lock()
                .unwrap()
                .contains(&"binaryTurnover".to_owned())
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec!["direct:close", "connect:close", "provider:close"]
        );
        let state = read_front_door_state(
            fs.as_ref(),
            Path::new(&home.paths.frontdoor_state_file),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(state.supervisor_pid, None);
        assert_eq!(state.last_port, Some(18001));
        assert_eq!(state.last_connect_port, Some(18002));
        assert_eq!(state.last_direct_port, Some(18003));
    }

    #[tokio::test]
    async fn idle_shutdown_and_tick_fault_deduplication_work() {
        let home = TempHome::new("idle");
        let fs = Arc::new(FaultyFs {
            inner: RealDoorFs,
            fail_sessions_readdir: std::sync::atomic::AtomicUsize::new(2),
        });
        let clock = Arc::new(TestClock {
            now_ms: AtomicU64::new(1_000),
        });
        let logs = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let health = Arc::new(RecordingHealth::default());
        let mut ports = base_ports(
            &home,
            fs.clone(),
            Arc::clone(&clock),
            Arc::clone(&logs),
            events,
            Arc::clone(&health),
        );
        let clk = Arc::clone(&clock);
        ports.sleep = Arc::new(move |_| {
            clk.now_ms.fetch_add(40_000, Ordering::Relaxed);
            Box::pin(tokio::task::yield_now())
        });
        let code =
            run_front_door_supervisor(1, ports, RunFrontDoorSupervisorOptions::default()).await;
        assert_eq!(code, 0);
        assert!(
            health
                .0
                .lock()
                .unwrap()
                .contains(&"idleShutdown".to_owned())
        );
        let lines = logs.lock().unwrap();
        let failed_count = lines.iter().filter(|l| l.contains("tick failed:")).count();
        assert_eq!(
            failed_count, 1,
            "repeated EMFILE must be logged once: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("tick ticked again")),
            "recovery line must log: {lines:?}"
        );
    }

    #[tokio::test]
    async fn superseded_door_waits_for_own_sessions_ignoring_owners() {
        let home = TempHome::new("superseded");
        let fs = Arc::new(RealDoorFs);
        let clock = Arc::new(TestClock {
            now_ms: AtomicU64::new(50_000),
        });
        let logs = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let health = Arc::new(RecordingHealth::default());
        let sessions_dir = PathBuf::from(&home.paths.frontdoor_sessions_dir);

        // Pre-existing session owned by this door (pid 701), plus new session owned by successor (702).
        write_front_door_session(
            fs.as_ref(),
            &sessions_dir,
            &FrontDoorSession {
                pid: 701,
                started_at: 100,
                token: "t701".to_owned(),
                supervisor_pid: Some(500),
                session_id: Some("s1".to_owned()),
                identity: None,
                models: None,
                config_dir: None,
                claude_version: None,
            },
        )
        .unwrap();
        write_front_door_session(
            fs.as_ref(),
            &sessions_dir,
            &FrontDoorSession {
                pid: 702,
                started_at: 200,
                token: "t702".to_owned(),
                supervisor_pid: Some(600),
                session_id: Some("s2".to_owned()),
                identity: None,
                models: None,
                config_dir: None,
                claude_version: None,
            },
        )
        .unwrap();

        let state_file = PathBuf::from(&home.paths.frontdoor_state_file);
        let sessions_copy = sessions_dir.clone();
        let tick_n = Arc::new(AtomicU64::new(0));
        let mut ports = base_ports(&home, fs.clone(), clock, logs, events, Arc::clone(&health));
        ports.sleep = Arc::new(move |_| {
            let n = tick_n.fetch_add(1, Ordering::Relaxed);
            if n == 0 {
                // Supersede state.json to owner 600.
                let _ = write_front_door_state(
                    &RealDoorFs,
                    &state_file,
                    &FrontDoorState {
                        protocol: Some(FRONT_DOOR_PROTOCOL),
                        supervisor_pid: Some(600),
                        port: Some(18001),
                        ..FrontDoorState::default()
                    },
                );
            } else if n == 1 {
                // Own session 701 ends; successor's session 702 stays alive.
                let _ = RealDoorFs.remove_recursive(&sessions_copy.join("701.json"));
            }
            Box::pin(tokio::task::yield_now())
        });

        let code =
            run_front_door_supervisor(10, ports, RunFrontDoorSupervisorOptions::default()).await;
        assert_eq!(code, 0);
        let h = health.0.lock().unwrap();
        assert!(h.contains(&"superseded:600".to_owned()));
        assert!(h.contains(&"drained".to_owned()));
        // State file must still name successor owner 600.
        let final_state = read_front_door_state(
            &RealDoorFs,
            Path::new(&home.paths.frontdoor_state_file),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(final_state.supervisor_pid, Some(600));
    }

    #[tokio::test]
    async fn retire_signal_and_handover_drain_wait_for_in_flight_listeners() {
        let home = TempHome::new("retire");
        let fs = Arc::new(RealDoorFs);
        let clock = Arc::new(TestClock {
            now_ms: AtomicU64::new(1_000),
        });
        let logs = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let health = Arc::new(RecordingHealth::default());

        let (retire_tx, retire_rx) = watch::channel(false);
        let (handover_tx, handover_rx) = watch::channel(false);
        let drain_release = Arc::new(tokio::sync::Notify::new());

        let mut ports = base_ports(
            &home,
            fs.clone(),
            clock,
            logs,
            Arc::clone(&events),
            Arc::clone(&health),
        );
        ports.retire = Some(retire_rx);
        ports.handover = Some(HandoverHooks {
            requested: handover_rx,
            run: Arc::new(|sockets| {
                Box::pin(async move {
                    assert_eq!(sockets.provider.port(), 18001);
                    HandoverOutcome::Ok { successor_pid: 901 }
                })
            }),
        });
        let ev_d = Arc::clone(&events);
        let dr = Arc::clone(&drain_release);
        ports.start_direct_listener = Arc::new(move |_| {
            let ev = Arc::clone(&ev_d);
            let rel = Arc::clone(&dr);
            Box::pin(async move {
                Ok(Arc::new(BlockingDrainListener {
                    port: 18003,
                    label: "direct".to_owned(),
                    events: ev,
                    release: rel,
                }) as Arc<dyn FrontDoorListenerHandle>)
            })
        });

        let task = tokio::spawn(async move {
            run_front_door_supervisor(10, ports, RunFrontDoorSupervisorOptions::default()).await
        });

        tokio::task::yield_now().await;
        let _ = handover_tx.send(true);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        // Draining marker exists while drain waits for in-flight work.
        let draining_marker = PathBuf::from(&home.paths.frontdoor_draining_dir).join("500");
        assert!(draining_marker.exists());
        drain_release.notify_one();
        let exit = task.await.unwrap();
        assert_eq!(exit, 0);
        assert!(!draining_marker.exists());
        assert!(
            health
                .0
                .lock()
                .unwrap()
                .contains(&"superseded:901".to_owned())
        );
        drop(retire_tx);
    }
}
