//! Headroom daemon supervisor loop, PEP 440 specifier matching, escalating stop, allowlist verification/repair, log rotation, and idle shutdown.

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use agent_shim_core::doctor::{
    DaemonIdentity, daemon_identity, format_allowlist_file, hash_allowlist, pinned_git_commit,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::capture::redact_text;
use agent_shim_door::headroom_routing::{
    HeadroomSocketTarget, HeadroomSocketTrustPorts, headroom_socket_path, prepare_headroom_socket,
    prune_stale_headroom_sockets, verify_allowlist_file,
};
use agent_shim_door::keepers::{
    HeadroomStateFiles, HeadroomStateRecord, migrate_headroom_state, prune_dead_headroom_sessions,
    prune_stale_allowlist_temporaries, read_headroom_state, resolve_serving_headroom_state,
    sessions_for_supervisor, write_allowlist_file, write_headroom_state,
};
use agent_shim_door::state::{
    DoorFs, FrontDoorDirectRecord, direct_origin, front_door_origin,
    list_front_door_direct_records, prune_malformed_front_door_direct_files, read_front_door_state,
    remove_front_door_direct_record,
};
use agent_shim_door::supervisor::{FaultLog, FrontDoorLiveness};

use super::log_rotation::LogRotationLimits;
use super::settings::{HeadroomGlobalConfig, HeadroomSettings, hash_settings, settings_of};
use super::{HEADROOM_DEFAULT_IDLE_SHUTDOWN_MINUTES, HEADROOM_DEFAULT_SOURCE};

/// First retry delay after a failed daemon start.
pub const HEADROOM_BACKOFF_BASE_MS: u64 = 500;
/// Maximum retry delay between failed daemon start attempts.
pub const HEADROOM_BACKOFF_CAP_MS: u64 = 30_000;
/// Consecutive start failures before recording `lastError` and exiting.
pub const HEADROOM_START_RETRY_BUDGET: u32 = 5;
/// Deadline waiting for `/readyz` on a freshly spawned headroom daemon.
pub const HEADROOM_READY_TIMEOUT_MS: u64 = 15_000;
/// Number of trailing non-blank log lines kept on early exit.
pub const DAEMON_EXIT_LOG_LINES: usize = 6;
/// Character cap per line recorded from a crashed daemon's log tail.
pub const DAEMON_EXIT_LOG_LINE_CHARS: usize = 400;
/// Maximum tail bytes inspected when reporting an early exit.
pub const DAEMON_LOG_TAIL_BYTES: usize = 8192;
/// Live daemon log rotation threshold (64 MiB).
pub const HEADROOM_LOG_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Number of rotated log generations retained beside the live log.
pub const HEADROOM_LOG_KEPT_GENERATIONS: usize = 2;
/// Supervisor tick interval in milliseconds.
pub const HEADROOM_POLL_MS: u64 = 1_000;

const MS_PER_MINUTE: u64 = 60_000;
const STOP_POLL_MS: u64 = 100;
/// Grace period after `SIGTERM` before escalating to `SIGKILL`.
pub const TERM_GRACE_MS: u64 = 1_500;
/// Grace period after `SIGKILL` before declaring a process unkillable.
pub const KILL_GRACE_MS: u64 = 1_500;

/// Sentinel return code when a tick-bounded `run_supervisor` call hits `tick_limit` while still active.
pub const HEADROOM_SUPERVISOR_STILL_RUNNING: i32 = -1;

/// Boxed future used by async ports on [`SupervisorPorts`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Resolved configuration controlling supervisor install and daemon flags.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomSupervisorConfig {
    pub source: String,
    pub idle_shutdown_minutes: u64,
    pub settings: HeadroomSettings,
}

/// Resolves global config `headroom` block with defaults.
#[must_use]
pub fn resolve_supervisor_config(configured: &HeadroomGlobalConfig) -> HeadroomSupervisorConfig {
    HeadroomSupervisorConfig {
        source: configured
            .source
            .clone()
            .unwrap_or_else(|| HEADROOM_DEFAULT_SOURCE.to_owned()),
        idle_shutdown_minutes: configured
            .idle_shutdown_minutes
            .unwrap_or(HEADROOM_DEFAULT_IDLE_SHUTDOWN_MINUTES),
        settings: settings_of(configured),
    }
}

/// Signals delivered during [`stop_supervised_process`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopSignal {
    Term,
    Kill,
}

/// Outcome of [`stop_supervised_process`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopOutcome {
    ExitedOnTerm,
    Killed,
    StillRunning,
}

/// Process-control primitives injected into [`stop_supervised_process`].
pub struct StopProcessPrimitives<'a> {
    /// Sends `SIGTERM` or `SIGKILL`; returns `Err(())` if already gone.
    pub signal: &'a dyn Fn(u32, StopSignal) -> Result<(), ()>,
    /// Zombie-aware liveness check.
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub wait_ms: &'a dyn Fn(u64),
    pub now_ms: &'a dyn Fn() -> f64,
}

/// Stops a supervised child cleanly (`SIGTERM` -> wait `TERM_GRACE_MS` -> `SIGKILL` -> wait `KILL_GRACE_MS`).
#[must_use]
pub fn stop_supervised_process(pid: u32, primitives: &StopProcessPrimitives<'_>) -> StopOutcome {
    let _ = (primitives.signal)(pid, StopSignal::Term);
    if await_exit(pid, primitives, TERM_GRACE_MS) {
        return StopOutcome::ExitedOnTerm;
    }
    let _ = (primitives.signal)(pid, StopSignal::Kill);
    if await_exit(pid, primitives, KILL_GRACE_MS) {
        return StopOutcome::Killed;
    }
    StopOutcome::StillRunning
}

fn await_exit(pid: u32, primitives: &StopProcessPrimitives<'_>, budget_ms: u64) -> bool {
    let deadline = (primitives.now_ms)() + budget_ms as f64;
    while (primitives.is_running)(pid) {
        if (primitives.now_ms)() >= deadline {
            return false;
        }
        (primitives.wait_ms)(STOP_POLL_MS);
    }
    true
}

/// Computes the 1-based exponential backoff delay capped at [`HEADROOM_BACKOFF_CAP_MS`].
#[must_use]
pub fn backoff_for_attempt(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(30);
    HEADROOM_BACKOFF_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(HEADROOM_BACKOFF_CAP_MS)
}

fn find_earliest_specifier(source: &str) -> Option<(usize, &'static str)> {
    const OPS: [&str; 7] = ["==", ">=", "<=", "!=", "~=", ">", "<"];
    let mut best: Option<(usize, &'static str)> = None;
    for op in OPS {
        if let Some(idx) = source.find(op) {
            let replace = match best {
                None => true,
                Some((best_idx, best_op)) => {
                    idx < best_idx || (idx == best_idx && op.len() > best_op.len())
                }
            };
            if replace {
                best = Some((idx, op));
            }
        }
    }
    best
}

fn parse_version_parts(input: &str) -> Option<Vec<u64>> {
    let bytes = input.as_bytes();
    let mut start = None;
    for (idx, b) in bytes.iter().enumerate() {
        if b.is_ascii_digit() {
            start = Some(idx);
            break;
        }
    }
    let start = start?;
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    loop {
        if end + 1 < bytes.len() && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit() {
            end += 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
        } else {
            break;
        }
    }
    input[start..end]
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect()
}

fn compare_versions(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let len = a.len().max(b.len());
    for i in 0..len {
        let left = a.get(i).copied().unwrap_or(0);
        let right = b.get(i).copied().unwrap_or(0);
        match left.cmp(&right) {
            std::cmp::Ordering::Equal => {}
            ord => return ord,
        }
    }
    std::cmp::Ordering::Equal
}

/// Checks whether installed `headroom --version` satisfies a PEP 440 version specifier in `source`.
#[must_use]
pub fn version_satisfies(version: Option<&str>, source: &str) -> bool {
    let Some(version) = version else {
        return false;
    };
    let Some((idx, op)) = find_earliest_specifier(source) else {
        return true;
    };
    let Some(installed) = parse_version_parts(version) else {
        return true;
    };
    let Some(wanted) = parse_version_parts(&source[idx + op.len()..]) else {
        return true;
    };
    let cmp = compare_versions(&installed, &wanted);
    match op {
        "==" => cmp.is_eq(),
        "!=" => cmp.is_ne(),
        ">=" => cmp.is_ge(),
        "<=" => cmp.is_le(),
        ">" => cmp.is_gt(),
        "<" => cmp.is_lt(),
        "~=" => {
            let prefix_len = wanted.len().saturating_sub(1);
            compare_versions(
                &installed[..installed.len().min(prefix_len)],
                &wanted[..prefix_len],
            )
            .is_eq()
                && cmp.is_ge()
        }
        _ => true,
    }
}

/// Direct records whose owning door PID is running or could not be verified (`liveFrontDoorDirectRecords`).
#[must_use]
pub fn live_front_door_direct_records(
    records: &[FrontDoorDirectRecord],
    liveness: &FrontDoorLiveness,
) -> Vec<FrontDoorDirectRecord> {
    records
        .iter()
        .filter(|r| liveness.doors.contains(&r.pid) || liveness.unknown.contains_key(&r.pid))
        .cloned()
        .collect()
}

/// Removes direct records confirmed dead by `liveness`, leaving unknown PIDs untouched (`pruneDeadFrontDoorDirectRecords`).
pub fn prune_dead_front_door_direct_records(
    fs: &dyn DoorFs,
    records_dir: &Path,
    records: &[FrontDoorDirectRecord],
    liveness: &FrontDoorLiveness,
) {
    for record in records {
        if !liveness.doors.contains(&record.pid) && !liveness.unknown.contains_key(&record.pid) {
            remove_front_door_direct_record(fs, records_dir, record.pid);
        }
    }
}

/// Snapshot of allowlist inputs computed once per supervisor tick or status read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadroomAllowlistInputs {
    pub front_door_records: Vec<FrontDoorDirectRecord>,
    pub front_door_liveness: FrontDoorLiveness,
    pub front_door_origins: Vec<String>,
}

/// Recorded front door whose liveness could not be answered (`UndeterminedFrontDoor`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndeterminedFrontDoor {
    pub pid: u32,
    pub origin: String,
    pub reason: String,
}

/// Extracts undetermined front doors from [`HeadroomAllowlistInputs`].
#[must_use]
pub fn undetermined_front_doors(inputs: &HeadroomAllowlistInputs) -> Vec<UndeterminedFrontDoor> {
    inputs
        .front_door_records
        .iter()
        .filter_map(|record| {
            inputs
                .front_door_liveness
                .unknown
                .get(&record.pid)
                .map(|reason| UndeterminedFrontDoor {
                    pid: record.pid,
                    origin: direct_origin(record.direct_port),
                    reason: reason.clone(),
                })
        })
        .collect()
}

fn utf16_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// Computes current allowlist inputs from `frontdoor/state.json` and live direct records.
///
/// # Errors
///
/// Names the directory of direct records when it cannot be listed, since an allowlist made without it would cut off every door it left out.
pub fn current_headroom_allowlist_inputs(
    fs: &dyn DoorFs,
    paths: &LayoutPaths,
    front_door_liveness: &dyn Fn(&[u32]) -> FrontDoorLiveness,
) -> Result<HeadroomAllowlistInputs, String> {
    let named = front_door_origin(
        read_front_door_state(fs, Path::new(&paths.frontdoor_state_file), false)
            .ok()
            .flatten()
            .as_ref(),
    );
    let records_dir = &paths.frontdoor_direct_records_dir;
    let records = list_front_door_direct_records(fs, Path::new(records_dir))
        .map_err(|err| format!("could not list {records_dir}: {err}"))?;
    let pids: Vec<u32> = records.iter().map(|r| r.pid).collect();
    let liveness = front_door_liveness(&pids);
    let mut origins: BTreeSet<String> = named.into_iter().collect();
    for record in live_front_door_direct_records(&records, &liveness) {
        origins.insert(direct_origin(record.direct_port));
    }
    let mut front_door_origins: Vec<String> = origins.into_iter().collect();
    front_door_origins.sort_by(|l, r| utf16_cmp(l, r));
    Ok(HeadroomAllowlistInputs {
        front_door_records: records,
        front_door_liveness: liveness,
        front_door_origins,
    })
}

/// Returns the serving door direct origin required by a provider launch through headroom (`launchRequiredUpstreams`).
#[must_use]
pub fn launch_required_upstreams(fs: &dyn DoorFs, paths: &LayoutPaths) -> Vec<String> {
    front_door_origin(
        read_front_door_state(fs, Path::new(&paths.frontdoor_state_file), false)
            .ok()
            .flatten()
            .as_ref(),
    )
    .into_iter()
    .collect()
}

/// Outcome of `uv tool install`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallResult {
    pub ok: bool,
    pub error: Option<String>,
}

/// Result of one [`run_supervisor`] tick-level stop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunSupervisorOptions {
    pub tick_limit: Option<usize>,
}

/// Process-table callback classifying front-door supervisor PIDs.
pub type FrontDoorLivenessFn = Arc<dyn Fn(&[u32]) -> FrontDoorLiveness + Send + Sync>;

/// Spawns `headroom proxy` on `socket_path` reading `allowlist_file` with `settings`, returning its PID.
pub type SpawnHeadroomFn =
    Arc<dyn Fn(&str, &str, &HeadroomSettings) -> Result<u32, String> + Send + Sync>;

/// Side-effect ports injected into [`run_supervisor`].
pub struct SupervisorPorts {
    pub fs: Arc<dyn DoorFs>,
    pub paths: LayoutPaths,
    pub own_pid: u32,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub sleep_ms: Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>,
    pub is_running: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    pub front_door_liveness: FrontDoorLivenessFn,
    pub daemon_log_size: Arc<dyn Fn() -> Result<u64, String> + Send + Sync>,
    pub read_daemon_log_tail: Arc<dyn Fn(u64, usize) -> Result<String, String> + Send + Sync>,
    pub rotate_daemon_log: Arc<dyn Fn(LogRotationLimits) -> Result<bool, String> + Send + Sync>,
    pub daemon_command_line: Arc<dyn Fn(u32) -> Option<String> + Send + Sync>,
    pub socket_trust: Arc<dyn HeadroomSocketTrustPorts>,
    pub spawn_headroom: SpawnHeadroomFn,
    pub read_config: Arc<dyn Fn() -> Result<HeadroomSupervisorConfig, String> + Send + Sync>,
    pub stop_process: Arc<dyn Fn(u32) + Send + Sync>,
    pub ready: Arc<dyn Fn(String) -> BoxFuture<'static, bool> + Send + Sync>,
    pub install: Arc<dyn Fn(&str) -> InstallResult + Send + Sync>,
    pub headroom_version: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub installed_commit: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl fmt::Debug for SupervisorPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupervisorPorts")
            .field("own_pid", &self.own_pid)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadyOutcome {
    Ready,
    Exited,
    TimedOut,
}

async fn wait_until_ready(ports: &SupervisorPorts, socket_path: &str, pid: u32) -> ReadyOutcome {
    let deadline = (ports.now_ms)() + HEADROOM_READY_TIMEOUT_MS as f64;
    loop {
        if (ports.ready)(socket_path.to_owned()).await {
            return ReadyOutcome::Ready;
        }
        if !(ports.is_running)(pid) {
            return ReadyOutcome::Exited;
        }
        if (ports.now_ms)() >= deadline {
            return ReadyOutcome::TimedOut;
        }
        (ports.sleep_ms)(HEADROOM_POLL_MS).await;
    }
}

fn last_lines(output: &str) -> String {
    let redacted = redact_text(output);
    let mut kept = Vec::new();
    for raw in redacted.split('\n') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line = if trimmed.chars().count() > DAEMON_EXIT_LOG_LINE_CHARS {
            let truncated: String = trimmed.chars().take(DAEMON_EXIT_LOG_LINE_CHARS).collect();
            format!("{truncated}...")
        } else {
            trimmed.to_owned()
        };
        kept.push(line);
    }
    if kept.is_empty() {
        return "(the daemon wrote nothing)".to_owned();
    }
    let start = kept.len().saturating_sub(DAEMON_EXIT_LOG_LINES);
    kept[start..].join(" | ")
}

fn quiet_log_call(log: &Arc<dyn Fn(&str) + Send + Sync>, line: &str) {
    // Log writes are best-effort; callers never fail over a log write.
    log(line);
}

fn sync_allowlist_file(
    fs: &dyn DoorFs,
    allowlist_file: &Path,
    allowlist: &[String],
    log: &Arc<dyn Fn(&str) + Send + Sync>,
) -> Option<String> {
    let formatted = format_allowlist_file(allowlist);
    let current = match fs.read_file_utf8(allowlist_file) {
        Ok(c) => c,
        Err(err) => {
            return Some(format!(
                "could not write the headroom allowlist file {}: {err}",
                allowlist_file.display()
            ));
        }
    };
    if current.as_deref() != Some(formatted.as_str()) {
        if let Err(err) = write_allowlist_file(fs, allowlist_file, allowlist) {
            return Some(format!(
                "could not write the headroom allowlist file {}: {err}",
                allowlist_file.display()
            ));
        }
        quiet_log_call(
            log,
            &format!(
                "agent-shim headroom supervisor: wrote allowlist [{}] to {}",
                allowlist.join(", "),
                allowlist_file.display()
            ),
        );
    }
    None
}

fn allowlist_file_refusal(
    fs: &dyn DoorFs,
    paths: &LayoutPaths,
    trust: &dyn HeadroomSocketTrustPorts,
    allowlist: &[String],
    log: &Arc<dyn Fn(&str) + Send + Sync>,
) -> Option<String> {
    let allowlist_file = Path::new(&paths.headroom_allowlist_file);
    let problem = verify_allowlist_file(allowlist_file, trust)?;
    if !problem.repairable {
        return Some(format!(
            "headroom would refuse its allowlist file, and agent-shim cannot repair it: {}",
            problem.message
        ));
    }
    quiet_log_call(
        log,
        &format!(
            "agent-shim headroom supervisor: repairing the allowlist file: {}",
            problem.message
        ),
    );
    if let Err(err) = fs
        .mkdir_private(Path::new(&paths.headroom_dir))
        .and_then(|()| {
            if let Some(parent) = allowlist_file.parent() {
                fs.mkdir_private(parent)?;
            }
            write_allowlist_file(fs, allowlist_file, allowlist)
        })
    {
        return Some(format!(
            "could not write the headroom allowlist file {}: {err}",
            allowlist_file.display()
        ));
    }
    verify_allowlist_file(allowlist_file, trust).map(|remaining| {
        format!(
            "the allowlist file breaks agent-shim's rules for it, and rewriting it did not repair it: {}",
            remaining.message
        )
    })
}

/// Runs the headroom supervisor loop until idle shutdown, fatal error, ownership handover exit,
/// or `options.tick_limit`.
pub async fn run_supervisor(
    initial_config: HeadroomSupervisorConfig,
    ports: SupervisorPorts,
    options: RunSupervisorOptions,
) -> i32 {
    let fs = Arc::clone(&ports.fs);
    let paths = &ports.paths;
    let state_file = Path::new(&paths.headroom_state_file);
    let legacy_state_file = Path::new(&paths.headroom_legacy_state_file);
    let state_files = HeadroomStateFiles {
        state_file: state_file.to_path_buf(),
        legacy_state_file: legacy_state_file.to_path_buf(),
    };
    let allowlist_file = Path::new(&paths.headroom_allowlist_file);
    let sessions_dir = Path::new(&paths.headroom_sessions_dir);
    let lock_file = Path::new(&paths.headroom_lock_file);
    let direct_records_dir = Path::new(&paths.frontdoor_direct_records_dir);

    let mut config = initial_config;

    let _ = migrate_headroom_state(fs.as_ref(), &state_files, ports.is_running.as_ref());
    let previous_state =
        resolve_serving_headroom_state(fs.as_ref(), &state_files, ports.is_running.as_ref())
            .map(|s| s.state);
    if let Some(sup_pid) = previous_state.as_ref().and_then(|s| s.supervisor_pid)
        && sup_pid != ports.own_pid
        && (ports.is_running)(sup_pid)
    {
        quiet_log_call(
            &ports.log,
            &format!(
                "agent-shim headroom supervisor {}: supervisor {sup_pid} already owns the daemon; exiting",
                ports.own_pid
            ),
        );
        return 0;
    }

    let mut installed_source = previous_state
        .as_ref()
        .and_then(|s| s.installed_source.clone());

    let owns_state = || -> bool {
        let owner = read_headroom_state(fs.as_ref(), state_file).and_then(|s| s.supervisor_pid);
        owner.is_none_or(|pid| pid == ports.own_pid || !(ports.is_running)(pid))
    };

    // Whether this supervisor owns the state file, once the state is written to it.
    let record_state = |state: &HeadroomStateRecord| -> Result<bool, String> {
        if !owns_state() {
            return Ok(false);
        }
        write_headroom_state(fs.as_ref(), state_file, state).map_err(|err| {
            format!(
                "could not record the headroom supervisor's state in {}: {err}",
                paths.headroom_state_file
            )
        })?;
        Ok(true)
    };
    let write_own_state = |state: &HeadroomStateRecord| -> bool {
        record_state(state).unwrap_or_else(|err| {
            quiet_log_call(
                &ports.log,
                &format!("agent-shim headroom supervisor: {err}"),
            );
            true
        })
    };

    let fail = |message: &str| -> i32 {
        if write_own_state(&HeadroomStateRecord {
            last_error: Some(message.to_owned()),
            ..HeadroomStateRecord::default()
        }) {
            let _ = fs.remove_recursive(lock_file);
        }
        quiet_log_call(
            &ports.log,
            &format!("agent-shim headroom supervisor: {message}"),
        );
        1
    };

    let socket_path = match prepare_headroom_socket(
        fs.as_ref(),
        ports.socket_trust.as_ref(),
        paths,
        ports.own_pid,
    ) {
        HeadroomSocketTarget::Refused(reason) => return fail(&reason),
        HeadroomSocketTarget::SocketPath(s) => s,
    };

    prune_stale_headroom_sockets(
        fs.as_ref(),
        paths,
        Path::new(&socket_path),
        ports.is_running.as_ref(),
    );
    prune_stale_allowlist_temporaries(fs.as_ref(), allowlist_file, ports.is_running.as_ref());

    let ensure_installed =
        |installed_source: &mut Option<String>, cfg: &HeadroomSupervisorConfig| -> Option<String> {
            let version = (ports.headroom_version)();
            let version_ok = version
                .as_deref()
                .is_some_and(|v| version_satisfies(Some(v), &cfg.source));
            let pinned = pinned_git_commit(&cfg.source);
            let commit_ok =
                pinned.is_none_or(|p| (ports.installed_commit)().as_deref() == Some(p.as_str()));
            if version_ok
                && commit_ok
                && installed_source
                    .as_deref()
                    .is_none_or(|src| src == cfg.source)
            {
                *installed_source = Some(cfg.source.clone());
                return None;
            }
            quiet_log_call(
                &ports.log,
                &format!(
                    "agent-shim headroom supervisor: installing headroom from {}",
                    cfg.source
                ),
            );
            write_own_state(&HeadroomStateRecord {
                supervisor_pid: Some(ports.own_pid),
                installed_source: installed_source.clone(),
                installing: Some(cfg.source.clone()),
                ..HeadroomStateRecord::default()
            });
            let result = (ports.install)(&cfg.source);
            if !result.ok {
                let reason = result.error.unwrap_or_else(|| "install failed".to_owned());
                return Some(format!(
                    "could not install headroom from {}: {reason}",
                    cfg.source
                ));
            }
            *installed_source = Some(cfg.source.clone());
            None
        };

    if let Some(err) = ensure_installed(&mut installed_source, &config) {
        return fail(&err);
    }
    let version = (ports.headroom_version)().unwrap_or_else(|| "unknown".to_owned());

    write_own_state(&HeadroomStateRecord {
        supervisor_pid: Some(ports.own_pid),
        version: Some(version.clone()),
        installed_source: installed_source.clone(),
        ..HeadroomStateRecord::default()
    });

    let initial_inputs = match current_headroom_allowlist_inputs(
        fs.as_ref(),
        paths,
        ports.front_door_liveness.as_ref(),
    ) {
        Ok(inputs) => inputs,
        Err(err) => return fail(&err),
    };
    quiet_log_call(
        &ports.log,
        &format!(
            "agent-shim headroom supervisor {}: managing headroom on allowlist [{}]",
            ports.own_pid,
            initial_inputs.front_door_origins.join(", ")
        ),
    );

    if let Some(ref prev) = previous_state
        && let Some(orphan_pid) = prev.headroom_pid
    {
        let orphan_socket = prev.socket_path.clone().or_else(|| {
            prev.supervisor_pid.map(|sup| {
                headroom_socket_path(paths, sup)
                    .to_string_lossy()
                    .into_owned()
            })
        });
        if let Some(sock) = orphan_socket
            && (ports.is_running)(orphan_pid)
        {
            let cmd = (ports.daemon_command_line)(orphan_pid);
            match daemon_identity(cmd.as_deref(), &sock) {
                DaemonIdentity::NotHeadroom | DaemonIdentity::Unreadable => {
                    let reason = if cmd.is_none() {
                        "cannot be identified"
                    } else {
                        "is no longer a headroom proxy on that generation's socket"
                    };
                    quiet_log_call(
                        &ports.log,
                        &format!(
                            "agent-shim headroom supervisor: leaving pid {orphan_pid} alone: the state records it as the previous daemon, but it {reason}"
                        ),
                    );
                }
                DaemonIdentity::ThisRelease | DaemonIdentity::EarlierRelease => {
                    quiet_log_call(
                        &ports.log,
                        &format!(
                            "agent-shim headroom supervisor: stopping daemon pid {orphan_pid} left behind by the previous supervisor"
                        ),
                    );
                    (ports.stop_process)(orphan_pid);
                }
            }
        }
    }

    let mut headroom_pid: Option<u32> = None;
    let mut running_hash: Option<String> = None;
    let mut running_settings_hash: Option<String> = None;
    let mut consecutive_failures: u32 = 0;
    let mut last_exit_output: Option<String> = None;
    let mut idle_since: Option<f64> = None;
    let mut superseded = false;
    let mut ticks: usize = 0;

    let mut tick_faults = FaultLog::new(
        "agent-shim headroom supervisor tick",
        Arc::clone(&ports.log),
    );

    loop {
        if options.tick_limit.is_some_and(|limit| ticks >= limit) {
            return HEADROOM_SUPERVISOR_STILL_RUNNING;
        }
        ticks += 1;

        let tick_res: Result<(HeadroomAllowlistInputs, bool), String> = (|| {
            if (ports.rotate_daemon_log)(LogRotationLimits {
                max_bytes: HEADROOM_LOG_MAX_BYTES,
                kept_generations: HEADROOM_LOG_KEPT_GENERATIONS,
            })? {
                quiet_log_call(
                    &ports.log,
                    &format!(
                        "agent-shim headroom supervisor: rotated the daemon log past {HEADROOM_LOG_MAX_BYTES} bytes, keeping {HEADROOM_LOG_KEPT_GENERATIONS} earlier file(s)"
                    ),
                );
            }
            config = (ports.read_config)()?;
            let current = current_headroom_allowlist_inputs(
                fs.as_ref(),
                paths,
                ports.front_door_liveness.as_ref(),
            )?;
            prune_dead_front_door_direct_records(
                fs.as_ref(),
                direct_records_dir,
                &current.front_door_records,
                &current.front_door_liveness,
            );
            prune_malformed_front_door_direct_files(
                fs.as_ref(),
                direct_records_dir,
                ports.is_running.as_ref(),
            );
            let unlisted = |err: std::io::Error| {
                format!("could not list {}: {err}", paths.headroom_sessions_dir)
            };
            prune_dead_headroom_sessions(fs.as_ref(), sessions_dir, ports.is_running.as_ref())
                .map_err(unlisted)?;
            let sessions = sessions_for_supervisor(fs.as_ref(), sessions_dir, ports.own_pid)
                .map_err(unlisted)?;
            Ok((current, !sessions.is_empty()))
        })();

        let (inputs, in_use) = match tick_res {
            Ok(current) => {
                tick_faults.succeeded();
                current
            }
            Err(err) => {
                tick_faults.failed(&err);
                (ports.sleep_ms)(HEADROOM_POLL_MS).await;
                continue;
            }
        };

        let settings_hash = hash_settings(&config.settings);
        let allowlist = &inputs.front_door_origins;
        let allowlist_hash = hash_allowlist(allowlist);

        let owns_now = owns_state();
        if !owns_now && !superseded {
            quiet_log_call(
                &ports.log,
                "agent-shim headroom supervisor: another supervisor now owns the state file; serving this daemon's own sessions until they end",
            );
        }
        superseded = !owns_now;

        if owns_now
            && let Some(failure) =
                sync_allowlist_file(fs.as_ref(), allowlist_file, allowlist, &ports.log).or_else(
                    || {
                        allowlist_file_refusal(
                            fs.as_ref(),
                            paths,
                            ports.socket_trust.as_ref(),
                            allowlist,
                            &ports.log,
                        )
                    },
                )
        {
            if let Some(pid) = headroom_pid
                && (ports.is_running)(pid)
            {
                (ports.stop_process)(pid);
            }
            return fail(&failure);
        }

        let crashed = headroom_pid.is_some_and(|pid| !(ports.is_running)(pid));
        if headroom_pid.is_none() || crashed {
            if let Some(dead_pid) = headroom_pid.take()
                && crashed
            {
                quiet_log_call(
                    &ports.log,
                    &format!("agent-shim headroom supervisor: headroom pid {dead_pid} died"),
                );
                running_hash = None;
                running_settings_hash = None;
                write_own_state(&HeadroomStateRecord {
                    supervisor_pid: Some(ports.own_pid),
                    version: Some(version.clone()),
                    installed_source: installed_source.clone(),
                    ..HeadroomStateRecord::default()
                });
            }

            if consecutive_failures >= HEADROOM_START_RETRY_BUDGET {
                let tail = last_exit_output.as_deref().map_or_else(String::new, |out| {
                    format!(
                        "; the last attempt exited before it was ready, and its log ends: {out}"
                    )
                });
                return fail(&format!(
                    "headroom failed to become ready {consecutive_failures} times in a row; giving up{tail}"
                ));
            }

            if installed_source.as_deref() != Some(config.source.as_str())
                && let Some(err) = ensure_installed(&mut installed_source, &config)
            {
                return fail(&err);
            }

            let log_offset = (ports.daemon_log_size)().unwrap_or(0);
            let pid = match (ports.spawn_headroom)(
                &socket_path,
                &paths.headroom_allowlist_file,
                &config.settings,
            ) {
                Ok(pid) => pid,
                Err(err) => return fail(&err),
            };
            write_own_state(&HeadroomStateRecord {
                supervisor_pid: Some(ports.own_pid),
                headroom_pid: Some(pid),
                version: Some(version.clone()),
                installed_source: installed_source.clone(),
                ..HeadroomStateRecord::default()
            });

            match wait_until_ready(&ports, &socket_path, pid).await {
                ReadyOutcome::Ready => {
                    consecutive_failures = 0;
                    last_exit_output = None;
                    headroom_pid = Some(pid);
                    running_hash = Some(allowlist_hash);
                    running_settings_hash = Some(settings_hash);
                    let recorded = record_state(&HeadroomStateRecord {
                        supervisor_pid: Some(ports.own_pid),
                        headroom_pid: Some(pid),
                        socket_path: Some(socket_path.clone()),
                        version: Some(version.clone()),
                        allowlist_hash: running_hash.clone(),
                        settings_hash: running_settings_hash.clone(),
                        installed_source: installed_source.clone(),
                        ..HeadroomStateRecord::default()
                    });
                    match recorded {
                        Ok(true) => {
                            let _ = fs.remove_recursive(lock_file);
                        }
                        Ok(false) => {}
                        Err(err) => {
                            // No launch can find a daemon whose socket is not recorded.
                            (ports.stop_process)(pid);
                            return fail(&err);
                        }
                    }
                    idle_since = None;
                    quiet_log_call(
                        &ports.log,
                        &format!(
                            "agent-shim headroom supervisor: headroom pid {pid} ready on unix socket {socket_path}"
                        ),
                    );
                }
                ReadyOutcome::Exited => {
                    consecutive_failures += 1;
                    let raw_tail = (ports.read_daemon_log_tail)(log_offset, DAEMON_LOG_TAIL_BYTES)
                        .unwrap_or_default();
                    last_exit_output = Some(last_lines(&raw_tail));
                    quiet_log_call(
                        &ports.log,
                        &format!(
                            "agent-shim headroom supervisor: headroom exited before it was ready on unix socket {socket_path} (attempt {consecutive_failures} of {HEADROOM_START_RETRY_BUDGET})"
                        ),
                    );
                    (ports.sleep_ms)(backoff_for_attempt(consecutive_failures)).await;
                    continue;
                }
                ReadyOutcome::TimedOut => {
                    consecutive_failures += 1;
                    last_exit_output = None;
                    (ports.stop_process)(pid);
                    quiet_log_call(
                        &ports.log,
                        &format!(
                            "agent-shim headroom supervisor: headroom did not become ready on unix socket {socket_path} (attempt {consecutive_failures} of {HEADROOM_START_RETRY_BUDGET})"
                        ),
                    );
                    (ports.sleep_ms)(backoff_for_attempt(consecutive_failures)).await;
                    continue;
                }
            }
        } else if let Some(pid) = headroom_pid {
            if running_hash.as_deref() != Some(allowlist_hash.as_str()) {
                running_hash = Some(allowlist_hash);
                write_own_state(&HeadroomStateRecord {
                    supervisor_pid: Some(ports.own_pid),
                    headroom_pid: Some(pid),
                    socket_path: Some(socket_path.clone()),
                    version: Some(version.clone()),
                    allowlist_hash: running_hash.clone(),
                    settings_hash: running_settings_hash.clone(),
                    installed_source: installed_source.clone(),
                    ..HeadroomStateRecord::default()
                });
                quiet_log_call(
                    &ports.log,
                    &format!(
                        "agent-shim headroom supervisor: headroom pid {pid} now serves allowlist [{}]",
                        allowlist.join(", ")
                    ),
                );
            }

            let config_drifted = running_settings_hash.as_deref() != Some(settings_hash.as_str())
                || installed_source.as_deref() != Some(config.source.as_str());
            if config_drifted && !in_use {
                quiet_log_call(
                    &ports.log,
                    "agent-shim headroom supervisor: configuration drifted and no sessions are live; restarting headroom",
                );
                (ports.stop_process)(pid);
                headroom_pid = None;
                running_hash = None;
                running_settings_hash = None;
                continue;
            }

            if !in_use {
                let start = *idle_since.get_or_insert_with(|| (ports.now_ms)());
                let idle_ms = (ports.now_ms)() - start;
                if idle_ms >= (config.idle_shutdown_minutes * MS_PER_MINUTE) as f64 {
                    quiet_log_call(
                        &ports.log,
                        &format!(
                            "agent-shim headroom supervisor: no sessions for {} minute(s); stopping headroom and exiting",
                            config.idle_shutdown_minutes
                        ),
                    );
                    (ports.stop_process)(pid);
                    write_own_state(&HeadroomStateRecord {
                        version: Some(version.clone()),
                        ..HeadroomStateRecord::default()
                    });
                    return 0;
                }
            } else {
                idle_since = None;
            }
        }

        (ports.sleep_ms)(HEADROOM_POLL_MS).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::settings::{HeadroomCcr, HeadroomMode};
    use super::super::supervisor::HeadroomSupervisorConfig;
    use super::*;
    use agent_shim_door::headroom_routing::{SocketKind, SocketPathStat};
    use agent_shim_door::keepers::{HeadroomSessionRecord, write_headroom_session};
    use agent_shim_door::state::{
        FileFingerprint, FrontDoorState, write_front_door_direct_record, write_front_door_state,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::path::PathBuf;
    use std::sync::Mutex;

    const OWN_PID: u32 = 4242;
    const SESSION_PID: u32 = 321;
    const OTHER_SUPERVISOR_PID: u32 = 5151;
    const OTHER_DAEMON_PID: u32 = 5152;
    const DOOR_DIRECT_PORT: u16 = 50123;
    const MOVED_DOOR_DIRECT_PORT: u16 = 50999;

    #[derive(Default)]
    struct TestDoorFs {
        files: Mutex<BTreeMap<String, String>>,
        modes: Mutex<BTreeMap<String, u32>>,
        symlinks: Mutex<BTreeMap<String, String>>,
        dirs: Mutex<BTreeSet<String>>,
    }

    impl TestDoorFs {
        fn record_dir(&self, dir: &Path) {
            let mut cur = PathBuf::new();
            for comp in dir.components() {
                cur.push(comp);
                self.dirs
                    .lock()
                    .expect("lock")
                    .insert(cur.to_string_lossy().into_owned());
            }
        }
    }

    impl DoorFs for TestDoorFs {
        fn read_file_utf8(&self, path: &Path) -> io::Result<Option<String>> {
            let key = path.to_string_lossy().into_owned();
            if self.dirs.lock().expect("lock").contains(&key) {
                return Err(io::Error::new(io::ErrorKind::IsADirectory, "EISDIR"));
            }
            Ok(self.files.lock().expect("lock").get(&key).cloned())
        }

        fn write_file_private(&self, path: &Path, content: &str) -> io::Result<()> {
            let key = path.to_string_lossy().into_owned();
            if self.dirs.lock().expect("lock").contains(&key) {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "EISDIR: occupied by dir",
                ));
            }
            self.symlinks.lock().expect("lock").remove(&key);
            self.files
                .lock()
                .expect("lock")
                .insert(key.clone(), content.to_owned());
            self.modes.lock().expect("lock").insert(key, 0o600);
            Ok(())
        }

        fn write_file_exclusive(&self, path: &Path, content: &str) -> io::Result<bool> {
            let key = path.to_string_lossy().into_owned();
            let mut files = self.files.lock().expect("lock");
            if files.contains_key(&key) {
                return Ok(false);
            }
            files.insert(key, content.to_owned());
            Ok(true)
        }

        fn mkdirp(&self, dir: &Path) -> io::Result<()> {
            self.record_dir(dir);
            Ok(())
        }

        fn mkdir_private(&self, dir: &Path) -> io::Result<()> {
            self.record_dir(dir);
            self.modes
                .lock()
                .expect("lock")
                .insert(dir.to_string_lossy().into_owned(), 0o700);
            Ok(())
        }

        fn readdir(&self, dir: &Path) -> io::Result<Vec<String>> {
            let prefix = format!("{}/", dir.to_string_lossy().trim_end_matches('/'));
            let files = self.files.lock().expect("lock");
            let symlinks = self.symlinks.lock().expect("lock");
            let dirs = self.dirs.lock().expect("lock");
            let mut out = BTreeSet::new();
            for key in files.keys().chain(symlinks.keys()).chain(dirs.iter()) {
                if let Some(rest) = key.strip_prefix(&prefix)
                    && let Some(first) = rest.split('/').next()
                    && !first.is_empty()
                {
                    out.insert(first.to_owned());
                }
            }
            Ok(out.into_iter().collect())
        }

        fn remove_recursive(&self, path: &Path) -> io::Result<()> {
            let target = path.to_string_lossy().into_owned();
            let prefix = format!("{target}/");
            self.files
                .lock()
                .expect("lock")
                .retain(|k, _| k != &target && !k.starts_with(&prefix));
            self.symlinks
                .lock()
                .expect("lock")
                .retain(|k, _| k != &target && !k.starts_with(&prefix));
            self.dirs
                .lock()
                .expect("lock")
                .retain(|k| k != &target && !k.starts_with(&prefix));
            Ok(())
        }

        fn lstat_fingerprint(&self, path: &Path) -> io::Result<Option<FileFingerprint>> {
            let key = path.to_string_lossy().into_owned();
            Ok(self
                .files
                .lock()
                .expect("lock")
                .get(&key)
                .map(|c| FileFingerprint {
                    mtime_ms: 1,
                    size_bytes: c.len() as u64,
                }))
        }

        fn is_dir(&self, path: &Path) -> bool {
            self.dirs
                .lock()
                .expect("lock")
                .contains(&path.to_string_lossy().into_owned())
        }
    }

    struct FakeTrust {
        fs: Arc<TestDoorFs>,
        overrides: Arc<Mutex<BTreeMap<String, SocketPathStat>>>,
    }

    impl HeadroomSocketTrustPorts for FakeTrust {
        fn platform(&self) -> &str {
            "linux"
        }

        fn current_uid(&self) -> u32 {
            1000
        }

        fn lstat(&self, target: &Path) -> Option<SocketPathStat> {
            let key = target.to_string_lossy().into_owned();
            if let Some(ov) = self.overrides.lock().expect("lock").get(&key) {
                return Some(*ov);
            }
            if self.fs.symlinks.lock().expect("lock").contains_key(&key) {
                return Some(SocketPathStat {
                    kind: SocketKind::Symlink,
                    uid: 1000,
                    mode: 0o777,
                });
            }
            if self.fs.files.lock().expect("lock").contains_key(&key) {
                let mode = *self
                    .fs
                    .modes
                    .lock()
                    .expect("lock")
                    .get(&key)
                    .unwrap_or(&0o600);
                return Some(SocketPathStat {
                    kind: SocketKind::File,
                    uid: 1000,
                    mode,
                });
            }
            if self.fs.dirs.lock().expect("lock").contains(&key)
                || key == "/"
                || key.starts_with("/home")
            {
                let uid = if key == "/" { 0 } else { 1000 };
                let mode = *self
                    .fs
                    .modes
                    .lock()
                    .expect("lock")
                    .get(&key)
                    .unwrap_or(&0o700);
                return Some(SocketPathStat {
                    kind: SocketKind::Dir,
                    uid,
                    mode,
                });
            }
            None
        }

        fn readlink(&self, target: &Path) -> Option<PathBuf> {
            self.fs
                .symlinks
                .lock()
                .expect("lock")
                .get(&target.to_string_lossy().into_owned())
                .map(PathBuf::from)
        }
    }

    type OnSleepHook = Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>;

    struct SpawnRecord {
        #[expect(dead_code)]
        pid: u32,
        #[expect(dead_code)]
        allowlist_file: String,
        allowlist: Vec<String>,
        #[expect(dead_code)]
        settings: HeadroomSettings,
    }

    struct SupWorld {
        paths: LayoutPaths,
        fs: Arc<TestDoorFs>,
        trust_overrides: Arc<Mutex<BTreeMap<String, SocketPathStat>>>,
        clock: Arc<Mutex<f64>>,
        next_pid: Arc<Mutex<u32>>,
        alive: Arc<Mutex<BTreeSet<u32>>>,
        zombies: Arc<Mutex<BTreeSet<u32>>>,
        doors: Arc<Mutex<BTreeSet<u32>>>,
        cmd_lines: Arc<Mutex<BTreeMap<u32, String>>>,
        ready_sockets: Arc<Mutex<BTreeSet<String>>>,
        auto_ready: Arc<Mutex<bool>>,
        version: Arc<Mutex<Option<String>>>,
        install_ok: Arc<Mutex<bool>>,
        installed_commit: Arc<Mutex<Option<String>>>,
        config: Arc<Mutex<HeadroomSupervisorConfig>>,
        spawns: Arc<Mutex<Vec<SpawnRecord>>>,
        stops: Arc<Mutex<Vec<u32>>>,
        installs: Arc<Mutex<Vec<String>>>,
        logs: Arc<Mutex<Vec<String>>>,
        sleeps: Arc<Mutex<Vec<u64>>>,
        on_sleep: OnSleepHook,
    }

    impl SupWorld {
        fn new() -> Self {
            let paths = LayoutPaths::build("/home/testuser/.agent-shim");
            let fs = Arc::new(TestDoorFs::default());
            fs.mkdirp(Path::new(&paths.headroom_dir)).unwrap();
            Self {
                paths,
                fs,
                trust_overrides: Arc::new(Mutex::new(BTreeMap::new())),
                clock: Arc::new(Mutex::new(0.0)),
                next_pid: Arc::new(Mutex::new(1000)),
                alive: Arc::new(Mutex::new(BTreeSet::from([std::process::id()]))),
                zombies: Arc::new(Mutex::new(BTreeSet::new())),
                doors: Arc::new(Mutex::new(BTreeSet::new())),
                cmd_lines: Arc::new(Mutex::new(BTreeMap::new())),
                ready_sockets: Arc::new(Mutex::new(BTreeSet::new())),
                auto_ready: Arc::new(Mutex::new(true)),
                version: Arc::new(Mutex::new(Some("headroom 0.39.1".to_owned()))),
                install_ok: Arc::new(Mutex::new(true)),
                installed_commit: Arc::new(Mutex::new(pinned_git_commit(HEADROOM_DEFAULT_SOURCE))),
                config: Arc::new(Mutex::new(resolve_supervisor_config(
                    &HeadroomGlobalConfig::default(),
                ))),
                spawns: Arc::new(Mutex::new(Vec::new())),
                stops: Arc::new(Mutex::new(Vec::new())),
                installs: Arc::new(Mutex::new(Vec::new())),
                logs: Arc::new(Mutex::new(Vec::new())),
                sleeps: Arc::new(Mutex::new(Vec::new())),
                on_sleep: Arc::new(Mutex::new(None)),
            }
        }

        fn ports(&self) -> SupervisorPorts {
            let fs: Arc<dyn DoorFs> = self.fs.clone();
            let clock = Arc::clone(&self.clock);
            let alive = Arc::clone(&self.alive);
            let zombies = Arc::clone(&self.zombies);
            let doors = Arc::clone(&self.doors);
            let cmd_lines = Arc::clone(&self.cmd_lines);
            let ready_sockets = Arc::clone(&self.ready_sockets);
            let auto_ready = Arc::clone(&self.auto_ready);
            let next_pid = Arc::clone(&self.next_pid);
            let spawns = Arc::clone(&self.spawns);
            let stops = Arc::clone(&self.stops);
            let installs = Arc::clone(&self.installs);
            let install_ok = Arc::clone(&self.install_ok);
            let version = Arc::clone(&self.version);
            let installed_commit = Arc::clone(&self.installed_commit);
            let config = Arc::clone(&self.config);
            let logs = Arc::clone(&self.logs);
            let sleeps = Arc::clone(&self.sleeps);
            let on_sleep = Arc::clone(&self.on_sleep);
            let log_path = self.paths.headroom_log_path.clone();

            let fs_spawn = Arc::clone(&self.fs);
            let fs_log = Arc::clone(&self.fs);
            let fs_tail = Arc::clone(&self.fs);
            let log_path_sz = log_path.clone();

            SupervisorPorts {
                fs,
                paths: self.paths.clone(),
                own_pid: OWN_PID,
                now_ms: {
                    let clock = Arc::clone(&clock);
                    Arc::new(move || *clock.lock().expect("lock"))
                },
                sleep_ms: Arc::new(move |ms| {
                    *clock.lock().expect("lock") += ms as f64;
                    sleeps.lock().expect("lock").push(ms);
                    if let Some(cb) = on_sleep.lock().expect("lock").as_mut() {
                        cb();
                    }
                    Box::pin(async {})
                }),
                is_running: {
                    let alive = Arc::clone(&alive);
                    let zombies = Arc::clone(&zombies);
                    Arc::new(move |pid| {
                        alive.lock().expect("lock").contains(&pid)
                            && !zombies.lock().expect("lock").contains(&pid)
                    })
                },
                front_door_liveness: {
                    let alive = Arc::clone(&alive);
                    let zombies = Arc::clone(&zombies);
                    let doors = Arc::clone(&doors);
                    Arc::new(move |pids| FrontDoorLiveness {
                        doors: pids
                            .iter()
                            .copied()
                            .filter(|p| {
                                alive.lock().expect("lock").contains(p)
                                    && !zombies.lock().expect("lock").contains(p)
                                    && doors.lock().expect("lock").contains(p)
                            })
                            .collect(),
                        unknown: BTreeMap::new(),
                    })
                },
                daemon_log_size: Arc::new(move || {
                    Ok(fs_log
                        .read_file_utf8(Path::new(&log_path_sz))
                        .ok()
                        .flatten()
                        .map_or(0, |s| s.len() as u64))
                }),
                read_daemon_log_tail: Arc::new(move |from_byte, max_bytes| {
                    let text = fs_tail
                        .read_file_utf8(Path::new(&log_path))
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let bytes = text.as_bytes();
                    let start = (from_byte as usize).max(bytes.len().saturating_sub(max_bytes));
                    if start >= bytes.len() {
                        return Ok(String::new());
                    }
                    Ok(String::from_utf8_lossy(&bytes[start..]).into_owned())
                }),
                rotate_daemon_log: Arc::new(|_| Ok(false)),
                daemon_command_line: Arc::new(move |pid| {
                    cmd_lines.lock().expect("lock").get(&pid).cloned()
                }),
                socket_trust: Arc::new(FakeTrust {
                    fs: Arc::clone(&self.fs),
                    overrides: Arc::clone(&self.trust_overrides),
                }),
                spawn_headroom: {
                    let ready_sockets = Arc::clone(&ready_sockets);
                    Arc::new(move |sock, al_file, settings| {
                        let mut np = next_pid.lock().expect("lock");
                        *np += 1;
                        let pid = *np;
                        alive.lock().expect("lock").insert(pid);
                        let content = fs_spawn
                            .read_file_utf8(Path::new(al_file))
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        let allowlist = agent_shim_core::doctor::parse_allowlist_file(&content);
                        spawns.lock().expect("lock").push(SpawnRecord {
                            pid,
                            allowlist_file: al_file.to_owned(),
                            allowlist,
                            settings: settings.clone(),
                        });
                        if *auto_ready.lock().expect("lock") {
                            ready_sockets.lock().expect("lock").insert(sock.to_owned());
                        }
                        Ok(pid)
                    })
                },
                read_config: Arc::new(move || Ok(config.lock().expect("lock").clone())),
                stop_process: {
                    let alive = Arc::clone(&self.alive);
                    Arc::new(move |pid| {
                        alive.lock().expect("lock").remove(&pid);
                        stops.lock().expect("lock").push(pid);
                    })
                },
                ready: Arc::new(move |sock| {
                    let ok = ready_sockets.lock().expect("lock").contains(&sock);
                    Box::pin(async move { ok })
                }),
                install: {
                    let installed_commit = Arc::clone(&installed_commit);
                    let version = Arc::clone(&version);
                    Arc::new(move |spec| {
                        installs.lock().expect("lock").push(spec.to_owned());
                        if *install_ok.lock().expect("lock") {
                            *installed_commit.lock().expect("lock") = pinned_git_commit(spec);
                            let mut ver = version.lock().expect("lock");
                            if ver.is_none() {
                                *ver = Some("headroom 0.39.1".to_owned());
                            }
                            InstallResult {
                                ok: true,
                                error: None,
                            }
                        } else {
                            InstallResult {
                                ok: false,
                                error: Some(
                                    "uv is not installed or not on PATH (spawn ENOENT)".to_owned(),
                                ),
                            }
                        }
                    })
                },
                headroom_version: Arc::new(move || version.lock().expect("lock").clone()),
                installed_commit: Arc::new(move || installed_commit.lock().expect("lock").clone()),
                log: Arc::new(move |line| logs.lock().expect("lock").push(line.to_owned())),
            }
        }
    }

    /// The world's files, of which writes of some content fail and, once `exhausted`, every listing of one directory.
    struct Failing {
        files: Arc<TestDoorFs>,
        unwritable: fn(&str) -> bool,
        unlisted: String,
        exhausted: Arc<Mutex<bool>>,
    }

    impl DoorFs for Failing {
        fn read_file_utf8(&self, path: &Path) -> std::io::Result<Option<String>> {
            self.files.read_file_utf8(path)
        }
        fn write_file_private(&self, path: &Path, content: &str) -> std::io::Result<()> {
            if (self.unwritable)(content) {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
            self.files.write_file_private(path, content)
        }
        fn write_file_exclusive(&self, path: &Path, content: &str) -> std::io::Result<bool> {
            self.files.write_file_exclusive(path, content)
        }
        fn mkdirp(&self, dir: &Path) -> std::io::Result<()> {
            self.files.mkdirp(dir)
        }
        fn mkdir_private(&self, dir: &Path) -> std::io::Result<()> {
            self.files.mkdir_private(dir)
        }
        fn readdir(&self, dir: &Path) -> std::io::Result<Vec<String>> {
            if *self.exhausted.lock().expect("lock") && dir == Path::new(&self.unlisted) {
                return Err(std::io::Error::from_raw_os_error(24));
            }
            self.files.readdir(dir)
        }
        fn remove_recursive(&self, path: &Path) -> std::io::Result<()> {
            self.files.remove_recursive(path)
        }
        fn lstat_fingerprint(
            &self,
            path: &Path,
        ) -> std::io::Result<Option<agent_shim_door::state::FileFingerprint>> {
            self.files.lstat_fingerprint(path)
        }
        fn is_dir(&self, path: &Path) -> bool {
            self.files.is_dir(path)
        }
    }

    #[tokio::test]
    async fn a_daemon_is_neither_restarted_nor_idled_out_while_what_uses_it_cannot_be_listed() {
        let paths = SupWorld::new().paths;
        for unlisted in [
            paths.headroom_sessions_dir,
            paths.frontdoor_direct_records_dir,
        ] {
            let w = SupWorld::new();
            let exhausted = Arc::new(Mutex::new(false));
            let mut ports = w.ports();
            ports.fs = Arc::new(Failing {
                files: Arc::clone(&w.fs),
                unwritable: |_| false,
                unlisted,
                exhausted: Arc::clone(&exhausted),
            });
            // From the first wait on, with the daemon up: nothing can be listed, its source has changed and the idle window has passed.
            let (changed, clock) = (Arc::clone(&w.config), Arc::clone(&w.clock));
            *w.on_sleep.lock().expect("lock") = Some(Box::new(move || {
                *exhausted.lock().expect("lock") = true;
                "headroom>=0.1".clone_into(&mut changed.lock().expect("lock").source);
                *clock.lock().expect("lock") += 1e12;
            }));
            let options = RunSupervisorOptions {
                tick_limit: Some(4),
            };
            let config = w.config.lock().expect("lock").clone();
            let code = run_supervisor(config, ports, options).await;
            assert_eq!(code, HEADROOM_SUPERVISOR_STILL_RUNNING);
            assert!(w.stops.lock().expect("lock").is_empty());
            let logs = w.logs.lock().expect("lock").clone();
            let failures = logs.iter().filter(|line| line.contains("could not list"));
            assert_eq!(failures.count(), 1, "{logs:?}");
        }
    }

    #[tokio::test]
    async fn a_ready_daemon_no_launch_can_find_is_stopped_and_the_reason_recorded() {
        let w = SupWorld::new();
        let mut ports = w.ports();
        ports.fs = Arc::new(Failing {
            files: Arc::clone(&w.fs),
            unwritable: |content| content.contains("socketPath"),
            unlisted: String::new(),
            exhausted: Arc::default(),
        });
        let config = w.config.lock().expect("lock").clone();
        let code = run_supervisor(config, ports, RunSupervisorOptions::default()).await;
        assert_eq!(code, 1);
        assert_eq!(w.stops.lock().expect("lock").len(), 1);
        let state = w.fs.read_file_utf8(Path::new(&w.paths.headroom_state_file));
        let state = state.expect("read").expect("state");
        assert!(state.contains("could not record"), "{state}");
    }

    #[test]
    fn unit_helpers_version_backoff_stop_and_upstreams() {
        assert_eq!(
            resolve_supervisor_config(&HeadroomGlobalConfig::default()),
            HeadroomSupervisorConfig {
                source: HEADROOM_DEFAULT_SOURCE.to_owned(),
                idle_shutdown_minutes: HEADROOM_DEFAULT_IDLE_SHUTDOWN_MINUTES,
                settings: HeadroomSettings::default(),
            }
        );

        assert!(!version_satisfies(None, HEADROOM_DEFAULT_SOURCE));
        assert!(version_satisfies(
            Some("headroom 0.20.0"),
            HEADROOM_DEFAULT_SOURCE
        ));
        assert!(version_satisfies(Some("headroom 0.39.1"), "headroom>=0.39"));
        assert!(!version_satisfies(
            Some("headroom 0.38.2"),
            "headroom>=0.39"
        ));
        assert!(version_satisfies(
            Some("headroom 0.39.1"),
            "headroom==0.39.1"
        ));
        assert!(!version_satisfies(
            Some("headroom 0.39.1"),
            "headroom==0.39.0"
        ));
        assert!(version_satisfies(
            Some("headroom 0.39.1"),
            "headroom~=0.39.0"
        ));
        assert!(!version_satisfies(
            Some("headroom 0.40.0"),
            "headroom~=0.39.0"
        ));
        assert!(version_satisfies(Some("garbage"), "headroom==also-garbage"));

        assert_eq!(backoff_for_attempt(1), HEADROOM_BACKOFF_BASE_MS);
        assert_eq!(backoff_for_attempt(2), HEADROOM_BACKOFF_BASE_MS * 2);
        assert_eq!(backoff_for_attempt(3), HEADROOM_BACKOFF_BASE_MS * 4);
        assert_eq!(backoff_for_attempt(20), HEADROOM_BACKOFF_CAP_MS);

        // stop_supervised_process escalation
        for (ignores_term, ignores_kill, expected) in [
            (false, false, StopOutcome::ExitedOnTerm),
            (true, false, StopOutcome::Killed),
            (true, true, StopOutcome::StillRunning),
        ] {
            let clock = Mutex::new(0.0);
            let sent = Mutex::new(Vec::new());
            let outcome = stop_supervised_process(
                900,
                &StopProcessPrimitives {
                    signal: &|_, sig| {
                        sent.lock().expect("lock").push(sig);
                        Ok(())
                    },
                    is_running: &|_| {
                        let s = sent.lock().expect("lock");
                        if s.contains(&StopSignal::Kill) {
                            ignores_kill
                        } else if s.contains(&StopSignal::Term) {
                            ignores_term
                        } else {
                            true
                        }
                    },
                    wait_ms: &|ms| *clock.lock().expect("lock") += ms as f64,
                    now_ms: &|| *clock.lock().expect("lock"),
                },
            );
            assert_eq!(outcome, expected);
        }
    }

    #[tokio::test]
    async fn supervisor_installs_syncs_allowlist_repairs_defers_and_idles_out() {
        // Install when missing and record ready state + allowlist hash.
        let w = SupWorld::new();
        *w.version.lock().expect("lock") = None;
        write_front_door_state(
            w.fs.as_ref(),
            Path::new(&w.paths.frontdoor_state_file),
            &FrontDoorState {
                direct_port: Some(DOOR_DIRECT_PORT),
                ..FrontDoorState::default()
            },
        )
        .unwrap();
        let cfg = w.config.lock().expect("lock").clone();
        let code = run_supervisor(
            cfg,
            w.ports(),
            RunSupervisorOptions {
                tick_limit: Some(2),
            },
        )
        .await;
        assert_eq!(code, HEADROOM_SUPERVISOR_STILL_RUNNING);
        assert_eq!(
            *w.installs.lock().expect("lock"),
            vec![HEADROOM_DEFAULT_SOURCE]
        );
        assert_eq!(w.spawns.lock().expect("lock").len(), 1);
        assert_eq!(
            w.spawns.lock().expect("lock")[0].allowlist,
            vec![format!("http://127.0.0.1:{DOOR_DIRECT_PORT}")]
        );

        // Retry budget exhaustion redacts tokens and caps lines.
        let w = SupWorld::new();
        *w.auto_ready.lock().expect("lock") = false;
        let fs_log = Arc::clone(&w.fs);
        let log_path = w.paths.headroom_log_path.clone();
        let spawns_ref = Arc::clone(&w.spawns);
        let alive_ref = Arc::clone(&w.alive);
        let mut ports = w.ports();
        let orig_spawn = ports.spawn_headroom;
        ports.spawn_headroom = Arc::new(move |sock, al, settings| {
            let pid = orig_spawn(sock, al, settings)?;
            let tok = ["sk", "ant", "e2e0leaked0value0x"].join("-");
            let existing = fs_log
                .read_file_utf8(Path::new(&log_path))
                .unwrap()
                .unwrap_or_default();
            let count = spawns_ref.lock().expect("lock").len();
            let long_line = "x".repeat(DAEMON_EXIT_LOG_LINE_CHARS * 2);
            fs_log
                .write_file_private(
                    Path::new(&log_path),
                    &format!("{existing}attempt {count}\nTraceback: key {tok}\n{long_line}\n"),
                )
                .unwrap();
            alive_ref.lock().expect("lock").remove(&pid);
            Ok(pid)
        });
        let cfg = w.config.lock().expect("lock").clone();
        assert_eq!(
            run_supervisor(cfg, ports, RunSupervisorOptions::default()).await,
            1
        );
        let state =
            read_headroom_state(w.fs.as_ref(), Path::new(&w.paths.headroom_state_file)).unwrap();
        let last_error = state.last_error.unwrap();
        assert!(last_error.contains("<redacted>"));
        assert!(!last_error.contains("e2e0leaked0value0x"));
        assert!(last_error.contains(&format!("{}...", "x".repeat(DAEMON_EXIT_LOG_LINE_CHARS))));

        // Config drift defers while session alive, restarts once empty, then idles out.
        let w = SupWorld::new();
        w.alive.lock().expect("lock").insert(SESSION_PID);
        write_headroom_session(
            w.fs.as_ref(),
            Path::new(&w.paths.headroom_sessions_dir),
            &HeadroomSessionRecord {
                pid: SESSION_PID,
                started_at: 0.0,
                supervisor_pid: OWN_PID,
            },
        )
        .unwrap();
        let cfg_ref = Arc::clone(&w.config);
        let spawns_cb = Arc::clone(&w.spawns);
        let alive_cb = Arc::clone(&w.alive);
        let fs_cb = Arc::clone(&w.fs);
        let sess_file = format!("{}/{SESSION_PID}.json", w.paths.headroom_sessions_dir);
        let step = Arc::new(Mutex::new(0usize));
        *w.on_sleep.lock().expect("lock") = Some(Box::new(move || {
            let mut n = step.lock().expect("lock");
            *n += 1;
            if *n == 1 && spawns_cb.lock().expect("lock").len() == 1 {
                cfg_ref.lock().expect("lock").settings = HeadroomSettings {
                    mode: Some(HeadroomMode::Token),
                    ccr: Some(HeadroomCcr::Lossless),
                    ..HeadroomSettings::default()
                };
            } else if *n == 4 {
                assert_eq!(spawns_cb.lock().expect("lock").len(), 1);
                alive_cb.lock().expect("lock").remove(&SESSION_PID);
                fs_cb.remove_recursive(Path::new(&sess_file)).unwrap();
            }
        }));
        w.config.lock().expect("lock").idle_shutdown_minutes = 1;
        let cfg = w.config.lock().expect("lock").clone();
        assert_eq!(
            run_supervisor(cfg, w.ports(), RunSupervisorOptions::default()).await,
            0
        );
        assert_eq!(w.spawns.lock().expect("lock").len(), 2);
        assert_eq!(w.stops.lock().expect("lock").len(), 2);

        // Live door migration + dead door pruning.
        let w = SupWorld::new();
        w.alive.lock().expect("lock").insert(7001);
        w.doors.lock().expect("lock").insert(7001);
        write_front_door_direct_record(
            w.fs.as_ref(),
            Path::new(&w.paths.frontdoor_direct_records_dir),
            FrontDoorDirectRecord {
                pid: 7001,
                direct_port: DOOR_DIRECT_PORT,
            },
        )
        .unwrap();
        write_front_door_direct_record(
            w.fs.as_ref(),
            Path::new(&w.paths.frontdoor_direct_records_dir),
            FrontDoorDirectRecord {
                pid: 7002,
                direct_port: MOVED_DOOR_DIRECT_PORT,
            },
        )
        .unwrap();
        let cfg = w.config.lock().expect("lock").clone();
        run_supervisor(
            cfg,
            w.ports(),
            RunSupervisorOptions {
                tick_limit: Some(2),
            },
        )
        .await;
        assert_eq!(
            list_front_door_direct_records(
                w.fs.as_ref(),
                Path::new(&w.paths.frontdoor_direct_records_dir)
            )
            .unwrap(),
            vec![FrontDoorDirectRecord {
                pid: 7001,
                direct_port: DOOR_DIRECT_PORT,
            }]
        );

        // Superseded supervisor keeps sessions alive and exits cleanly once sessions end without clearing owner.
        let w = SupWorld::new();
        let fs_hand = Arc::clone(&w.fs);
        let alive_hand = Arc::clone(&w.alive);
        let state_path = w.paths.headroom_state_file.clone();
        let other_sock = headroom_socket_path(&w.paths, OTHER_SUPERVISOR_PID)
            .to_string_lossy()
            .into_owned();
        let did_handover = Arc::new(Mutex::new(false));
        *w.on_sleep.lock().expect("lock") = Some(Box::new(move || {
            let mut h = did_handover.lock().expect("lock");
            if !*h {
                *h = true;
                alive_hand
                    .lock()
                    .expect("lock")
                    .insert(OTHER_SUPERVISOR_PID);
                alive_hand.lock().expect("lock").insert(OTHER_DAEMON_PID);
                write_headroom_state(
                    fs_hand.as_ref(),
                    Path::new(&state_path),
                    &HeadroomStateRecord {
                        supervisor_pid: Some(OTHER_SUPERVISOR_PID),
                        headroom_pid: Some(OTHER_DAEMON_PID),
                        socket_path: Some(other_sock.clone()),
                        ..HeadroomStateRecord::default()
                    },
                )
                .unwrap();
            }
        }));
        w.config.lock().expect("lock").idle_shutdown_minutes = 1;
        let cfg = w.config.lock().expect("lock").clone();
        assert_eq!(
            run_supervisor(cfg, w.ports(), RunSupervisorOptions::default()).await,
            0
        );
        let final_state =
            read_headroom_state(w.fs.as_ref(), Path::new(&w.paths.headroom_state_file)).unwrap();
        assert_eq!(final_state.supervisor_pid, Some(OTHER_SUPERVISOR_PID));
        assert_eq!(final_state.headroom_pid, Some(OTHER_DAEMON_PID));
    }

    #[tokio::test]
    async fn a_start_that_fails_reports_its_own_output_from_a_log_rotated_between_attempts() {
        let world = SupWorld::new();
        *world.auto_ready.lock().expect("lock") = false;
        let mut ports = world.ports();
        let log = PathBuf::from(&world.paths.headroom_log_path);
        let asked = Arc::new(Mutex::new(Vec::new()));
        ports.rotate_daemon_log = {
            let (fs, log, asked) = (Arc::clone(&world.fs), log.clone(), Arc::clone(&asked));
            Arc::new(move |limits| {
                asked
                    .lock()
                    .expect("lock")
                    .push((limits.max_bytes, limits.kept_generations));
                let held = fs
                    .read_file_utf8(&log)
                    .ok()
                    .flatten()
                    .is_some_and(|text| !text.is_empty());
                fs.write_file_private(&log, "")
                    .map_err(|error| error.to_string())?;
                Ok(held)
            })
        };
        let spawn = Arc::clone(&ports.spawn_headroom);
        let attempts = Arc::new(Mutex::new(0_u32));
        ports.spawn_headroom = {
            let (fs, alive, attempts) = (
                Arc::clone(&world.fs),
                Arc::clone(&world.alive),
                Arc::clone(&attempts),
            );
            Arc::new(move |socket, allowlist, settings| {
                let pid = spawn(socket, allowlist, settings)?;
                let mut attempt = attempts.lock().expect("lock");
                *attempt += 1;
                let before = fs.read_file_utf8(&log).ok().flatten().unwrap_or_default();
                let said = format!("{before}attempt {attempt}\nError: No such option\n");
                fs.write_file_private(&log, &said)
                    .map_err(|error| error.to_string())?;
                alive.lock().expect("lock").remove(&pid);
                Ok(pid)
            })
        };
        let config = world.config.lock().expect("lock").clone();
        assert_eq!(
            run_supervisor(config, ports, RunSupervisorOptions::default()).await,
            1
        );

        assert_eq!(*attempts.lock().expect("lock"), HEADROOM_START_RETRY_BUDGET);
        let state = world
            .fs
            .read_file_utf8(Path::new(&world.paths.headroom_state_file));
        let state = state.expect("read").expect("a state");
        assert!(
            state.contains(&format!("attempt {HEADROOM_START_RETRY_BUDGET}")),
            "{state}"
        );
        assert!(!state.contains("attempt 1"), "{state}");
        let asked = asked.lock().expect("lock");
        let limits = (HEADROOM_LOG_MAX_BYTES, HEADROOM_LOG_KEPT_GENERATIONS);
        assert!(asked.iter().all(|asked| *asked == limits));
        let logs = world.logs.lock().expect("lock");
        let rotated = logs
            .iter()
            .filter(|line| line.contains("rotated the daemon log"))
            .count();
        assert_eq!(u32::try_from(rotated), Ok(HEADROOM_START_RETRY_BUDGET));
    }
}
